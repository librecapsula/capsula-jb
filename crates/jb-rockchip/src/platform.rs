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

mod restore;

use anyhow::{Context, Result, anyhow, bail};
use jb_core::backend::{Backend, ConnectError, DeviceDisconnected};
use jb_core::backup::Format;
use jb_core::backup_catalog::{self as catalog, BackupManifest};
use jb_core::config::Config;
use jb_core::firmware::FirmwareInfo;
use jb_core::format::humansize;
use jb_core::model::Model;
use jb_core::ota::{FirstgenBoot, Update};
use jb_core::overlay::{JailbreakStatus, Overlay};
use jb_core::progress::{ProgressFn, UserCancelled, WaitTimeout};
use jb_core::scenario::{Platform, RestoreSet};
use jb_core::session::Identity;
use rockusb::NusbTransport;
use rockusb::loader::RESET_SUBCODE_NORMAL;
use std::path::Path;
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

/// Ordinary sessions use the same read preparation for a preview, OTA and
/// a direct restore. None of these checks needs to parse the installed OS.
fn prepare_full_read<T: rockusb::Transport>(
    s: &mut rockusb::LoaderSession<T>,
    progress: ProgressFn,
) -> Result<()> {
    crate::backup::patch_read_limit(s, Config::embedded(), progress).map_err(device_error)?;
    crate::backup::cc_guard(s, progress).map_err(device_error)?;
    Ok(())
}

/// A prompt or a download can outlive the GPT read used to build the plan.
fn recheck_gpt<T: rockusb::Transport>(
    session: &mut rockusb::LoaderSession<T>,
    expected: &crate::gpt::Gpt,
) -> Result<()> {
    let (live, _) = crate::session::read_gpt(session, &|_| {}).map_err(device_error)?;
    anyhow::ensure!(
        live.entries == expected.entries,
        "разметка колонки изменилась после подготовки плана"
    );
    Ok(())
}

/// The A/B record starts at byte 2048 in misc. Only its sector may be changed.
fn firstgen_repair<T: rockusb::Transport>(
    session: &mut rockusb::LoaderSession<T>,
    gpt: &crate::gpt::Gpt,
) -> Result<Option<(u32, [u8; crate::gpt::LBA_SIZE])>> {
    const AB_SECTOR: u32 = 2048 / crate::gpt::LBA_SIZE as u32;
    let misc = crate::firmware::partition(gpt, "misc")?;
    anyhow::ensure!(misc.sectors > u64::from(AB_SECTOR), "короткий раздел misc");
    let lba = misc.first_lba as u32 + AB_SECTOR;
    anyhow::ensure!(
        lba < crate::backup::GUARD_LBA,
        "запись A/B вне доступной области чтения"
    );
    let mut sector = [0; crate::gpt::LBA_SIZE];
    session.read_lba(lba, &mut sector).map_err(device_error)?;
    Ok(crate::firmware::firstgen_ab_repair(&sector)?.map(|bytes| (lba, bytes)))
}

fn read_firstgen_boot<T: rockusb::Transport>(
    session: &mut rockusb::LoaderSession<T>,
    progress: ProgressFn,
) -> Result<(crate::gpt::Gpt, FirstgenBoot)> {
    let (gpt, _) = crate::session::read_gpt(session, progress).map_err(device_error)?;
    let boot = if firstgen_repair(session, &gpt)?.is_some() {
        FirstgenBoot::RestorePriorities
    } else {
        FirstgenBoot::Preserve
    };
    Ok((gpt, boot))
}

/// Rebuild the patch from the current sector so no stale bytes are written back.
fn write_firstgen_priorities<T: rockusb::Transport>(
    session: &mut rockusb::LoaderSession<T>,
    gpt: &crate::gpt::Gpt,
    progress: ProgressFn,
) -> Result<()> {
    recheck_gpt(session, gpt)?;
    let (lba, bytes) =
        firstgen_repair(session, gpt)?.context("приоритеты изменились, запись misc отменена")?;
    crate::flash::write_verified(session, lba, "misc", &bytes, true, progress).map_err(device_error)
}

