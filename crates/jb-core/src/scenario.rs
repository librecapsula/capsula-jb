//! The platform-agnostic jailbreak scenario. One skeleton drives the
//! flow — ensure the backup → check firmware → measure data → confirm →
//! build data → optionally install a stock OTA → write data → finish.
//! A platform fills in the device-specific steps through the [`Platform`]
//! trait. The session bring-up itself is the backend's
//! [`crate::backend::Backend::connect`]: the scenario starts with the
//! device already connected. The same skeleton also runs the
//! backup-only flow.
//!
//! Only a flash that includes adbd gets a read-only check after reboot.
//! The result of that check cannot invalidate a successful write.

use crate::backup_catalog::{BackupEntry, Status};
use crate::firmware::{FirmwareInfo, REQUIRED_VERSION, RecoveryAvailable};
use crate::ota::Update;
use crate::overlay::{JailbreakStatus, Overlay, WifiNetwork, overlay_marker};
use crate::progress::{AdbStatus, Progress, ProgressFn};
use anyhow::{Context, Result, bail};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Stock firmware can briefly enumerate before the gadget disappears.
pub const ADB_STABLE: Duration = Duration::from_secs(10);

/// Run modifiers, straight from the CLI flags / the GUI settings.
#[derive(Debug, Clone)]
pub struct Params {
    /// Build the image from scratch even when a verified base exists
    /// (--format-userdata): the partition content does not survive.
    pub format_userdata: bool,
    /// Skip both the check and the capture of the backup (--no-backup).
    pub no_backup: bool,
    /// Put adbd into the overlay and check it after reboot.
    pub adbd: bool,
    pub disable_voice_agent: bool,
    /// Leave the captured network configuration untouched unless requested.
    pub wifi: Option<WifiNetwork>,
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
/// [`Platform::ensure_backup`] before a capture becomes the base of
/// the only copy.
#[derive(Debug, Clone)]
pub enum BackupState {
    None,
    /// An unfinished capture is a checkpoint, not a published backup.
    Incomplete {
        resumable: bool,
    },
    /// Listed as complete. Verify checksums before using any images.
    Complete {
        dir: PathBuf,
    },
    /// A published partial capture cannot serve as a base, but may
    /// still contain intact partitions for restore.
    Partial {
        dir: PathBuf,
        why: Vec<String>,
    },
}

impl BackupState {
    /// Only published backups can be restored or deleted.
    pub fn dir(&self) -> Option<&Path> {
        match self {
            Self::Complete { dir } | Self::Partial { dir, .. } => Some(dir),
            Self::None | Self::Incomplete { .. } => None,
        }
    }
}

impl From<BackupEntry> for BackupState {
    fn from(entry: BackupEntry) -> Self {
        let BackupEntry { dir, manifest } = entry;
        match manifest.status {
            Status::Complete => Self::Complete { dir },
            Status::Partial => {
                let mut why = manifest.notes;
                if why.is_empty() {
                    why.push("бэкап снят с оговорками".into());
                }
                Self::Partial { dir, why }
            }
        }
    }
}

/// What [`Platform::ensure_backup`] delivers: the backup decision is
/// made (a new capture taken or an existing one reused).
pub struct Prepared {
    /// Verified capture of the data partition usable as the patch base.
    /// None = build from scratch (no capture, a capture that cannot
    /// serve as a base, or --no-backup).
    pub base: Option<PathBuf>,
    /// A new capture was taken this run.
    pub dumped: bool,
    /// The capture directory, for the backup-only report. None when no
    /// capture was considered (--no-backup).
    pub dir: Option<PathBuf>,
    /// The capture is fully intact; false = taken with caveats the
    /// platform warns about (the first-generation 0xCC mask, bad
    /// blocks...).
    pub complete: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteKind {
    Jailbreak,
    RestoreBackup,
    RecoverBackup,
    RestoreStock,
}

/// The write about to happen, as the confirmation prompt sees it. The
/// platform wording (filesystem, what survives) is baked into `mode`
/// by [`Platform::describe_write`].
#[derive(Clone, Debug)]
pub struct WritePlan {
    /// The partition name as the platform calls it (userdata on
    /// rockchip, data on amlogic).
    pub partition: &'static str,
    /// Image size in bytes — exactly the partition size: the image must
    /// cover the partition and fit it.
    pub size: u64,
    /// The image is built from scratch: the current partition content
    /// does not survive.
    pub fresh: bool,
    /// --no-backup run.
    pub no_backup: bool,
    pub kind: WriteKind,
    /// Optional stock firmware installation covered by the same consent.
    pub update: Option<Update>,
    /// The full human description of the write mode.
    pub mode: String,
}

/// Confirmation callback: log the prompt and ask; an error aborts the
/// run before anything is written. The CLI accepts the plan with --yes.
pub type Confirm<'a> = &'a dyn Fn(&WritePlan) -> Result<()>;

/// Resolve the live firmware and verify rollback coverage before confirmation.
pub type CheckFirmware<'a> = &'a dyn Fn(&mut dyn Platform, &Prepared) -> Result<Option<Update>>;

/// The device-specific steps of the scenario: every hook may talk to
/// the device (on amlogic, through reconnect windows) — the skeleton
/// only fixes the order. The device is already connected
/// ([`crate::backend::Backend::connect`]) when the hooks run.
pub trait Platform {
    /// Read the active system from the speaker. Only a restricted loader
    /// that cannot access system may return None. Read errors must propagate.
    fn read_firmware(&mut self, progress: ProgressFn) -> Result<Option<FirmwareInfo>>;

