//! The rockchip [`jb_core::backend::Backend`] and
//! [`jb_core::scenario::Platform`] implementation. The scenario
//! skeleton (jb-core) drives the hooks; this module owns everything
//! device-specific: the Windows driver supervisor, the loader-persona
//! bring-up with the driver-rebind retries, the full dump, the ext4
//! image build and the WRITE_LBA write.
//!
//! On Windows the board hops between devnodes (330d loader, 330e
//! MaskROM/usbplug) and a fresh devnode may be grabbed by a vendor
//! Rockusb driver before our WinUSB package gets it; when that happens
//! the session rebinds the node and the bring-up — a re-entrant state
//! machine over the current bus state — is retried.

use anyhow::{Context, Result, anyhow, bail};
use jb_core::backend::{Backend, ConnectError, DeviceDisconnected};
use jb_core::backup_catalog::{self as catalog, BackupManifest};
use jb_core::backup_store::dir_name;
use jb_core::config::Config;
use jb_core::firmware::FirmwareInfo;
use jb_core::format::humansize;
use jb_core::model::Model;
use jb_core::overlay::{JailbreakStatus, Overlay};
use jb_core::progress::{ProgressFn, UserCancelled};
use jb_core::scenario::{BackupState, Platform, Prepared, RestoreItem, RestoreSet};
use jb_core::session::Identity;
use rockusb::NusbTransport;
use rockusb::loader::RESET_SUBCODE_NORMAL;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Only classify a USB failure as a disconnect when the speaker is gone.
/// A refused command or a failed file read still needs its own diagnostic.
fn device_error(error: rockusb::Error) -> anyhow::Error {
    let disconnected = match error {
        rockusb::Error::DeviceNotFound => true,
        rockusb::Error::Usb(_) | rockusb::Error::Timeout { .. } => {
            matches!(rockusb::current_mode(), Ok(None))
        }
        _ => false,
    };
    let error = anyhow::Error::new(error);
    if disconnected {
        error.context(DeviceDisconnected)
    } else {
        error
    }
}

/// The live device as the flow sees it (after connect). The `firstgen`
/// flag selects the degraded path inside the shared flow: the first
/// generation (gift serial) and columns whose BootROM refuses our
/// loader (some 0100 batches) — the session is the stock loader (330d),
/// the dump only covers the partitions fully below the 32 MiB read
/// mask and userdata is always built from scratch. `usbplug` tracks
/// which persona the session is: a regular column connects over our
/// usbplug (loaded at connect), the degraded path stays on the stock
/// loader.
struct Device {
    session: rockusb::LoaderSession<NusbTransport>,
    serial: String,
    /// The degraded path (stock loader, partial dump, userdata from
    /// scratch): the first generation OR an incompatible-batch column
    /// the user chose to continue with.
    firstgen: bool,
    /// The session is our usbplug in RAM (readable above the stock
    /// mask) — as opposed to the stock loader persona.
    usbplug: bool,
}

/// How the next connect must run. `Fresh` is the default: the loader
/// persona is reset into MaskROM and our usbplug is loaded into RAM.
/// `StockOnly` is the accepted degraded flow (the user pressed
/// "continue"): ONLY the stock loader persona (330d) is accepted (see
/// [`Rockchip::present`]), nothing is ever downloaded into RAM again —
/// restarting the tool resets to `Fresh`.
#[derive(Default)]
enum Prep {
    #[default]
    Fresh,
    StockOnly {
        /// The column the user consented for; a different serial on
        /// re-entry restarts the fresh flow for the new column.
        serial: String,
    },
}

/// Small raw areas outside the GPT partitions. Pin the verified bytes
/// across the prompt, so a later directory change cannot replace them.
struct RawArea {
    role: &'static str,
    lba: u32,
    bytes: Vec<u8>,
}

fn restore_areas(entry: &catalog::BackupEntry) -> Result<Vec<RawArea>> {
    let mut areas = Vec::new();
    for (role, file, lba, size) in [
        ("gpt", ".gpt.bin", 1, 34 * 512),
        ("idblock", "idblock.bin", 0x40, 4 * 512),
    ] {
        let Some(extra) = entry.manifest.extras.iter().find(|e| e.role == role) else {
            log::warn!("в манифесте нет {file} — пропускаю восстановление {role}");
            continue;
        };
        anyhow::ensure!(
            extra.file == file && extra.size == size,
            "некорректный файл {role}"
        );
        areas.push(RawArea {
            role,
            lba,
            bytes: entry.read_extra(role, size)?,
        });
    }
    Ok(areas)
}