/// Recheck the confirmed plan after download and before the first write.
fn write_update<T: rockusb::Transport>(
    session: &mut rockusb::LoaderSession<T>,
    gpt: &crate::gpt::Gpt,
    update: &Update,
    images: &[crate::rkfw::Image<'_>],
    progress: ProgressFn,
) -> Result<()> {
    let restricted = update.is_firstgen();
    if !restricted {
        prepare_full_read(session, progress)?;
    }
    recheck_gpt(session, gpt)?;
    if let Some(expected) = update.active_slot() {
        let active = crate::firmware::read_slot(gpt, |lba, buf| {
            session.read_lba(lba, buf).map_err(device_error)
        })?;
        anyhow::ensure!(
            active == expected,
            "активный слот изменился после подготовки плана, обновление остановлено"
        );
    } else {
        anyhow::ensure!(
            firstgen_repair(session, gpt)?.is_some() == update.repairs_misc(),
            "изменился план восстановления приоритетов в misc, обновление остановлено"
        );
    }
    for image in images {
        crate::flash::write_verified(
            session,
            image.lba,
            image.name,
            &image.bytes,
            restricted,
            progress,
        )
        .map_err(device_error)
        .with_context(|| format!("обновление {}", image.name))?;
    }
    Ok(())
}

/// Only known Capsule-14 speakers qualify for an update without a backup.
struct Device<T: rockusb::Transport = NusbTransport> {
    session: rockusb::LoaderSession<T>,
    serial: String,
    /// Gift serial or batch 0100 on the stock loader.
    firstgen: bool,
    /// The session is our usbplug in RAM (readable above the stock
    /// mask) — as opposed to the stock loader persona.
    usbplug: bool,
}

impl<T: rockusb::Transport> Device<T> {
    fn identity(&self) -> Identity {
        Identity {
            model: Model::Capsula,
            serial: self.serial.clone(),
            firstgen: self.firstgen,
            restricted_loader: !self.usbplug,
        }
    }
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

/// The rockchip platform. Holds the Windows driver session alive for
/// the whole scenario: the supervisor must rebind the board to WinUSB
/// during the userdata write as well.
pub struct Rockchip {
    config: &'static Config,
    drivers: Option<win_drv::Session>,
    device: Option<Device>,
    gpt: Option<crate::gpt::Gpt>,
    prep: Prep,
}

impl Rockchip {
    pub fn new() -> Self {
        Rockchip {
            config: Config::embedded(),
            drivers: None,
            device: None,
            gpt: None,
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
        crate::firmware::READER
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
        self.gpt = None;
        let dev = self.connect_device(wait, progress)?;
        if !dev.usbplug {
            log::info!(
                "{} S/N {} (стоковый лоадер): полный бэкап невозможен — \
                 маска 0xCC выше 32 МиБ, чтение userdata недоступно",
                if dev.firstgen {
                    "первое поколение"
                } else {
                    "несовместимый BootROM"
                },
                dev.serial
            );
        }
        let identity = dev.identity();
        self.device = Some(dev);
        Ok(identity)
    }
}

const FORMAT: Format = Format {
    model: Model::Capsula,
    check_incomplete: crate::inventory::check_incomplete,
    inspect: crate::inventory::inspect,
    verify: crate::inventory::verify,
};

impl Platform for Rockchip {
    fn read_firmware(&mut self, progress: ProgressFn) -> Result<Option<FirmwareInfo>> {
        let dev = self.device.as_mut().context(DeviceDisconnected)?;
        if !dev.usbplug {
            log::info!("стоковый лоадер не позволяет прочитать версию прошивки");
            return Ok(None);
        }
        let s = &mut dev.session;
        prepare_full_read(s, progress)?;
        let (gpt, _) = crate::session::read_gpt(s, progress).map_err(device_error)?;
        let (slot, image) = crate::firmware::read_active_system(
            &gpt,
            |lba, buf| s.read_lba(lba, buf).map_err(device_error),
            progress,
        )?;
        FirmwareInfo::from_device(slot, &image, crate::firmware::read_devinfo).map(Some)
    }

    fn read_jailbreak(&mut self, progress: ProgressFn) -> Result<JailbreakStatus> {
        let image = self.read_data(progress)?;
        Ok(JailbreakStatus::inspect(|| {
            crate::userdata::read_marker(image)
        }))
    }

    fn restricted_loader(&self) -> bool {
        self.device.as_ref().is_some_and(|dev| !dev.usbplug)
    }

    fn firstgen_boot(&mut self, progress: ProgressFn) -> Result<FirstgenBoot> {
        let dev = self.device.as_mut().context(DeviceDisconnected)?;
        anyhow::ensure!(
            dev.firstgen && !dev.usbplug,
            "ожидалась Капсула первого поколения"
        );
        let (gpt, boot) = read_firstgen_boot(&mut dev.session, progress)?;
        self.gpt = Some(gpt);
        Ok(boot)
    }

    fn repair_firstgen_boot(&mut self, progress: ProgressFn) -> Result<()> {
        let dev = self.device.as_mut().context(DeviceDisconnected)?;
        anyhow::ensure!(
            dev.firstgen && !dev.usbplug,
            "ожидалась Капсула первого поколения"
        );
        let gpt = self.gpt.as_ref().context("GPT не прочитан")?;
        write_firstgen_priorities(&mut dev.session, gpt, progress)
    }

    fn read_data(&mut self, progress: ProgressFn) -> Result<Vec<u8>> {
        let dev = self.device.as_mut().context(DeviceDisconnected)?;
        anyhow::ensure!(dev.usbplug, "чтение userdata недоступно");
        let s = &mut dev.session;
        let (gpt, _) = crate::session::read_gpt(s, progress).map_err(device_error)?;
        if let Some(measured) = &self.gpt {
            anyhow::ensure!(
                gpt.find("userdata") == measured.find("userdata"),
                "разметка userdata изменилась"
            );
        }
        crate::firmware::read_partition(
            &gpt,
            "userdata",
            256 * 1024 * 1024,
            |lba, buf| s.read_lba(lba, buf).map_err(device_error),
            progress,
        )
    }

    fn backup_format(&self) -> &'static Format {
        &FORMAT
    }

    fn backup_serial(&self) -> Result<String> {
        Ok(self
            .device
            .as_ref()
            .context(DeviceDisconnected)?
            .serial
            .clone())
    }

    fn capture_backup(&mut self, dir: &Path, progress: ProgressFn) -> Result<catalog::BackupEntry> {
        anyhow::ensure!(
            !self.restricted_loader(),
            "Загрузчик не позволяет снять бэкап."
        );
        jb_core::backup_store::CaptureDirectory::create_with_name(
            dir.parent().context("нет каталога бэкапов")?,
            &jb_core::backup_store::dir_name(&self.backup_serial()?),
        )?;
        let images = self.dump_with_retries(dir, progress)?;
        Self::seal_backup(dir, images)
    }

    fn data_size(
        &mut self,
        backup: Option<&catalog::BackupEntry>,
        progress: ProgressFn,
    ) -> Result<u64> {
        let dev = self.device.as_mut().context(DeviceDisconnected)?;
        // Reuse the GPT read with the first-generation A/B record.
        if !dev.firstgen {
            let (gpt, _) = crate::session::read_gpt(&mut dev.session, progress)
                .map_err(device_error)
                .context("не удалось прочитать GPT колонки")?;
            self.gpt = Some(gpt);
        }
        let gpt = self.gpt.as_ref().context("GPT не прочитан")?;
        let part = crate::firmware::partition(gpt, "userdata")?;
        let size = part.sectors * crate::gpt::LBA_SIZE as u64;
        if let Some(entry) = backup {
            restore::check_layout(entry, gpt)?;
        }
        if !dev.usbplug {
            log::info!("раздел userdata: {} (из GPT колонки)", humansize(size));
        }
        Ok(size)
    }

    fn data_partition(&self) -> &'static str {
        "userdata"
    }

    fn build_data_image(
        &self,
        base: Option<&Path>,
        out: &Path,
        size: u64,
        overlay: &Overlay,
        progress: ProgressFn,
    ) -> Result<Vec<u8>> {
        crate::userdata::build_image(base, out, size, overlay, progress)
            .context("не удалось собрать образ userdata с оверлеем")
    }

    fn update_firmware(
        &mut self,
        update: &Update,
        backup: Option<&catalog::BackupEntry>,
        progress: ProgressFn,
    ) -> Result<()> {
        let dev = self.device.as_mut().context(DeviceDisconnected)?;
        if update.is_firstgen() {
            anyhow::ensure!(
                dev.firstgen && !dev.usbplug && backup.is_none(),
                "ожидалась Капсула первого поколения"
            );
        } else {
            anyhow::ensure!(
                dev.usbplug && backup.is_some(),
                "для обновления нужен полный бэкап"
            );
        }
        let gpt = self.gpt.as_ref().context("GPT не прочитан")?;
        let data = update.download(progress)?;
        let images = crate::rkfw::prepare(&data, update, gpt)?;
        write_update(&mut dev.session, gpt, update, &images, progress)
    }

    fn write_data_image(&mut self, image: &[u8], progress: ProgressFn) -> Result<()> {
        let dev = self.device.as_mut().context(DeviceDisconnected)?;
        let gpt = self.gpt.as_ref().context("GPT не прочитан")?;
        recheck_gpt(&mut dev.session, gpt)?;
        let part = gpt
            .find("userdata")
            .context("нет проверенной разметки userdata")?;
        crate::flash::write_partition(&mut dev.session, part, image, !dev.usbplug, progress)
            .map_err(device_error)
            .context("запись userdata")
    }

    fn restore_set(&mut self, progress: ProgressFn) -> Result<RestoreSet> {
        let dev = self.device.as_mut().context(DeviceDisconnected)?;
        let entry = FORMAT.verified_existing(&FORMAT.parent(), &dev.serial)?;
        restore::plan(&mut dev.session, !dev.usbplug, entry, progress)
    }

    fn write_restore(&mut self, set: &RestoreSet, progress: ProgressFn) -> Result<()> {
        let dev = self.device.as_mut().context(DeviceDisconnected)?;
        set.entry.ensure_identity(Model::Capsula, &dev.serial)?;
        restore::write(&mut dev.session, !dev.usbplug, set, progress)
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
            marker,
        )
    }
}

