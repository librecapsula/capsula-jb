//! The platform-agnostic jailbreak scenario. One skeleton drives the
//! flow — ensure the backup → check firmware → measure data → confirm →
//! read current data → build → optionally install a stock OTA → write → finish.
//! A platform fills in the device-specific steps through the [`Platform`]
//! trait. The session bring-up itself is the backend's
//! [`crate::backend::Backend::connect`]: the scenario starts with the
//! device already connected. The same skeleton also runs the
//! backup-only flow.
//!
//! Only a flash that includes adbd gets a read-only check after reboot.
//! The result of that check cannot invalidate a successful write.

use crate::backup::{Format, InvalidBackup};
use crate::backup_catalog::BackupEntry;
use crate::config::Config;
use crate::firmware::{FirmwareInfo, RecoveryAvailable};
use crate::model::Model;
use crate::ota::{BootPriorities, Update};
use crate::overlay::{JailbreakStatus, Overlay, WifiNetwork, overlay_marker};
use crate::progress::{AdbStatus, Progress, ProgressFn};
use anyhow::{Context, Result, bail};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Stock firmware can briefly enumerate before the gadget disappears.
pub const ADB_STABLE: Duration = Duration::from_secs(10);

/// Shared by the CLI confirmation and the visible GUI warning.
pub const MISC_REPAIR_NOTICE: &str = "Оба приоритета в misc равны нулю. После записи назначу слоту A приоритет 15, слоту B — 14. У каждого будет 7 попыток загрузки.";

/// Run modifiers, straight from the CLI flags / the GUI settings.
#[derive(Debug, Clone)]
pub struct Params {
    /// Build the image from scratch instead of preserving the live data
    /// (--format-userdata): the partition content does not survive.
    pub format_userdata: bool,
    /// Skip both the check and the capture of the backup (--no-backup).
    pub no_backup: bool,
    /// Put adbd into the overlay and check it after reboot.
    pub adbd: bool,
    /// Skip voice-agent startup and the stock post-OTA self-check.
    pub disable_voice_agent: bool,
    /// Leave the current network configuration untouched unless requested.
    pub wifi: Option<WifiNetwork>,
}

impl Params {
    /// Connecting to a restricted loader grants no consent to lose data.
    pub fn allows_restricted_flash(&self) -> bool {
        self.no_backup && self.format_userdata
    }
}

impl Default for Params {
    fn default() -> Self {
        Params {
            format_userdata: false,
            no_backup: false,
            adbd: true,
            disable_voice_agent: false,
            wifi: None,
        }
    }
}

/// The backup situation of the CONNECTED column, as the local catalog
/// sees it (no device I/O). This is what a UI shows next to the
/// column; the real checksum verification still happens in
/// [`Platform::ensure_backup`] to check the rollback point.
#[derive(Debug, Clone)]
pub enum BackupState {
    None,
    /// An unfinished capture left by an older version.
    Incomplete,
    /// A conflicting or unverified directory must never enable restore or deletion.
    Invalid {
        dir: PathBuf,
        reason: String,
    },
    /// Listed as complete. Verify checksums before using any images.
    Complete {
        dir: PathBuf,
    },
}

impl BackupState {
    /// Preserve the distinction between an absent directory and a failed lookup.
    pub fn checked(dir: PathBuf, result: Result<Self>) -> Self {
        result.unwrap_or_else(|err| Self::Invalid {
            dir,
            reason: format!("{err:#}"),
        })
    }