/// The rockchip platform. Holds the Windows driver session alive for
/// the whole scenario: the supervisor must rebind the board to WinUSB
/// during the userdata write as well.
pub struct Rockchip {
    config: &'static Config,
    drivers: Option<win_drv::Session>,
    device: Option<Device>,
    gpt: Option<crate::gpt::Gpt>,
    restore_areas: Vec<RawArea>,
    wait: Option<Duration>,
    prep: Prep,
}

impl Rockchip {
    pub fn new() -> Self {
        Rockchip {
            config: Config::embedded(),
            drivers: None,
            device: None,
            gpt: None,
            restore_areas: vec![],
            wait: None,
            prep: Prep::Fresh,
        }
    }
}

impl Default for Rockchip {
    fn default() -> Self {
        Self::new()
    }
}

impl Backend for Rockchip {
    fn firmware_reader(&self) -> jb_core::firmware::Reader {
        crate::firmware::read
    }

    fn name(&self) -> &'static str {
        "rockchip"
    }

    fn present(&self) -> Result<bool> {
        match rockusb::current_mode() {
            // In the accepted degraded flow only the stock loader
            // persona may proceed: after a refused loader the board
            // sits in MaskROM, and re-connecting to that would loop
            // the same failure forever.
            Ok(m) => Ok(match (&self.prep, m) {
                (Prep::StockOnly { .. }, mode) => mode == Some(rockusb::DeviceMode::Loader),
                (_, mode) => mode.is_some(),
            }),
            // a transient enumeration failure (a devnode mid-rebind on
            // Windows) must not abort the wait — report "not present"
            Err(e) => {
                log::warn!("перечисление USB не удалось ({e}) — попробую снова");
                Ok(false)
            }
        }
    }

    fn wait_hint(&self) -> Option<&str> {
        Some(self.config.connect_text(Model::Capsula))
    }

    fn connect(
        &mut self,
        wait: Option<Duration>,
        progress: ProgressFn,
    ) -> Result<Identity, ConnectError> {
        self.wait = wait;
        self.gpt = None;
        self.restore_areas.clear();
        let dev = self.connect_device(wait, progress)?;
        let firstgen = crate::firstgen::is_first_generation(&dev.serial);
        if dev.firstgen {
            log::info!(
                "{} {} (стоковый лоадер): полный бэкап невозможен — \
                 маска 0xCC выше 32 МиБ; userdata будет собран с нуля",
                if firstgen {
                    "первое поколение"
                } else {
                    "несовместимый BootROM"
                },
                dev.serial
            );
        }
        let identity = Identity {
            model: Model::Capsula,
            serial: dev.serial.clone(),
            // The true first-generation flag (the serial rule); an
            // incompatible-batch column is NOT the first generation —
            // its reason lives in the caveats.
            firstgen,
            caveats: if dev.firstgen {
                if firstgen {
                    vec![
                        "полный бэкап невозможен (BootROM залочен): дамп \
                         только разделов до boot_a, userdata с нуля"
                            .into(),
                    ]
                } else {
                    vec![
                        "полный бэкап невозможен: лоадер несовместим с этой \
                         колонкой — дамп только разделов до boot_a, userdata с нуля"
                            .into(),
                    ]
                }
            } else {
                vec![]
            },
        };
        self.device = Some(dev);
        Ok(identity)
    }
}

impl Platform for Rockchip {
    fn read_firmware(&mut self, progress: ProgressFn) -> Result<Option<FirmwareInfo>> {
        let dev = self.device.as_mut().context(DeviceDisconnected)?;
        if dev.firstgen {
            log::info!("стоковый лоадер не позволяет прочитать версию прошивки");
            return Ok(None);
        }
        anyhow::ensure!(dev.usbplug, "для чтения system нужен usbplug");
        let s = &mut dev.session;
        crate::backup::patch_read_limit(s, self.config, progress).map_err(device_error)?;
        crate::backup::cc_guard(s, progress).map_err(device_error)?;
        let (gpt, _) = crate::session::read_gpt(s, progress).map_err(device_error)?;
        let (slot, image) = crate::firmware::read_active_system(
            &gpt,
            |lba, buf| s.read_lba(lba, buf).map_err(device_error),
            progress,
        )?;
        FirmwareInfo::from_device(slot, &image, crate::firmware::read_devinfo).map(Some)
    }

