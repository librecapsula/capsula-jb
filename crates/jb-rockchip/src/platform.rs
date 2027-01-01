//! The rockchip [`jb_core::backend::Backend`] and
//! [`jb_core::scenario::Platform`] implementation. The scenario
//! skeleton (jb-core) drives the hooks; this module owns everything
//! device-specific: the Windows driver supervisor, the loader-persona
//! bring-up, the full dump, the ext4 image build and the WRITE_LBA write.
//!
//! On Windows the board hops between devnodes (330d loader, 330e
//! MaskROM/usbplug) and a fresh devnode may be grabbed by a vendor
//! Rockusb driver before our WinUSB package gets it; when that happens
//! the session rebinds the node before we open that mode.

mod restore;

use anyhow::{Context, Result, anyhow};
use jb_core::backend::{Backend, ConnectError, DeviceDisconnected};
use jb_core::backup::Format;
use jb_core::backup_catalog::{self as catalog, BackupManifest};
use jb_core::config::Config;
use jb_core::firmware::FirmwareInfo;
use jb_core::format::humansize;
use jb_core::model::Model;
use jb_core::ota::{BootPriorities, Update};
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

fn read_boot_priorities<T: rockusb::Transport>(
    session: &mut rockusb::LoaderSession<T>,
    progress: ProgressFn,
) -> Result<(crate::gpt::Gpt, BootPriorities)> {
    let (gpt, _) = crate::session::read_gpt(session, progress).map_err(device_error)?;
    let boot = if firstgen_repair(session, &gpt)?.is_some() {
        BootPriorities::RestorePriorities
    } else {
        BootPriorities::Preserve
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
    let restricted = update.is_limited();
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

/// The serial identifies the physical speaker across reconnects.
struct Device<T: rockusb::Transport = NusbTransport> {
    identity: Identity,
    session: rockusb::LoaderSession<T>,
}

/// The rockchip platform. Holds the Windows driver session alive for
/// the whole scenario: the supervisor must rebind the board to WinUSB
/// during the userdata write as well.
pub struct Rockchip {
    model: Model,
    config: &'static Config,
    drivers: Option<win_drv::Session>,
    device: Option<Device>,
    gpt: Option<crate::gpt::Gpt>,
    /// Consent for the stock loader applies only to this serial.
    stock_serial: Option<String>,
}

impl Rockchip {
    pub fn new(model: Model) -> Self {
        Rockchip {
            model,
            config: Config::embedded(),
            drivers: None,
            device: None,
            gpt: None,
            stock_serial: None,
        }
    }

    fn stock_loader_only(&self) -> bool {
        self.model.requires_stock_loader() || self.stock_serial.is_some()
    }
}

impl Default for Rockchip {
    fn default() -> Self {
        Self::new(Model::Capsula)
    }
}

impl Backend for Rockchip {
    fn firmware_reader(&self) -> jb_core::firmware::Reader {
        crate::firmware::READER
    }

    fn name(&self) -> &'static str {
        "rockchip"
    }

    fn prepare_connection(&mut self) -> Result<()> {
        self.drivers = Some(win_drv::Session::start(win_drv::Target::Rockchip)?);
        Ok(())
    }

    fn present(&self) -> Result<bool> {
        match rockusb::current_mode() {
            Ok(mode) if self.stock_loader_only() => Ok(mode == Some(rockusb::DeviceMode::Loader)),
            Ok(mode) => Ok(mode.is_some()),
            // a transient enumeration failure (a devnode mid-rebind on
            // Windows) must not abort the wait — report "not present"
            Err(e) => {
                log::warn!("перечисление USB не удалось ({e}) — попробую снова");
                Ok(false)
            }
        }
    }

    fn wait_hint(&self) -> Option<&str> {
        Some(self.config.connect_text(self.model))
    }

    fn connect(
        &mut self,
        wait: Option<Duration>,
        progress: ProgressFn,
    ) -> Result<Identity, ConnectError> {
        self.gpt = None;
        let loader = crate::loader::embedded().context("не удалось разобрать вшитый лоадер")?;
        let dev = self.connect_once(&mut crate::session::UsbBus, loader, wait, progress)?;
        if dev.identity.restricted_loader {
            log::info!(
                "Режим ограниченной совместимости. Штатный загрузчик, без проверки версии и без бэкапа."
            );
        }
        let identity = dev.identity.clone();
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
    fn model(&self) -> Model {
        self.model
    }

    fn read_firmware(&mut self, progress: ProgressFn) -> Result<Option<FirmwareInfo>> {
        let dev = self.device.as_mut().context(DeviceDisconnected)?;
        if dev.identity.restricted_loader {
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
        self.device
            .as_ref()
            .is_some_and(|dev| dev.identity.restricted_loader)
    }

    fn boot_priorities(&mut self, progress: ProgressFn) -> Result<BootPriorities> {
        let dev = self.device.as_mut().context(DeviceDisconnected)?;
        anyhow::ensure!(
            dev.identity.restricted_loader,
            "ожидался режим ограниченной совместимости"
        );
        let (gpt, boot) = read_boot_priorities(&mut dev.session, progress)?;
        self.gpt = Some(gpt);
        Ok(boot)
    }

    fn repair_boot_priorities(&mut self, progress: ProgressFn) -> Result<()> {
        let dev = self.device.as_mut().context(DeviceDisconnected)?;
        anyhow::ensure!(
            dev.identity.restricted_loader,
            "ожидался режим ограниченной совместимости"
        );
        let gpt = self.gpt.as_ref().context("GPT не прочитан")?;
        write_firstgen_priorities(&mut dev.session, gpt, progress)
    }

    fn read_data(&mut self, progress: ProgressFn) -> Result<Vec<u8>> {
        let dev = self.device.as_mut().context(DeviceDisconnected)?;
        anyhow::ensure!(
            !dev.identity.restricted_loader,
            "чтение userdata недоступно"
        );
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

    fn backup_format(&self) -> Result<&'static Format> {
        anyhow::ensure!(
            self.model == FORMAT.model,
            "Копии {} пока не поддерживаются.",
            self.model.label()
        );
        Ok(&FORMAT)
    }

    fn backup_serial(&self) -> Result<String> {
        Ok(self
            .device
            .as_ref()
            .context(DeviceDisconnected)?
            .identity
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
        let dev = self.device.as_mut().context(DeviceDisconnected)?;
        let images = crate::backup::backup(
            &mut dev.session,
            self.config,
            dir,
            progress,
            dev.identity.restricted_loader,
        )
        .map_err(device_error)
        .context("снятие бэкапа")?;
        std::fs::write(dir.join("serial.txt"), &dev.identity.serial)?;
        Self::seal_backup(dir, images)
    }

    fn data_size(
        &mut self,
        backup: Option<&catalog::BackupEntry>,
        progress: ProgressFn,
    ) -> Result<u64> {
        let dev = self.device.as_mut().context(DeviceDisconnected)?;
        // Limited compatibility already read the GPT with the A/B record.
        if !dev.identity.restricted_loader {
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
        if dev.identity.restricted_loader {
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
        anyhow::ensure!(
            dev.identity.model == update.model(),
            "Пакет не соответствует выбранной модели."
        );
        if update.is_limited() {
            anyhow::ensure!(
                dev.identity.restricted_loader && backup.is_none(),
                "ожидался режим ограниченной совместимости"
            );
        } else {
            anyhow::ensure!(
                !dev.identity.restricted_loader && backup.is_some(),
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
        crate::flash::write_partition(
            &mut dev.session,
            part,
            image,
            dev.identity.restricted_loader,
            progress,
        )
        .map_err(device_error)
        .context("запись userdata")
    }

    fn restore_set(&mut self, progress: ProgressFn) -> Result<RestoreSet> {
        let format = self.backup_format()?;
        let dev = self.device.as_mut().context(DeviceDisconnected)?;
        let entry = format.verified_existing(&format.parent(), &dev.identity.serial)?;
        restore::plan(
            &mut dev.session,
            dev.identity.restricted_loader,
            entry,
            progress,
        )
    }

    fn write_restore(&mut self, set: &RestoreSet, progress: ProgressFn) -> Result<()> {
        let dev = self.device.as_mut().context(DeviceDisconnected)?;
        set.entry
            .ensure_identity(dev.identity.model, &dev.identity.serial)?;
        restore::write(
            &mut dev.session,
            dev.identity.restricted_loader,
            set,
            progress,
        )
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
            jb_adb::Target::Serial {
                expected: &dev.identity.serial,
                fallback_port: None,
            }
        } else {
            jb_adb::Target::Port {
                bus,
                path,
                loader_serial: &dev.identity.serial,
            }
        };
        jb_adb::check(
            (rockusb::USB_VID_ROCKCHIP, rockusb::USB_PID_LINUX_GADGET),
            target,
            stable,
            marker,
        )
    }
}

fn degraded_notice(model: Model, reentry: bool) -> Vec<String> {
    let reason = if reentry {
        "Загрузчик Capsula JB не запустился.".into()
    } else {
        format!("{} уже в режиме загрузчика.", model.label())
    };
    let mut notice = vec![
        reason,
        "Через штатный загрузчик нельзя создать или восстановить копию.".into(),
        "Подключение не меняет данные. Джейлбрейк удалит все данные.".into(),
    ];
    if reentry {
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
    /// Re-enter with the stock loader only after the connection prompt.
    fn connect_once<B: crate::session::Bus>(
        &mut self,
        bus: &mut B,
        loader: &rockusb::LoaderContainer,
        wait: Option<Duration>,
        progress: ProgressFn,
    ) -> Result<Device<B::T>, ConnectError> {
        loop {
            let stock_only = self.stock_serial.is_some();
            let goal = if stock_only {
                crate::session::Goal::StockLoader(self.model)
            } else {
                crate::session::Goal::Detect(self.model)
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
                    crate::session::BringUpError::LimitedCompatibility { serial, reentry } => {
                        let notice = degraded_notice(self.model, reentry);
                        log::warn!(
                            "{} · S/N {serial} · Ограниченный загрузчик",
                            self.model.label()
                        );
                        self.stock_serial = Some(serial);
                        ConnectError::Attention { notice }
                    }
                    e => ConnectError::Fatal(anyhow!(e)),
                })?;
            if let Some(serial) = &self.stock_serial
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
                self.stock_serial = None;
                continue;
            }
            return Ok(Device {
                identity: Identity {
                    model: self.model,
                    serial: up.serial,
                    firstgen: up.firstgen,
                    restricted_loader: stock_only,
                },
                session: up.session,
            });
        }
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
            model: FORMAT.model,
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
}

#[cfg(test)]
mod tests;