    /// Only published backups can be restored or deleted.
    pub fn dir(&self) -> Option<&Path> {
        match self {
            Self::Complete { dir } => Some(dir),
            Self::None | Self::Incomplete | Self::Invalid { .. } => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteKind {
    Jailbreak,
    RestoreBackup,
    RecoverBackup,
    RestoreStock,
}

impl WriteKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Jailbreak => "прошивка",
            Self::RestoreBackup => "откат",
            Self::RecoverBackup => "восстановление разметки из бэкапа",
            Self::RestoreStock => "восстановление из OTA",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataAction {
    Preserve,
    ApplyToCurrent,
    Format,
    Restore,
}

/// What actually completed, independent of which screen requested it.
#[derive(Debug, Clone)]
pub struct WriteOutcome {
    pub kind: WriteKind,
    /// The completed write and read-back, independent of the latest boot check.
    pub message: String,
    pub adb: Option<AdbStatus>,
}

impl WriteOutcome {
    pub fn summary(&self) -> String {
        if self.kind != WriteKind::Jailbreak {
            return self.message.clone();
        }
        let boot = match self.adb {
            Some(AdbStatus::Unavailable(_)) => "Запуск не подтверждён.",
            Some(_) => "Запуск подтверждён.",
            None => "Проверка запуска отключена.",
        };
        format!("{} {boot}", self.message)
    }
}

/// Rollback point verified for this specific plan, independent of any earlier preview.
#[derive(Clone, Debug)]
pub struct PlanBackup {
    pub created_utc: String,
    /// Only layout recovery requires a recognisable stock version in the backup.
    pub recovery_version: Option<String>,
}

impl PlanBackup {
    fn new(entry: &BackupEntry, version: Option<&str>) -> Self {
        Self {
            created_utc: entry.manifest.created_utc.clone(),
            recovery_version: version.map(str::to_owned),
        }
    }
}

/// The write about to happen, as the confirmation prompt sees it.
#[derive(Clone, Debug)]
pub struct WritePlan {
    pub model: Model,
    /// The partition name as the platform calls it (userdata on
    /// rockchip, data on amlogic).
    pub partition: &'static str,
    /// Image size in bytes, or the package size for a stock-only update.
    pub size: u64,
    pub data: DataAction,
    pub backup: Option<PlanBackup>,
    pub kind: WriteKind,
    /// Optional stock firmware installation covered by the same consent.
    pub update: Option<Update>,
    /// The full human description of the write mode.
    pub mode: String,
}

impl WritePlan {
    /// Also used in public issue reports. Do not copy the free-form prompt,
    /// backup metadata or values read from the device here.
    pub fn summary(&self) -> String {
        let data = match self.data {
            DataAction::Preserve => "без изменений",
            DataAction::ApplyToCurrent => "текущие",
            DataAction::Format => "очистить",
            DataAction::Restore => "из бэкапа",
        };
        let backup = if self.backup.is_none() {
            "пропущен"
        } else {
            "проверен"
        };
        let mut line = format!(
            "{} · {} байт · данные — {data} · бэкап {backup}",
            self.kind.label(),
            self.size
        );
        if let Some(update) = &self.update {
            line.push_str(&format!(" · OTA {} · ", update.target_version()));
            if let Some(slot) = update.active_slot() {
                line.push_str(&format!("слот {slot}"));
            } else {
                line.push_str("оба слота");
                if update.repairs_misc() {
                    line.push_str(" · восстановить приоритеты в misc");
                }
            }
        } else if self.kind == WriteKind::RestoreStock {
            let version = self.model.firmware_version();
            line.push_str(&format!(" · {version} · оба слота"));
        }
        line
    }
}

/// Confirmation callback: log the prompt and ask; an error aborts the
/// run before anything is written. The CLI accepts the plan with --yes.
pub type Confirm<'a> = &'a dyn Fn(&WritePlan) -> Result<()>;

/// Resolve the live firmware and verify rollback coverage before confirmation.
pub type CheckFirmware<'a> =
    &'a dyn Fn(&mut dyn Platform, Option<&BackupEntry>) -> Result<Option<Update>>;

/// The device-specific steps of the scenario: every hook may talk to
/// the device (on amlogic, through reconnect windows) — the skeleton
/// only fixes the order. The device is already connected
/// ([`crate::backend::Backend::connect`]) when the hooks run.
pub trait Platform {
    /// Select the overlay for the actual speaker, independently of any OTA.
    fn model(&self) -> Model;

    /// Read the active system from the speaker. Only a restricted loader
    /// that cannot access system may return None. Read errors must propagate.
    fn read_firmware(&mut self, progress: ProgressFn) -> Result<Option<FirmwareInfo>>;

    /// Inspect live data after a successful firmware read. An unreadable
    /// filesystem gives Unknown, while USB and reconnect errors propagate.
    fn read_jailbreak(&mut self, progress: ProgressFn) -> Result<JailbreakStatus>;

    /// Only models that support backups have a catalog format.
    fn backup_format(&self) -> Result<&'static Format>;
    fn backup_serial(&self) -> Result<String>;

    /// Capture into an empty working directory, verify and seal the manifest.
    fn capture_backup(&mut self, dir: &Path, progress: ProgressFn) -> Result<BackupEntry>;

    fn ensure_backup(&mut self, progress: ProgressFn) -> Result<BackupEntry> {
        let format = self.backup_format()?;
        let serial = self.backup_serial()?;
        format.ensure(&format.parent(), &serial, |dir| {
            self.capture_backup(dir, progress)
        })
    }

    fn backup_state(&self) -> BackupState {
        let Ok(format) = self.backup_format() else {
            return BackupState::None;
        };
        self.backup_serial().map_or(BackupState::None, |serial| {
            format.state(&format.parent(), &serial)
        })
    }

    /// Logical size of the data partition, bytes (the size the image
    /// must be built to).
    fn data_size(&mut self, backup: Option<&BackupEntry>, progress: ProgressFn) -> Result<u64>;

    /// The partition name as the platform calls it, for the
    /// confirmation line.
    fn data_partition(&self) -> &'static str;

    /// A restricted loader cannot read the data partition at all.
    fn restricted_loader(&self) -> bool {
        false
    }

    /// Validate A/B without selecting a slot or inspecting boot or system.
    fn boot_priorities(&mut self, _progress: ProgressFn) -> Result<BootPriorities> {
        bail!("проверка misc недоступна для этой модели")
    }

    /// Only after both firmware slots and any planned data write succeeded.
    fn repair_boot_priorities(&mut self, _progress: ProgressFn) -> Result<()> {
        bail!("восстановление приоритетов недоступно для этой модели")
    }

    /// The entire current partition, independent of previews and backup files.
    fn read_data(&mut self, progress: ProgressFn) -> Result<Vec<u8>>;

    /// Build the data partition image with the overlay files: EXACTLY
    /// `size` bytes. Return the verified bytes, never reopen a file after OTA.
    fn build_data_image(
        &self,
        base: Option<&Path>,
        out: &Path,
        size: u64,
        overlay: &Overlay,
        progress: ProgressFn,
    ) -> Result<Vec<u8>>;

    /// Download, validate and install the stock slot images without rebooting.
    fn update_firmware(
        &mut self,
        update: &Update,
        backup: Option<&BackupEntry>,
        progress: ProgressFn,
    ) -> Result<()>;

    /// Write the built image, including platform-specific verification.
    fn write_data_image(&mut self, image: &[u8], progress: ProgressFn) -> Result<()>;

    /// Verify the entire backup and its compatibility with the live target.
    fn restore_set(&mut self, progress: ProgressFn) -> Result<RestoreSet>;

    /// Write the restore set back to the device — everything that can
    /// be restored (plus the restorable platform metadata: the GPT and
    /// the idblock on rockchip; the device-unique AML-reserved areas
    /// and the environment on amlogic are NEVER written). Called after
    /// the confirmation. The platform owns read-back verification.
    fn write_restore(&mut self, set: &RestoreSet, progress: ProgressFn) -> Result<()>;

    /// Check a fully verified local backup against the recovery target.
    /// This is the intended stock layout, even when the current OS is foreign.
    fn verify_recovery_backup(&self, _entry: &BackupEntry, _info: &FirmwareInfo) -> Result<()> {
        bail!("восстановление разметки из бэкапа не поддерживается для этой модели")
    }

    /// Only the two boot/system pairs and data, bound to the confirmed manifest.
    fn write_recovery(&mut self, _source: RecoverySource<'_>, _progress: ProgressFn) -> Result<()> {
        bail!("восстановление разметки не поддерживается для этой модели")
    }

    /// Reboot the device after a flash or a restore.
    fn finish(&mut self, progress: ProgressFn) -> Result<()>;

    /// Verify the running overlay over ADB and read wlan0 when available.
    fn check_adb(&self, stable: Duration, marker: &str) -> Result<Option<Ipv4Addr>>;
}

/// The confirmed manifest is the only inventory used for normal restore.
pub struct RestoreSet {
    pub entry: BackupEntry,
    /// Platform-specific metadata included in or excluded from the write.
    pub note: &'static str,
    pub extra_bytes: u64,
}

/// The jailbreak flow over any platform. Return the stock update, if installed.
pub fn jailbreak(
    platform: &mut dyn Platform,
    params: &Params,
    check_firmware: CheckFirmware,
    confirm: Confirm,
    progress: ProgressFn,
) -> Result<(Option<Update>, WriteOutcome)> {
    let (update, outcome, _) = flash(platform, params, check_firmware, confirm, progress)?;
    Ok((update, outcome))
}

/// Keep only the identity of this installation and whether Wi-Fi was requested.
/// A retry must not use a new marker or retain the user's network credentials.
pub(crate) struct AdbCheck {
    marker: String,
    wifi_requested: bool,
}

impl AdbCheck {
    pub(crate) fn run(&self, platform: &dyn Platform, progress: ProgressFn) -> AdbStatus {
        progress(Progress::WaitingForAdb);
        log::info!("Жду подключения по ADB через USB, затем проверю IP-адрес Wi-Fi…");
        let status = match platform.check_adb(ADB_STABLE, &self.marker) {
            Ok(Some(ip)) => AdbStatus::Connected(ip),
            Ok(None) => AdbStatus::NoIp {
                wifi_requested: self.wifi_requested,
            },
            Err(error) => {
                AdbStatus::Unavailable(format!("Не удалось проверить ADB по USB. {error}"))
            }
        };
        progress(Progress::AdbChecked(status.clone()));
        status
    }
}

pub(crate) fn flash(
    platform: &mut dyn Platform,
    params: &Params,
    check_firmware: CheckFirmware,
    confirm: Confirm,
    progress: ProgressFn,
) -> Result<(Option<Update>, WriteOutcome, Option<AdbCheck>)> {
    let model = platform.model();
    let restricted = platform.restricted_loader();
    let (backup, update) = if restricted {
        anyhow::ensure!(
            params.allows_restricted_flash(),
            "Загрузчик не позволяет снять бэкап или прочитать текущие данные. \
             Для прошивки с удалением всех данных укажите --no-backup --format-userdata."
        );
        let update = Update::limited(model, platform.boot_priorities(progress)?)?;
        (None, Some(update))
    } else {
        anyhow::ensure!(
            !model.requires_stock_loader(),
            "Для {} нужен штатный загрузчик.",
            model.label()
        );
        let backup = if params.no_backup {
            None
        } else {
            let entry = platform.ensure_backup(progress)?;
            entry
                .require_rollback_image(platform.data_partition())
                .context("проверка возможности отката")?;
            Some(entry)
        };
        let update = check_firmware(platform, backup.as_ref())?;
        if let Some(update) = &update {
            anyhow::ensure!(
                update.model() == model,
                "Пакет не соответствует выбранной модели."
            );
            anyhow::ensure!(
                !update.is_limited() && backup.is_some(),
                "для обновления активного слота нужен полный бэкап"
            );
        }
        (backup, update)
    };
    let size = platform.data_size(backup.as_ref(), progress)?;
    let fresh = params.format_userdata;
    let mut mode = String::from(if fresh {
        "Все данные и сети Wi-Fi на колонке будут удалены."
    } else {
        "Применю джейлбрейк к текущим данным колонки."
    });
    if params.no_backup {
        mode.push_str("\nБез проверки и создания бэкапа.");
    }
    if restricted {
        mode.push_str("\nСверьте выбранную модель и серийный номер.");
        mode.push_str("\nЗагрузчик не позволяет полностью проверить запись чтением.");
    }
    let repair_misc = update.as_ref().is_some_and(Update::repairs_misc);
    if repair_misc {
        mode.push('\n');
        mode.push_str(MISC_REPAIR_NOTICE);
    }
    if params.adbd {
        mode.push_str("\nADB по USB и Wi-Fi без пароля.");
    } else {
        mode.push_str("\nБез установки ADB.");
    }
    if params.disable_voice_agent {
        mode.push_str("\nОтключу автозапуск помощника и самопроверку после обновления.");
    }
    if params.wifi.is_some() {
        mode.push_str(if fresh {
            "\nОстанется только выбранная сеть Wi-Fi."
        } else {
            "\nОбновлю выбранную сеть Wi-Fi. Остальные сети сохранятся."
        });
    }
    let plan = WritePlan {
        model,
        partition: platform.data_partition(),
        size,
        data: if fresh {
            DataAction::Format
        } else {
            DataAction::ApplyToCurrent
        },
        backup: backup.as_ref().map(|entry| PlanBackup::new(entry, None)),
        kind: WriteKind::Jailbreak,
        update,
        mode,
    };
    // Nothing has been written at this point, so a refusal is safe.
    confirm(&plan)?;

    log::info!(
        "{}: {}",
        plan.partition,
        if fresh {
            "подтверждено форматирование"
        } else {
            "читаю текущие данные колонки для прошивки"
        }
    );
    let marker = overlay_marker();
    let overlay = Overlay::new(model, marker.clone(), params);
    // Even an unmodified Wi-Fi profile contains credentials. Both images
    // are private to this operation and dropped on any return, including errors.
    let private_dir = crate::backup_store::private_tempdir(Path::new("work"), "flash-")?;
    let out = private_dir.path().join("userdata.img");
    let base = if fresh {
        None
    } else {
        // A preview or rollback point can be stale. Always read after consent.
        let data = platform
            .read_data(progress)
            .context("чтение текущих данных колонки")?;
        anyhow::ensure!(
            size > 0 && data.len() as u64 == size,
            "размер текущего раздела {} не совпал: прочитано {} из {size} байт",
            plan.partition,
            data.len()
        );
        let path = private_dir.path().join("current.img");
        std::fs::write(&path, data).context("сохранение временного снимка данных")?;
        Some(path)
    };
    // A bad overlay or a full work disk must fail before the first flash write.
    let image = platform.build_data_image(base.as_deref(), &out, size, &overlay, progress)?;
    anyhow::ensure!(
        size > 0 && image.len() as u64 == size,
        "размер собранного образа не совпадает с размером раздела {}",
        plan.partition
    );
    drop(private_dir);
    if let Some(update) = &plan.update {
        platform
            .update_firmware(update, backup.as_ref(), progress)
            .context("обновление прошивки")?;
        log::info!("прошивка записана, перехожу к записи {}", plan.partition);
    }
    platform.write_data_image(&image, progress)?;
    drop(image);
    finish_update(platform, repair_misc, progress)?;
    let check = params.adbd.then_some(AdbCheck {
        marker,
        wifi_requested: params.wifi.is_some(),
    });
    let adb = check.as_ref().map(|check| check.run(platform, progress));
    Ok((
        plan.update,
        WriteOutcome {
            kind: plan.kind,
            message: if repair_misc {
                "Прошивка записана. Приоритеты загрузки восстановлены и проверены.".into()
            } else {
                "Прошивка записана.".into()
            },
            adb,
        },
        check,
    ))
}

/// Restore only an existing, verified capture. Never take a new backup here.
pub fn restore(
    platform: &mut dyn Platform,
    confirm: Confirm,
    progress: ProgressFn,
) -> Result<WriteOutcome> {
    anyhow::ensure!(
        !platform.restricted_loader(),
        "Загрузчик не позволяет проверить запись всех разделов. Восстановление недоступно."
    );
    let set = platform.restore_set(progress)?;
    set.entry
        .require_rollback_image(platform.data_partition())
        .context(InvalidBackup)?;
    let manifest = &set.entry.manifest;
    let total = manifest
        .images
        .iter()
        .try_fold(set.extra_bytes, |sum, image| sum.checked_add(image.size))
        .context("суммарный размер образов выходит за допустимые пределы")?;
    let date = &manifest.created_utc;
    let names = manifest
        .images
        .iter()
        .map(|i| i.partition.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    log::info!("Бэкап от {date} · разделы {names}");
    let plan = WritePlan {
        model: platform.model(),
        partition: "все разделы",
        size: total,
        data: DataAction::Restore,
        backup: Some(PlanBackup::new(&set.entry, None)),
        kind: WriteKind::RestoreBackup,
        update: None,
        mode: format!(
            "Бэкап от {date}. Текущие данные и настройки будут заменены данными из этой копии.\n{}",
            set.note
        ),
    };
    // Nothing has been written at this point, so a refusal is safe.
    confirm(&plan)?;
    platform.write_restore(&set, progress)?;
    platform.finish(progress)?;
    Ok(WriteOutcome {
        kind: plan.kind,
        message: format!("Восстановление завершено. Данные возвращены из бэкапа от {date}."),
        adb: None,
    })
}

/// Finalise only after every partition covered by the plan was written.
fn finish_update(
    platform: &mut dyn Platform,
    repair_misc: bool,
    progress: ProgressFn,
) -> Result<()> {
    if repair_misc {
        platform
            .repair_boot_priorities(progress)
            .context("восстановление приоритетов в misc")?;
    }
    platform.finish(progress)
}

/// Install only the manufacturer's signed images. Do not prepare or write userdata.
pub(crate) fn install_stock(
    platform: &mut dyn Platform,
    confirm: Confirm,
    progress: ProgressFn,
) -> Result<WriteOutcome> {
    let model = platform.model();
    anyhow::ensure!(
        model.requires_stock_loader() && platform.restricted_loader(),
        "ожидался штатный загрузчик {}",
        model.label()
    );
    let update = Update::limited(model, platform.boot_priorities(progress)?)?;
    let mut mode = String::from(
        "Сверьте модель и серийный номер. Установка пройдёт без бэкапа. Раздел userdata не изменится. Установленный ранее джейлбрейк сохранится. Загрузчик не позволяет полностью проверить запись чтением.",
    );
    if update.repairs_misc() {
        mode.push('\n');
        mode.push_str(MISC_REPAIR_NOTICE);
    }
    confirm(&WritePlan {
        model,
        kind: WriteKind::RestoreStock,
        partition: "system, boot, vbmeta (B, A)",
        size: update.download_size(),
        data: DataAction::Preserve,
        backup: None,
        update: Some(update.clone()),
        mode,
    })?;
    platform.update_firmware(&update, None, progress)?;
    finish_update(platform, update.repairs_misc(), progress)?;
    Ok(WriteOutcome {
        kind: WriteKind::RestoreStock,
        message: format!(
            "Штатная прошивка {} записана в оба слота. Раздел userdata не изменялся.",
            update.target_version()
        ),
        adb: None,
    })
}

/// A separate destructive operation. Neither source can fall back to the other.
#[derive(Clone, Copy)]
pub enum RecoverySource<'a> {
    Ota,
    Backup {
        entry: &'a BackupEntry,
        version: &'a str,
    },
}

pub fn recover_layout(
    platform: &mut dyn Platform,
    offer: &RecoveryAvailable,
    source: RecoverySource<'_>,
    confirm: Confirm,
    progress: ProgressFn,
) -> Result<WriteOutcome> {
    let stock_version = platform.model().firmware_version();
    let host = &Config::embedded().ota_host;
    let (kind, mode) = match source {
        RecoverySource::Ota => (
            WriteKind::RestoreStock,
            format!(
                "{offer}\nСкачаю штатную прошивку {stock_version} с {host}. \
                 Верну штатную разметку, оба слота и загрузку U-Boot.\n\
                 Все данные на колонке будут удалены. Копии на компьютере сохранятся."
            ),
        ),
        RecoverySource::Backup { entry, version } => (
            WriteKind::RecoverBackup,
            format!(
                "{offer}\nБэкап колонки {} от {} · прошивка {version}.\n\
                 Верну штатную разметку, оба слота, загрузку U-Boot и данные из копии. \
                 Более поздние изменения будут потеряны.",
                entry.manifest.serial, entry.manifest.created_utc
            ),
        ),
    };
    confirm(&WritePlan {
        model: platform.model(),
        kind,
        partition: "boot_a, boot_b, system_a, system_b, data",
        size: offer.size,
        data: match source {
            RecoverySource::Ota => DataAction::Format,
            RecoverySource::Backup { .. } => DataAction::Restore,
        },
        backup: match source {
            RecoverySource::Ota => None,
            RecoverySource::Backup { entry, version } => {
                Some(PlanBackup::new(entry, Some(version)))
            }
        },
        update: None,
        mode,
    })?;
    platform.write_recovery(source, progress)?;
    platform.finish(progress)?;
    let message = match source {
        RecoverySource::Ota => {
            format!("Оба слота восстановлены из OTA {stock_version}. Данные очищены.")
        }
        RecoverySource::Backup { entry, .. } => format!(
            "Разметка, оба слота и данные восстановлены из бэкапа от {}.",
            entry.manifest.created_utc
        ),
    };
    Ok(WriteOutcome {
        kind,
        message,
        adb: None,
    })
}

/// Capture or verify a backup without writing to the speaker.
pub fn backup(platform: &mut dyn Platform, progress: ProgressFn) -> Result<BackupEntry> {
    anyhow::ensure!(
        !platform.restricted_loader(),
        "Загрузчик не позволяет прочитать все разделы. Создание бэкапа недоступно."
    );
    let entry = platform.ensure_backup(progress)?;
    log::info!("Данные колонки не изменены.");
    Ok(entry)
}