    fn read_jailbreak(&mut self, progress: ProgressFn) -> Result<JailbreakStatus> {
        let dev = self.device.as_mut().context(DeviceDisconnected)?;
        if !dev.usbplug || dev.firstgen {
            return Ok(JailbreakStatus::Unknown);
        }
        let s = &mut dev.session;
        let (gpt, _) = crate::session::read_gpt(s, progress).map_err(device_error)?;
        let image = crate::firmware::read_partition(
            &gpt,
            "userdata",
            256 * 1024 * 1024,
            |lba, buf| s.read_lba(lba, buf).map_err(device_error),
            progress,
        )?;
        Ok(JailbreakStatus::inspect(|| {
            crate::userdata::read_marker(image)
        }))
    }

    fn ensure_backup(&mut self, no_backup: bool, progress: ProgressFn) -> Result<Prepared> {
        let (serial, firstgen) = self
            .device
            .as_ref()
            .map(|d| (d.serial.clone(), d.firstgen))
            .context(DeviceDisconnected)?;
        let dir = backup_dir(&serial);
        if no_backup {
            log::info!(
                "--no-backup: бэкап не проверяю и не снимаю — userdata будет \
                 собран с нуля, текущее содержимое теряется"
            );
            return Ok(Prepared {
                base: None,
                dumped: false,
                dir: None,
                complete: !firstgen,
            });
        }
        // Never replace another speaker's backup. A damaged capture
        // of this speaker may be retaken. Verify the files once and
        // keep the same manifest for selecting the userdata base.
        let existing = catalog::read(&dir);
        if let Some(entry) = &existing {
            entry.ensure_identity(Model::Capsula, &serial)?;
        }
        let existing = existing.filter(|entry| match entry.verify() {
            Ok(()) => true,
            Err(e) => {
                log::warn!("бэкап не прошёл проверку ({e}) — снимаю заново");
                false
            }
        });
        let (entry, dumped) = if let Some(entry) = existing {
            log::info!(
                "бэкап уже есть в {} — дамп пропускаю (удалите каталог, чтобы снять заново)",
                dir.display()
            );
            (entry, false)
        } else {
            let report = self.dump_with_retries(&dir, progress)?;
            let entry = Self::seal_backup(&dir, &report)?;
            if !firstgen {
                entry
                    .verify()
                    .context("бэкап не прошёл проверку SHA256 — снимите дамп заново")?;
            }
            (entry, true)
        };
        let base = if firstgen {
            None
        } else {
            Some(entry.patch_base("userdata")?)
        };
        Ok(Prepared {
            base,
            dumped,
            dir: Some(dir),
            complete: !firstgen,
        })
    }

    fn backup_state(&self) -> BackupState {
        let Some(dev) = &self.device else {
            return BackupState::None;
        };
        // A foreign manifest must not enable restore or deletion.
        // Full checksum verification runs before use.
        catalog::open(Path::new("backup"), Model::Capsula, &dev.serial)
            .map_or(BackupState::None, BackupState::from)
    }

    fn data_size(&mut self, progress: ProgressFn) -> Result<u64> {
        let dev = self.device.as_mut().context(DeviceDisconnected)?;
        // The GPT gives the partition size and the flash address (the
        // dump file is exactly the GPT sector count, so the sizes
        // agree).
        let (gpt, _) = crate::session::read_gpt(&mut dev.session, progress)
            .map_err(device_error)
            .context("не удалось прочитать GPT колонки")?;
        let part = gpt
            .find("userdata")
            .context("в GPT колонки нет раздела userdata")?;
        let size = part.sectors * 512;
        if dev.firstgen {
            log::info!("раздел userdata: {} (из GPT колонки)", humansize(size));
        }
        self.gpt = Some(gpt);
        Ok(size)
    }