/// Only gift speakers are still in loader mode. A failed UsbPlug start
/// requires a power cycle, including on batch 0100.
fn degraded_notice(serial: &str) -> Vec<String> {
    let by_serial = crate::firstgen::is_first_generation(serial);
    let reason = if by_serial {
        "Колонка первого поколения уже в режиме загрузчика."
    } else if crate::firstgen::is_batch_0100(serial) {
        "Загрузчик Capsula JB не запустился. Для этой колонки из партии 0100 доступен режим первого поколения."
    } else {
        "Загрузчик Capsula JB не запустился."
    };
    let mut notice = vec![
        reason.into(),
        "Через штатный загрузчик нельзя создать или восстановить копию.".into(),
        "Подключение не меняет данные. Прошивка удалит все данные.".into(),
    ];
    if !by_serial {
        notice.push(
            "Снова переведите колонку в режим загрузчика. Оставьте USB подключённым, \
             отключите питание, зажмите Recovery и снова подайте питание. \
             Через несколько секунд отпустите кнопку."
                .into(),
        );
    }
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

        let loader = crate::loader::embedded().context("не удалось разобрать вшитый лоадер")?;
        let mut bus = crate::session::UsbBus;
        const ATTEMPTS: u32 = 5;
        for attempt in 1..=ATTEMPTS {
            match self.connect_once(&mut bus, &loader, wait, progress) {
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
    fn connect_once<B: crate::session::Bus>(
        &mut self,
        bus: &mut B,
        loader: &rockusb::LoaderContainer,
        wait: Option<Duration>,
        progress: ProgressFn,
    ) -> Result<Device<B::T>, ConnectError> {
        loop {
            let degraded = matches!(self.prep, Prep::StockOnly { .. });
            let goal = if degraded {
                crate::session::Goal::StockLoader
            } else {
                crate::session::Goal::UsbPlug
            };
            let up = crate::session::bring_up(bus, self.config, loader, wait, goal, progress)
                .map_err(|e| match e {
                    crate::session::BringUpError::Cancelled => {
                        ConnectError::WaitEnded(UserCancelled.into())
                    }
                    crate::session::BringUpError::UnknownIdentity => ConnectError::WaitEnded(
                        anyhow!(WaitTimeout)
                            .context("определение серийного номера в режиме загрузчика"),
                    ),
                    // bring_up never surfaces a raw LoaderRejected
                    // under Goal::UsbPlug — it becomes this variant
                    // naming the column (first_generation_or).
                    crate::session::BringUpError::FirstGeneration { serial } => {
                        // The user decides; on "continue" ONLY this column's
                        // stock loader (330d re-entry) is accepted.
                        let notice = degraded_notice(&serial);
                        log::warn!(
                            "полный бэкап невозможен: колонка с S/N {serial} не запускает \
                         загрузчик Capsula JB (первое поколение или несовместимая партия)"
                        );
                        self.prep = Prep::StockOnly { serial };
                        ConnectError::Attention { notice }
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
                    "на шине другая колонка (S/N {}, ожидался S/N {}). Начинаю подключение заново",
                    up.serial,
                    serial
                );
                self.prep = Prep::Fresh;
                continue;
            }
            return Ok(Device {
                session: up.session,
                serial: up.serial,
                firstgen: up.firstgen,
                usbplug: !degraded,
            });
        }
    }

    /// Restart the full dump after a Windows driver rebind.
    fn dump_with_retries(
        &mut self,
        dir: &Path,
        progress: ProgressFn,
    ) -> Result<Vec<catalog::ImageEntry>> {
        const ATTEMPTS: u32 = 5;
        for attempt in 1..=ATTEMPTS {
            match self.dump_once(dir, progress) {
                Ok(images) => return Ok(images),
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
    fn dump_once(&mut self, dir: &Path, progress: ProgressFn) -> Result<Vec<catalog::ImageEntry>> {
        self.ensure_usbplug(progress)?;
        let dev = self.device.as_mut().context(DeviceDisconnected)?;
        let images =
            crate::backup::backup(&mut dev.session, self.config, dir, progress, !dev.usbplug)
                .map_err(device_error)
                .context("снятие бэкапа")?;
        std::fs::write(dir.join("serial.txt"), &dev.serial)?;
        Ok(images)
    }

    /// Seal a finished dump as the v2 backup: hash the small extras,
    /// publish `backup.json` atomically. The image checksums were
    /// streamed during the dump (see [`crate::backup::backup`]).
    fn seal_backup(dir: &Path, images: Vec<catalog::ImageEntry>) -> Result<catalog::BackupEntry> {
        let mut extras = Vec::new();
        for (file, role) in [
            (".gpt.bin", "gpt"),
            ("partition_table.tsv", "partition-table"),
            ("serial.txt", "serial"),
            ("idblock.bin", "idblock"),
        ] {
            let path = dir.join(file);
            extras.push(catalog::FileEntry {
                file: file.into(),
                sha256: jb_core::backup_store::file_sha256(&path)?,
                size: std::fs::metadata(path)?.len(),
                role: role.into(),
            });
        }
        let manifest = BackupManifest {
            format: catalog::FORMAT,
            model: Model::Capsula,
            serial: dir
                .file_name()
                .map(|k| k.to_string_lossy().into_owned())
                .unwrap_or_default(),
            created_utc: jb_core::format::utc_now_iso(),
            tool_version: env!("CARGO_PKG_VERSION").to_string(),
            status: catalog::Status::Complete,
            notes: vec![],
            images,
            extras,
        };
        let entry = catalog::BackupEntry {
            dir: dir.to_owned(),
            manifest,
        };
        crate::inventory::verify(&entry).context("проверка нового бэкапа")?;
        catalog::publish(dir, entry.manifest).context("публикация backup.json")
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
                crate::session::BringUpError::UnknownIdentity => WaitTimeout.into(),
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
mod tests;