    /// Inspect live data after a successful firmware read. An unreadable
    /// filesystem gives Unknown, while USB and reconnect errors propagate.
    fn read_jailbreak(&mut self, progress: ProgressFn) -> Result<JailbreakStatus>;

    /// Settle the backup: capture it (a checkpoint loop where the
    /// platform needs one) or find the verified capture of this column.
    /// `no_backup` skips both the check and the capture; the session
    /// the hooks run over is kept in the platform state.
    fn ensure_backup(&mut self, no_backup: bool, progress: ProgressFn) -> Result<Prepared>;

    /// The connected column's [`BackupState`] from the local catalog
    /// (pure filesystem, no device I/O).
    fn backup_state(&self) -> BackupState;

    /// Logical size of the data partition, bytes (the size the image
    /// must be built to).
    fn data_size(&mut self, progress: ProgressFn) -> Result<u64>;

    /// The partition name as the platform calls it, for the
    /// confirmation line.
    fn data_partition(&self) -> &'static str;

    fn describe_write(&self, fresh: bool, no_backup: bool) -> String;

    fn describe_restore(&self) -> String;

    /// Build the data partition image with the overlay files: EXACTLY
    /// `size` bytes, patching `base` when given (and `fresh` is false),
    /// from scratch otherwise.
    fn build_data_image(
        &self,
        base: Option<&Path>,
        out: &Path,
        size: u64,
        overlay: &Overlay,
        progress: ProgressFn,
    ) -> Result<()>;

    /// Download, validate and install the stock slot images without rebooting.
    fn update_firmware(&mut self, update: &Update, progress: ProgressFn) -> Result<()>;

    /// Write the built image, including platform-specific verification.
    fn write_data_image(&mut self, image: &Path, progress: ProgressFn) -> Result<()>;

    /// The full-restore set of the connected column: every INTACT
    /// partition image of the verified capture, with the partitions
    /// whose capture is garbage/short (the first-generation 0xCC mask,
    /// amlogic bad blocks) reported in `skipped` — those must never be
    /// flashed back. An Err means there is no verified capture at all.
    fn restore_set(&mut self) -> Result<RestoreSet>;

    /// Write the restore set back to the device — everything that can
    /// be restored (plus the restorable platform metadata: the GPT and
    /// the idblock on rockchip; the device-unique AML-reserved areas
    /// and the environment on amlogic are NEVER written). Called after
    /// the confirmation. The platform owns read-back verification.
    fn write_restore(&mut self, items: &[RestoreItem], progress: ProgressFn) -> Result<()>;