    fn data_partition(&self) -> &'static str {
        "userdata"
    }

    fn describe_write(&self, fresh: bool, no_backup: bool) -> String {
        let firstgen = self.device.as_ref().map(|d| d.firstgen).unwrap_or(false);
        if firstgen {
            "оверлей на чистый ext2 — полный бэкап невозможен \
             (первое поколение/несовместимый BootROM), userdata \
             собирается с нуля, содержимое теряется"
                .into()
        } else if no_backup {
            "оверлей на чистый ext2 (--no-backup: бэкап не снимался, \
             текущее содержимое теряется)"
                .into()
        } else if fresh {
            "оверлей на чистый ext2 (--format-userdata, содержимое теряется)".into()
        } else {
            "оверлей поверх данных из бэкапа".into()
        }
    }

    fn describe_restore(&self) -> String {
        "Программа восстановит все целые разделы из бэкапа, GPT и idblock. \
         Изменения после создания бэкапа будут потеряны."
            .into()
    }

    fn build_data_image(
        &self,
        base: Option<&Path>,
        out: &Path,
        size: u64,
        overlay: &Overlay,
        progress: ProgressFn,
    ) -> Result<()> {
        crate::userdata::build_image(
            base.unwrap_or(Path::new("")),
            out,
            base.is_none(),
            size,
            overlay,
            progress,
        )
        .context("не удалось собрать образ userdata с оверлеем")
    }

    fn update_firmware(
        &mut self,
        update: &jb_core::ota::Update,
        progress: ProgressFn,
    ) -> Result<()> {
        let dev = self.device.as_mut().context(DeviceDisconnected)?;
        anyhow::ensure!(
            dev.usbplug && !dev.firstgen,
            "для обновления нужен полный доступ к разделам"
        );
        let gpt = self.gpt.as_ref().context("GPT не прочитан")?;
        let data = update.download(progress)?;
        let (misc, images) = crate::rkfw::prepare(&data, update, gpt)?;
        drop(data);

        // Confirm the live selection again immediately before writing.
        let s = &mut dev.session;
        crate::backup::patch_read_limit(s, self.config, progress).map_err(device_error)?;
        crate::backup::cc_guard(s, progress).map_err(device_error)?;
        let mut ab = [0; 5 * 512];
        s.read_lba(misc, &mut ab).map_err(device_error)?;
        anyhow::ensure!(
            crate::firmware::active_slot(&ab)? == update.slot(),
            "активный слот изменился после проверки прошивки, обновление остановлено"
        );
        for image in images {
            crate::flash::write_verified(s, image.lba, image.name, &image.bytes, progress)
                .map_err(device_error)
                .with_context(|| format!("обновление {}", image.name))?;
        }
        Ok(())
    }

    fn write_data_image(&mut self, image: &Path, progress: ProgressFn) -> Result<()> {
        let dev = self.device.as_mut().context(DeviceDisconnected)?;
        let gpt = self
            .gpt
            .as_ref()
            .ok_or_else(|| anyhow!("GPT не прочитан"))?;
        crate::flash::write_partition_padded(&mut dev.session, gpt, "userdata", image, progress)
            .map_err(device_error)
            .with_context(|| format!("колонка {}: запись userdata", dev.serial))
    }

    fn restore_set(&mut self) -> Result<RestoreSet> {
        let dev = self.device.as_ref().context(DeviceDisconnected)?;
        let entry =
            catalog::open(Path::new("backup"), Model::Capsula, &dev.serial).ok_or_else(|| {
                anyhow!(
                    "восстановление невозможно: нет верифицированного захвата {} \
                 для этой колонки; сначала снимите его — capsula-jb backup",
                    dev.serial
                )
            })?;
        entry
            .verify()
            .context("бэкап не прошёл проверку SHA256 — снимите дамп заново")?;
        self.restore_areas = restore_areas(&entry)?;
        Ok(RestoreSet::from_verified(entry))
    }

    fn write_restore(&mut self, items: &[RestoreItem], progress: ProgressFn) -> Result<()> {
        let dev = self.device.as_mut().context(DeviceDisconnected)?;
        let serial = &dev.serial;
        // Restore the table itself only after writing the live partitions.
        if self.gpt.is_none() {
            let (gpt, _) = crate::session::read_gpt(&mut dev.session, progress)
                .map_err(device_error)
                .context("не удалось прочитать GPT колонки")?;
            self.gpt = Some(gpt);
        }
        let gpt = self.gpt.as_ref().expect("прочитан выше");
        for item in items {
            crate::flash::write_restore_item(&mut dev.session, gpt, item, progress)
                .map_err(device_error)
                .with_context(|| format!("колонка {serial}: восстановление {}", item.partition))?;
        }
        for area in &self.restore_areas {
            crate::flash::write_lba_image(
                &mut dev.session,
                area.lba,
                area.role,
                &area.bytes,
                progress,
            )
            .map_err(device_error)
            .with_context(|| format!("колонка {serial}: восстановление {}", area.role))?;
        }
        Ok(())
    }

    fn finish(&mut self, _progress: ProgressFn) -> Result<()> {
        let dev = self.device.as_mut().context(DeviceDisconnected)?;
        log::info!("перезагружаю колонку...");
        let _ = dev.session.reset(RESET_SUBCODE_NORMAL);
        Ok(())
    }

    fn check_adb(&self, stable: Duration, marker: &str) -> Result<Option<std::net::Ipv4Addr>> {
        // devinfo's serial is not necessarily the loader's USB serial.
        let dev = self
            .device
            .as_ref()
            .context("Нет данных USB-порта колонки.")?;
        let (bus, path) = dev.session.usb_port();
        let target = if bus.is_empty() || path.is_empty() {
            // Some Windows controllers do not publish USB location paths.
            jb_adb::Target::Serial(&dev.serial)
        } else {
            jb_adb::Target::Port { bus, path }
        };
        jb_adb::check(
            (rockusb::USB_VID_ROCKCHIP, rockusb::USB_PID_LINUX_GADGET),
            target,
            stable,
            self.wait,
            marker,
        )
    }

    fn report_backup(&self, prepared: &Prepared) {
        if !prepared.complete {
            log::info!(
                "частичный бэкап: наш лоадер на этой колонке не запускается — \
                 сняты только разделы до boot_a (от boot_a и выше \
                 стоковый лоадер читает 0xCC), userdata собирается с нуля"
            );
        }
        let serial = self
            .device
            .as_ref()
            .map(|d| d.serial.as_str())
            .unwrap_or("");
        let dir = prepared
            .dir
            .as_deref()
            .map(|d| d.display().to_string())
            .unwrap_or_default();
        if prepared.dumped {
            log::info!("готово: дампы {serial} — в {dir} (на колонку не писалось)");
        } else {
            log::info!(
                "бэкап {serial} уже есть в {dir} — делать нечего (удалите \
                 каталог, чтобы снять дамп заново)"
            );
        }
    }
}

/// Backup directory for a column: backup/capsule/<sanitized serial>
/// (per-model layout — serial numbers of different platforms may
/// collide).
fn backup_dir(serial: &str) -> PathBuf {
    Path::new("backup")
        .join(Model::Capsula.name())
        .join(dir_name(serial))
}

/// The degraded-flow notice: the loader our usbplug needs does not run
/// on this column (the first generation, or an incompatible batch),
/// so the full backup is impossible and the user must consent. After
/// "continue" only the stock loader persona (330d) is accepted.
/// `by_serial`: the gift serial said it up front — the board was NOT
/// reset and already sits in the loader mode, so no re-entry needed;
/// otherwise the MaskROM reset left it stranded and the user must
/// power-cycle it back into the loader mode.
fn degraded_notice(by_serial: bool) -> Vec<String> {
    let mut notice = vec![
        if by_serial {
            "Кажется, у вас колонка первого поколения.".into()
        } else {
            "Кажется, у вас колонка первого поколения — или партии, на которой наш лоадер не запускается.".into()
        },
        "Полный бэкап на ней невозможен, но продолжить можно и без него.".into(),
        "Колонка будет сброшена до заводских настроек.".into(),
    ];
    notice.push(if by_serial {
        "Колонка уже в режиме лоадера — просто нажмите «Продолжить».".into()
    } else {
        "Выключите колонку, зажмите Recovery и включите — войдёт в режим лоадера, — затем нажмите «Продолжить».".into()
    });
    notice
}