    /// Validate the capture against the previously probed target, without USB I/O.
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

    /// The backup-only flow's result line (platform wording: what was
    /// captured, where, and the caveats).
    fn report_backup(&self, prepared: &Prepared);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreItem {
    pub partition: String,
    pub image: PathBuf,
    pub size: u64,
    pub sha256: String,
}

/// Intact images in manifest order, plus the omissions for the write prompt.
pub struct RestoreSet {
    pub items: Vec<RestoreItem>,
    pub skipped: Vec<String>,
}

impl RestoreSet {
    /// Each platform verifies its capture before selecting the images.
    pub fn from_verified(entry: BackupEntry) -> Self {
        let mut items = Vec::new();
        let mut skipped = Vec::new();
        for img in entry.manifest.images {
            if img.complete {
                items.push(RestoreItem {
                    partition: img.partition,
                    image: entry.dir.join(img.file),
                    size: img.size,
                    sha256: img.sha256,
                });
            } else {
                skipped.push(img.partition);
            }
        }
        Self { items, skipped }
    }
}

/// The jailbreak flow over any platform. Return the stock update, if
/// installed and verified.
pub fn jailbreak(
    platform: &mut dyn Platform,
    params: &Params,
    check_firmware: CheckFirmware,
    confirm: Confirm,
    progress: ProgressFn,
) -> Result<Option<Update>> {
    let prepared = platform.ensure_backup(params.no_backup, progress)?;
    let update = check_firmware(platform, &prepared)?;
    let size = platform.data_size(progress)?;
    let base = prepared
        .base
        .as_deref()
        .filter(|_| !params.format_userdata && !params.no_backup);
    let fresh = base.is_none();
    let mut mode = platform.describe_write(fresh, params.no_backup);
    if params.adbd {
        mode.push_str("\nADB по USB и Wi-Fi будет доступен без пароля.");
    } else {
        mode.push_str("\nБез установки ADB.");
    }
    if params.disable_voice_agent {
        mode.push_str("\nАвтозапуск штатного voice-agent будет отключён.");
    }
    if params.wifi.is_some() {
        mode.push_str(if fresh {
            "\nВ чистом разделе будет только выбранная сеть Wi-Fi."
        } else {
            "\nСети Wi-Fi из бэкапа сохранятся. Выбранная сеть получит наивысший приоритет."
        });
    }
    let plan = WritePlan {
        partition: platform.data_partition(),
        size,
        fresh,
        no_backup: params.no_backup,
        kind: WriteKind::Jailbreak,
        update,
        mode,
    };
    // Nothing has been written at this point, so a refusal is safe.
    confirm(&plan)?;

    let marker = overlay_marker();
    let overlay = Overlay::new(marker.clone(), params);
    // A configured image contains a usable network key. Keep it private
    // and discard it on both success and failure.
    let private_dir = if params.wifi.is_some() {
        std::fs::create_dir_all("work")?;
        let mut builder = tempfile::Builder::new();
        builder.prefix("wifi-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        Some(builder.tempdir_in("work")?)
    } else {
        None
    };
    let out = private_dir
        .as_ref()
        .map_or(Path::new("work"), |dir| dir.path())
        .join("userdata.img");
    // A bad overlay or a full work disk must fail before the first flash write.
    platform.build_data_image(base, &out, size, &overlay, progress)?;
    if let Some(update) = &plan.update {
        platform
            .update_firmware(update, progress)
            .context("обновление прошивки")?;
        log::info!(
            "прошивка записана и проверена, перехожу к записи {}",
            plan.partition
        );
    }
    platform.write_data_image(&out, progress)?;
    drop(private_dir);
    platform.finish(progress)?;
    if params.adbd {
        log::info!("Прошивка успешно завершена.");
        progress(Progress::WaitingForAdb);
        log::info!("Ждём появления колонки по ADB через USB, затем проверим IP-адрес Wi-Fi…");
        let status = match platform.check_adb(ADB_STABLE, &marker) {
            Ok(Some(ip)) => AdbStatus::Connected(ip),
            Ok(None) => AdbStatus::NoIp {
                wifi_requested: params.wifi.is_some(),
            },
            Err(error) => {
                AdbStatus::Unavailable(format!("Не удалось проверить ADB по USB. {error}"))
            }
        };
        progress(Progress::AdbChecked(status));
    } else {
        log::info!("Прошивка успешно завершена. Проверка ADB отключена.");
    }
    Ok(plan.update)
}

/// Restore only an existing, verified capture. Never call ensure_backup:
/// it can create a snapshot of the current device or replace a damaged
/// backup with it, destroying the very rollback point we need.
pub fn restore(platform: &mut dyn Platform, confirm: Confirm, progress: ProgressFn) -> Result<()> {
    let RestoreSet { items, skipped } = platform.restore_set()?;
    if items.is_empty() {
        bail!(
            "восстановление невозможно: в захвате этой колонки нет ни \
             одного целого образа{}",
            if skipped.is_empty() {
                String::new()
            } else {
                format!(" (все нецелые: {})", skipped.join(", "))
            }
        );
    }
    // The per-image size sanity (the capture must fit the partition as
    // it is now — bad blocks may have grown it) is the platform's, in
    // write_restore: only it knows the live tables.
    let total = items
        .iter()
        .try_fold(0_u64, |sum, item| sum.checked_add(item.size))
        .context("суммарный размер образов выходит за допустимые пределы")?;
    let mut mode = platform.describe_restore();
    if !skipped.is_empty() {
        mode.push_str(&format!(
            "; пропущены (захват нецелый): {}",
            skipped.join(", ")
        ));
    }
    let plan = WritePlan {
        partition: "все разделы",
        size: total,
        fresh: false,
        no_backup: false,
        kind: WriteKind::RestoreBackup,
        update: None,
        mode,
    };
    // Nothing has been written at this point, so a refusal is safe.
    confirm(&plan)?;
    platform.write_restore(&items, progress)?;
    platform.finish(progress)?;
    log::info!("восстановление завершено");
    Ok(())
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
) -> Result<()> {
    let (kind, mode) = match source {
        RecoverySource::Ota => (
            WriteKind::RestoreStock,
            format!(
                "{offer} Программа скачает штатную прошивку Capsula-mini-6 {REQUIRED_VERSION} с vcfw.vkcdn.ru, \
             восстановит разметку и оба слота A/B, создаст чистый data и вернёт штатную загрузку U-Boot. \
             Текущая система и все пользовательские данные будут удалены. Локальные бэкапы сохранятся."
            ),
        ),
        RecoverySource::Backup { entry, version } => (
            WriteKind::RecoverBackup,
            format!(
                "{offer} Бэкап колонки {} от {}. Версия прошивки на момент захвата — {version}. \
                 Программа восстановит штатную разметку, оба слота и загрузку U-Boot. \
                 Текущая система и данные будут заменены содержимым бэкапа. Изменения после его создания будут потеряны.",
                entry.manifest.serial, entry.manifest.created_utc
            ),
        ),
    };
    confirm(&WritePlan {
        kind,
        partition: "boot_a, boot_b, system_a, system_b, data",
        size: offer.size,
        fresh: matches!(source, RecoverySource::Ota),
        no_backup: matches!(source, RecoverySource::Ota),
        update: None,
        mode,
    })?;
    platform.write_recovery(source, progress)?;
    platform.finish(progress)?;
    match source {
        RecoverySource::Ota => {
            log::info!("штатная прошивка {REQUIRED_VERSION} восстановлена в обоих слотах")
        }
        RecoverySource::Backup { .. } => {
            log::info!("разметка, оба слота и данные восстановлены из бэкапа")
        }
    }
    Ok(())
}

/// The backup-only flow: ensure the backup (capture, never writes to
/// the column) and report. `--no-backup` is rejected by the CLI for
/// this subcommand, so `no_backup` is always false here.
pub fn backup(platform: &mut dyn Platform, progress: ProgressFn) -> Result<Prepared> {
    let prepared = platform.ensure_backup(false, progress)?;
    platform.report_backup(&prepared);
    Ok(prepared)
}