impl Rockchip {
    /// Connect with the driver-rebind retries: the fresh flow loads our
    /// usbplug into RAM, the accepted degraded flow attaches the stock
    /// loader. An Attention (the degraded-flow consent) is NOT retried —
    /// it is for the user to settle, not a driver problem.
    fn connect_device(
        &mut self,
        wait: Option<Duration>,
        progress: ProgressFn,
    ) -> Result<Device, ConnectError> {
        if win_drv::any_rockchip_node_misbound() {
            log::info!("устройство Rockchip без WinUSB — ставлю драйвер");
            self.start_or_wait_drivers(Duration::from_secs(180));
        }

        const ATTEMPTS: u32 = 5;
        for attempt in 1..=ATTEMPTS {
            match self.connect_once(wait, progress) {
                Err(ConnectError::Fatal(e)) => {
                    let binding_error = win_drv::chain_is_binding_error(&e);
                    if binding_error && attempt < ATTEMPTS {
                        log::warn!(
                            "узел перехвачен чужим драйвером (попытка {attempt}/{ATTEMPTS}) — перевязываю"
                        );
                        self.start_or_wait_drivers(Duration::from_secs(120));
                        continue;
                    }
                    if binding_error {
                        // the driver supervisor could not win in ATTEMPTS tries
                        return Err(ConnectError::Fatal(e.context(format!(
                            "драйвер WinUSB не установился; лог: {}\n\
                             ручной путь: DRIVER-SETUP.txt (Zadig)",
                            self.drivers().log_path().display()
                        ))));
                    }
                    return Err(ConnectError::Fatal(e));
                }
                other => return other,
            }
        }
        Err(ConnectError::Fatal(anyhow!(
            "перебор попыток перевязки драйвера"
        )))
    }

    /// One connect attempt (no retries). Fresh: bring the column up on
    /// our usbplug (MaskROM round-trip, RAM download); a column that
    /// cannot run it — the first generation by its serial, or a batch
    /// whose BootROM refuses the loader — becomes the degraded-flow
    /// Attention for the user. StockOnly (after "continue"): attach the
    /// stock loader, refusing a different column (that one gets the
    /// fresh flow for itself).
    fn connect_once(
        &mut self,
        wait: Option<Duration>,
        progress: ProgressFn,
    ) -> Result<Device, ConnectError> {
        let loader = crate::loader::embedded().context("не удалось разобрать вшитый лоадер")?;
        let mut bus = crate::session::UsbBus;
        loop {
            let degraded = matches!(self.prep, Prep::StockOnly { .. });
            let goal = if degraded {
                crate::session::Goal::StockLoader
            } else {
                crate::session::Goal::UsbPlug
            };
            let up = crate::session::bring_up(&mut bus, self.config, &loader, wait, goal, progress)
                .map_err(|e| match e {
                    crate::session::BringUpError::Cancelled => {
                        ConnectError::WaitEnded(UserCancelled.into())
                    }
                    crate::session::BringUpError::UnknownIdentity => {
                        ConnectError::WaitEnded(anyhow!(e))
                    }
                    // bring_up never surfaces a raw LoaderRejected
                    // under Goal::UsbPlug — it becomes this variant
                    // naming the column (first_generation_or).
                    crate::session::BringUpError::FirstGeneration { serial } => {
                        // The user decides; on "continue" ONLY this column's
                        // stock loader (330d re-entry) is accepted.
                        let by_serial = crate::firstgen::is_first_generation(&serial);
                        log::warn!(
                            "полный бэкап невозможен: колонка {serial} не запускает \
                         наш лоадер (первое поколение или несовместимая партия)"
                        );
                        self.prep = Prep::StockOnly { serial };
                        ConnectError::Attention {
                            notice: degraded_notice(by_serial),
                        }
                    }
                    e => ConnectError::Fatal(anyhow!(e)),
                })?;
            if let Prep::StockOnly { serial } = &self.prep
                && &up.serial != serial
            {
                // a different column showed up in the loader persona:
                // the consent was for another one — run the fresh flow
                // for this column from scratch
                log::warn!(
                    "на шине другая колонка ({}, ждал {}): начинаю полный флоу заново",
                    up.serial,
                    serial
                );
                self.prep = Prep::Fresh;
                continue;
            }
            return Ok(Device {
                session: up.session,
                serial: up.serial,
                firstgen: degraded || up.firstgen,
                usbplug: !degraded,
            });
        }
    }

    /// Dump with the driver-rebind retries (the old dump_all skeleton:
    /// the switch to usbplug and the dump itself are retried when a
    /// Windows driver rebind kills the session). On a regular column
    /// the session runs our usbplug with the read-limit patch (fully
    /// readable dump); on first generation it stays on the stock
    /// loader (330d) and the dump is NOT intact: everything above the
    /// 32 MiB read mask reads back as 0xCC.
    fn dump_with_retries(
        &mut self,
        dir: &Path,
        progress: ProgressFn,
    ) -> Result<crate::backup::BackupReport> {
        const ATTEMPTS: u32 = 5;
        for attempt in 1..=ATTEMPTS {
            match self.dump_once(dir, progress) {
                Ok(report) => return Ok(report),
                Err(e) => {
                    let binding_error = win_drv::chain_is_binding_error(&e);
                    if binding_error && attempt < ATTEMPTS {
                        log::warn!(
                            "узел перехвачен чужим драйвером (попытка {attempt}/{ATTEMPTS}) — перевязываю"
                        );
                        self.start_or_wait_drivers(Duration::from_secs(120));
                        continue;
                    }
                    if binding_error {
                        // the driver supervisor could not win in ATTEMPTS tries
                        return Err(e.context(format!(
                            "драйвер WinUSB не установился; лог: {}\n\
                             ручной путь: DRIVER-SETUP.txt (Zadig)",
                            self.drivers().log_path().display()
                        )));
                    }
                    return Err(e);
                }
            }
        }
        bail!("перебор попыток перевязки драйвера")
    }

    /// One dump attempt (no retries): make sure the session persona can
    /// read the whole flash (usbplug on a regular column) and take the
    /// dump. Re-attaches from whatever persona the board was left in
    /// by a previous failed attempt.
    fn dump_once(
        &mut self,
        dir: &Path,
        progress: ProgressFn,
    ) -> Result<crate::backup::BackupReport> {
        let (serial, firstgen) = self
            .device
            .as_ref()
            .map(|d| (d.serial.clone(), d.firstgen))
            .context(DeviceDisconnected)?;
        if !firstgen {
            self.ensure_usbplug(progress)?;
        }
        let dev = self.device.as_mut().expect("проверено выше");
        let report = crate::backup::backup(&mut dev.session, self.config, dir, progress, firstgen)
            .map_err(device_error)
            .with_context(|| format!("колонка {serial}: дамп"))?;
        let _ = std::fs::write(dir.join("serial.txt"), &serial);
        Ok(report)
    }

    /// Seal a finished dump as the v2 backup: hash the small extras,
    /// publish `backup.json` atomically. The image checksums were
    /// streamed during the dump (see [`crate::backup::backup`]).
    fn seal_backup(
        dir: &Path,
        report: &crate::backup::BackupReport,
    ) -> Result<catalog::BackupEntry> {
        let mut extras = Vec::new();
        for (file, role) in [
            (".gpt.bin", "gpt"),
            ("partition_table.tsv", "partition-table"),
            ("serial.txt", "serial"),
            ("idblock.bin", "idblock"),
        ] {
            let p = dir.join(file);
            if let Ok(meta) = std::fs::metadata(&p) {
                let sha256 = jb_core::backup_store::file_sha256(&p)?;
                extras.push(catalog::FileEntry {
                    file: file.to_string(),
                    sha256,
                    size: meta.len(),
                    role: role.to_string(),
                });
            }
        }
        let skipped = &report.skipped;
        let manifest = BackupManifest {
            format: catalog::FORMAT,
            model: Model::Capsula,
            serial: dir
                .file_name()
                .map(|k| k.to_string_lossy().into_owned())
                .unwrap_or_default(),
            created_utc: jb_core::format::utc_now_iso(),
            tool_version: env!("CARGO_PKG_VERSION").to_string(),
            status: if skipped.is_empty() {
                catalog::Status::Complete
            } else {
                catalog::Status::Partial
            },
            notes: if skipped.is_empty() {
                vec![]
            } else {
                vec![format!(
                    "частичный дамп: наш лоадер не запускается на этой \
                     колонке (первое поколение или несовместимая партия) — \
                     сняты только разделы до boot_a (от boot_a и выше \
                     стоковый лоадер читает 0xCC), не снимались: {}",
                    skipped.join(", ")
                )]
            },
            images: report.images.clone(),
            extras,
        };
        catalog::publish(dir, manifest).context("публикация backup.json")
    }

    /// Switch the connected regular column from the stock loader to
    /// our usbplug session (the readable-dump persona). No-op when the
    /// session is usbplug already; otherwise re-attaches — from the
    /// loader persona, a leftover usbplug of ours or a raw MaskROM.
    fn ensure_usbplug(&mut self, progress: ProgressFn) -> Result<()> {
        let (serial, usbplug) = self
            .device
            .as_ref()
            .map(|d| (d.serial.clone(), d.usbplug))
            .context(DeviceDisconnected)?;
        if usbplug {
            return Ok(());
        }
        let loader = crate::loader::embedded().context("не удалось разобрать вшитый лоадер")?;
        let mut bus = crate::session::UsbBus;
        let s = crate::session::reattach(&mut bus, self.config, &loader, &serial, false, progress)
            .map_err(|e| match e {
                crate::session::BringUpError::Cancelled => UserCancelled.into(),
                crate::session::BringUpError::Usb(e) => device_error(e),
                crate::session::BringUpError::LoaderRejected => anyhow!(
                    "usbplug не запустился: BootROM отклонил лоадер (неподдерживаемая \
                 плата или первое поколение в MaskROM — отпустите Recovery и \
                 войдите в режим лоадера заново)"
                ),
                e => e.into(),
            })?;
        let dev = self.device.as_mut().expect("проверено выше");
        dev.session = s;
        dev.usbplug = true;
        Ok(())
    }

    // Offline catalog inspection must not create a WinUSB session.
    fn drivers(&mut self) -> &mut win_drv::Session {
        self.drivers.get_or_insert_default()
    }

    /// Make sure the driver supervisor is running, then wait for the board
    /// to actually settle on WinUSB. The process is elevated from the very
    /// start (UAC manifest), so this is pure install time: certificates,
    /// the driver package import and the devnode restart take a few seconds
    /// on a first run.
    fn start_or_wait_drivers(&mut self, settle: Duration) {
        match self.drivers().ensure_supervision() {
            Ok(()) => {
                log::info!("ставлю драйвер WinUSB (до {} с)...", settle.as_secs());
                if !win_drv::wait_until_bound(settle) {
                    log::warn!(
                        "драйвер не установился за {} с (лог: {})",
                        settle.as_secs(),
                        self.drivers().log_path().display()
                    );
                }
            }
            Err(e) => {
                log::warn!(
                    "не удалось запустить драйверную сессию: {e}\n  \
                     ручной путь: DRIVER-SETUP.txt (Zadig)\n  лог: {}",
                    self.drivers().log_path().display()
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_keeps_verified_raw_areas_and_ignores_unlisted_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let gpt = vec![0x11; 34 * 512];
        std::fs::write(dir.join(".gpt.bin"), &gpt).unwrap();
        let report = crate::backup::BackupReport {
            out_dir: dir.to_owned(),
            partitions: 0,
            sectors_total: 0,
            read_limit_old: None,
            images: vec![],
            skipped: vec![],
        };
        let entry = Rockchip::seal_backup(dir, &report).unwrap();
        std::fs::write(dir.join("idblock.bin"), vec![0x22; 4 * 512]).unwrap();
        let areas = restore_areas(&entry).unwrap();
        std::fs::write(dir.join(".gpt.bin"), vec![0x33; gpt.len()]).unwrap();
        assert_eq!(areas.len(), 1);
        assert_eq!(areas[0].lba, 1);
        assert_eq!(areas[0].bytes, gpt);
        assert!(restore_areas(&entry).is_err());
    }

    #[test]
    fn only_a_missing_device_requests_reconnection() {
        let lost = device_error(rockusb::Error::DeviceNotFound).context("чтение GPT");
        assert!(lost.is::<DeviceDisconnected>());
        let rejected = device_error(rockusb::Error::CommandFailed(1));
        assert!(!rejected.is::<DeviceDisconnected>());
    }
}
