//! The event-driven session: a worker thread that owns the chosen backend
//! and drives the blocking scenario, plus the command/event channels
//! every UI (the CLI loop, the GUI) talks over. Logs keep flowing
//! through the `log` facade — each UI installs its own sink.
//!
//! The worker waits for the selected model, connects it
//! (identity event), reports the local backup state and then serves
//! [`Command`]s one at a time. A confirmation requested mid-operation
//! blocks the worker until the UI answers (or its end of the channel
//! closes — that aborts).

use crate::backend::{Backend, ConnectError, LoaderInfo};
use crate::backup::InvalidBackup;
use crate::backup_catalog::{self, BackupEntry};
use crate::firmware::{self, BackupFirmware, FirmwareInfo, RecoveryAvailable};
use crate::model::Model;
use crate::ota::Update;
use crate::overlay::JailbreakStatus;
use crate::progress::{AdbStatus, Progress, ProgressFn, UserCancelled, WaitTimeout};
use crate::scenario::{
    self, BackupState, Confirm, Params, Platform, RecoverySource, WriteOutcome, WritePlan,
};
use anyhow::{Context, Result, bail};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The bus poll cadence while waiting for a device (the amlogic
/// download window is ~450 ms; the rockchip monitor polls at 50 ms).
const POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone)]
pub struct Identity {
    pub model: Model,
    /// Speaker serial number from the Rockchip loader or Amlogic U-Boot.
    pub serial: String,
    /// First-generation mode, including batch 0100 after UsbPlug rejection.
    pub firstgen: bool,
    /// The loader cannot read user data, including some later batches.
    pub restricted_loader: bool,
}

impl Identity {
    /// Other boards can have the same read limit without qualifying for this OTA.
    pub fn restricted_firstgen(&self) -> bool {
        self.model == Model::Capsula && self.firstgen && self.restricted_loader
    }
}

/// What the UI asks the session to run. Served one at a time; the
/// result arrives as [`Event::Finished`].
#[derive(Debug, Clone)]
pub enum Command {
    Jailbreak(Params),
    /// Repeat only the post-reboot check of this session's last installation.
    CheckAdb,
    Backup,
    /// Read the active firmware and jailbreak before showing the flash plan, even when
    /// the speaker does not have a local backup yet.
    InspectDevice,
    /// Validate the connected speaker's existing backup on disk only.
    InspectBackup,
    Restore,
    RestoreStock,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Proceed,
    Abort,
}

/// Everything a UI needs to render the run.
#[derive(Debug)]
pub enum Event {
    /// The worker is waiting for a device; `hints` are the
    /// platform-specific "how to enter the download mode" texts.
    WaitingForDevice {
        hints: Vec<String>,
    },
    /// A device showed up on the bus and the bring-up started (it may
    /// load a loader into RAM, install drivers — potentially tens of
    /// seconds). Ends with [`Event::DeviceConnected`], an attention or
    /// [`Event::Finished`].
    Connecting,
    /// A device connected and identified.
    DeviceConnected {
        identity: Identity,
    },
    /// The connected column's backup situation. A standalone ADB check
    /// never reads the catalog and emits no backup state.
    BackupState(BackupState),
    /// Only after validating a complete local capture against this recovery target.
    RecoveryBackupReady {
        version: String,
    },
    Progress(Progress),
    /// The scenario is about to write and needs a decision. The worker
    /// is BLOCKED until `reply` answers; dropping the sender aborts.
    ConfirmRequested {
        plan: WritePlan,
        reply: Sender<Decision>,
    },
    /// The connect hit a degraded flow the user must accept (rockchip:
    /// the full backup is impossible). The worker is BLOCKED until
    /// `reply` answers; on `Proceed` it waits for the device again (the
    /// backend narrows what it accepts) and re-connects. Dropping the
    /// sender aborts.
    AttentionRequested {
        notice: Vec<String>,
        reply: Sender<Decision>,
    },
    /// The connect failed outright (a Fatal from the platform: a wedged
    /// loader persona, a refused reset — usually fixed by re-entering
    /// the download mode). The worker is BLOCKED until `reply` answers;
    /// on `Proceed` it waits for the device again and retries connect.
    /// Dropping the sender aborts the run with the error reported.
    ConnectFailed {
        why: String,
        reply: Sender<Decision>,
    },
    /// The operation ended (Ok = the scenario completed). The worker
    /// stays alive for the next command.
    Finished(Result<Option<WriteOutcome>>),
}

/// The UI-side handle: send commands, receive events. Dropping it ends
/// the worker.
pub struct Session {
    cmd: Sender<Command>,
    events: Receiver<Event>,
    // Either the UI cancels or the worker starts connecting, never both.
    waiting: Arc<AtomicBool>,
    firmware: FirmwareCache,
}

/// The device and its rollback point have independent lifetimes. Neither
/// USB reads nor filesystem decoding may hold a lock used by the UI.
#[derive(Clone, Default)]
struct FirmwareCache {
    device: Arc<Mutex<DeviceInfo>>,
    backup: Arc<Mutex<Option<InspectedBackup>>>,
}

#[derive(Clone, Default)]
struct DeviceInfo {
    firmware: Option<FirmwareInfo>,
    jailbreak: Option<JailbreakStatus>,
    loader: Option<LoaderInfo>,
}

struct InspectedBackup {
    entry: BackupEntry,
    info: BackupFirmware,
}

impl FirmwareCache {
    fn clear_device(&self) {
        *self.device.lock().unwrap() = DeviceInfo::default();
    }

    fn read_device(
        &self,
        platform: &mut dyn Platform,
        progress: ProgressFn,
    ) -> Result<Option<FirmwareInfo>> {
        self.clear_device();
        let info = platform
            .read_firmware(progress)
            .context("чтение прошивки колонки")?;
        if let Some(info) = &info {
            log::info!("прошивка на колонке: {info}");
        }
        self.device.lock().unwrap().firmware = info.clone();
        Ok(info)
    }

    fn current(
        &self,
        platform: &mut dyn Platform,
        progress: ProgressFn,
    ) -> Result<Option<FirmwareInfo>> {
        let cached = self.device.lock().unwrap().firmware.clone();
        match cached {
            Some(info) => Ok(Some(info)),
            None => self.read_device(platform, progress),
        }
    }

    /// Reading the marker can mean transferring the whole data partition.
    /// Only the initial dashboard needs this preview.
    fn inspect_device(&self, platform: &mut dyn Platform, progress: ProgressFn) -> Result<()> {
        let firmware = if platform.restricted_loader() {
            None
        } else {
            self.read_device(platform, progress)?
        };
        let status = if firmware.is_some() {
            platform.read_jailbreak(progress)?
        } else {
            JailbreakStatus::Unknown // restricted stock loader
        };
        log::info!("{status}");
        // A verified reconnect during the transfer clears the old cache.
        *self.device.lock().unwrap() = DeviceInfo {
            firmware,
            jailbreak: Some(status),
            loader: None,
        };
        Ok(())
    }

    fn clear_backup(&self) {
        *self.backup.lock().unwrap() = None;
    }

    /// A valid replacement in the same folder must not inherit the previous
    /// version label. Never read a file while holding a lock used by the UI.
    fn discard_stale_preview(&self, dir: &std::path::Path, identity: &Identity) {
        if self.backup.lock().unwrap().is_none() {
            return;
        }
        let current = backup_catalog::read_for(dir, identity.model, &identity.serial).ok();
        let mut cached = self.backup.lock().unwrap();
        if cached
            .as_ref()
            .is_some_and(|old| current.is_none_or(|entry| entry.manifest != old.entry.manifest))
        {
            *cached = None;
        }
    }

    fn inspect_existing(
        &self,
        backend: &dyn Backend,
        identity: &Identity,
    ) -> Result<Option<InspectedBackup>> {
        let state = backend.backup_state();
        if let BackupState::Invalid { reason, .. } = &state {
            return Err(anyhow::anyhow!("{reason}").context(InvalidBackup));
        }
        let Some(dir) = state.dir() else {
            self.clear_backup();
            return Ok(None);
        };
        let entry = backup_catalog::read_for(dir, identity.model, &identity.serial)
            .context(InvalidBackup)?;
        backend.verify_backup(&entry).context(InvalidBackup)?;
        let info = self.inspect_verified(&entry, identity, backend.firmware_reader())?;
        Ok(Some(InspectedBackup { entry, info }))
    }

    fn inspect_verified(
        &self,
        entry: &BackupEntry,
        identity: &Identity,
        reader: firmware::Reader,
    ) -> Result<BackupFirmware> {
        entry.ensure_identity(identity.model, &identity.serial)?;
        Ok(self.inspect(entry.clone(), reader))
    }

    /// Reuse only the saved active slot's version. The incoming manifest,
    /// checksums and layout are verified again before confirmation.
    fn recovery_entry(
        &self,
        backend: &dyn Backend,
        identity: &Identity,
    ) -> Result<Option<(BackupEntry, FirmwareInfo)>> {
        let Some(InspectedBackup { entry, info }) = self.inspect_existing(backend, identity)?
        else {
            return Ok(None);
        };
        let info = info
            .active()
            .context("не удалось определить версию прошивки из бэкапа")?;
        backend
            .verify_recovery_backup(&entry, &info)
            .context("бэкап не подходит для восстановления разметки")?;
        Ok(Some((entry, info)))
    }

    fn inspect(&self, entry: BackupEntry, reader: firmware::Reader) -> BackupFirmware {
        {
            let mut cached = self.backup.lock().unwrap();
            if let Some(backup) = cached.as_ref()
                && backup.entry.manifest == entry.manifest
            {
                return backup.info.clone();
            }
            *cached = None;
        }
        // UBIFS replay can take a while. Never hold the UI lock during I/O.
        let info = reader.inspect_slots(&entry);
        if let Some(info) = info.active() {
            log::info!("прошивка из бэкапа: {info}");
        }
        *self.backup.lock().unwrap() = Some(InspectedBackup {
            entry,
            info: info.clone(),
        });
        info
    }
}

impl Session {
    /// Start the worker for the chosen model. Commands may be sent
    /// immediately — they queue until a device connects.
    pub fn spawn(backend: Box<dyn Backend>, wait: Option<Duration>) -> Self {
        let (ev_tx, ev_rx) = channel::<Event>();
        let (cmd_tx, cmd_rx) = channel::<Command>();
        let waiting = Arc::new(AtomicBool::new(true));
        let worker_waiting = Arc::clone(&waiting);
        let firmware = FirmwareCache::default();
        let worker_firmware = firmware.clone();
        std::thread::Builder::new()
            .name("jb-session".into())
            .spawn(move || {
                worker(
                    backend,
                    wait,
                    cmd_rx,
                    ev_tx,
                    &worker_waiting,
                    worker_firmware,
                )
            })
            .expect("не удалось запустить поток сессии");
        Session {
            cmd: cmd_tx,
            events: ev_rx,
            waiting,
            firmware,
        }
    }

    pub fn device_firmware(&self) -> Option<FirmwareInfo> {
        let info = self.firmware.device.lock().unwrap();
        info.firmware
            .clone()
            .or_else(|| info.loader.as_ref()?.firmware.clone())
    }

    pub fn loader_info(&self) -> Option<LoaderInfo> {
        self.firmware.device.lock().unwrap().loader.clone()
    }

    pub fn device_jailbreak(&self) -> Option<JailbreakStatus> {
        self.firmware.device.lock().unwrap().jailbreak.clone()
    }

    /// Only the inventory verified by the worker can supply the rollback date.
    /// A valid backup need not contain a recognisable firmware version.
    pub fn verified_backup(&self) -> Option<(String, u64)> {
        let cached = self.firmware.backup.lock().unwrap();
        let entry = &cached.as_ref()?.entry;
        Some((entry.manifest.created_utc.clone(), entry.total_bytes()))
    }

    pub fn backup_firmware(&self) -> Option<FirmwareInfo> {
        self.firmware.backup.lock().unwrap().as_ref()?.info.active()
    }

    pub fn backup_slots(&self) -> Option<BackupFirmware> {
        self.firmware
            .backup
            .lock()
            .unwrap()
            .as_ref()
            .map(|cached| cached.info.clone())
    }

    pub fn forget_backup(&self) {
        self.firmware.clear_backup();
    }

    /// Stop polling before the backend starts connecting. A stale UI action
    /// must not abandon a device that is already being prepared.
    pub fn cancel_wait(&self) -> bool {
        self.waiting.swap(false, Ordering::SeqCst)
    }

    /// Queue a command; ignored if the worker is gone.
    pub fn command(&self, cmd: Command) {
        let _ = self.cmd.send(cmd);
    }

    /// The event stream. `recv() == Err` means the worker died
    /// unexpectedly (a panic).
    pub fn events(&self) -> &Receiver<Event> {
        &self.events
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.cancel_wait();
    }
}

/// Ordinary OTA requires this operation's verified capture.
fn planned_update(
    model: Model,
    backup: Option<&BackupEntry>,
    current: FirmwareInfo,
) -> Result<Option<Update>> {
    let Err(mismatch) = current.check_version(model) else {
        return Ok(None);
    };
    let Some(backup) = backup else {
        return Err(mismatch.into());
    };
    let update = Update::new(model, current)?;
    for partition in update.partitions() {
        backup
            .require_rollback_image(partition)
            .context("проверка бэкапа перед обновлением")?;
    }
    Ok(Some(update))
}

/// Preserve the original cause, but never offer an automatic recovery action
/// in response to an error after the first destructive command.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct WriteInterrupted(String);

/// Track only actual device changes. Consent, transfer bars and USB discovery
/// can all precede the first write. None of those imply a partial update.
#[derive(Default)]
struct WriteProgress {
    current: Option<String>,
    position: Option<(u64, u64)>,
    last_verified: Option<String>,
    unverified: Vec<String>,
}

impl WriteProgress {
    fn observe(&mut self, event: &Progress) {
        match event {
            Progress::WriteStarted { name } => {
                self.current = Some(format!("запись {name}"));
                self.position = None;
            }
            Progress::VerifyStarted { name } => {
                self.current = Some(format!("проверка {name}"));
                self.position = None;
            }
            Progress::TransferProgress { done, total, .. } if self.current.is_some() => {
                self.position = Some((*done, *total));
            }
            Progress::Verified { name } => {
                self.current = Some(format!("после проверки {name}"));
                self.last_verified = Some(name.clone());
                self.position = None;
            }
            Progress::Unverified { name } => {
                self.current = Some(format!("после записи {name}"));
                self.unverified.push(name.clone());
                self.position = None;
            }
            _ => {}
        }
    }

    fn complete(&self, result: &mut WriteOutcome) {
        if !self.unverified.is_empty() {
            result.message.push_str(&format!(
                " Проверка чтением недоступна для {}.",
                self.unverified.join(", ")
            ));
            log::warn!("{}", result.summary());
        } else {
            if self.last_verified.is_some() {
                if result.kind == scenario::WriteKind::Jailbreak {
                    result.message = "Прошивка записана и проверена.".into();
                } else {
                    result.message.push_str(" Данные проверены чтением.");
                }
            }
            log::info!("{}", result.summary());
        }
    }

    fn failure(&self, err: anyhow::Error) -> anyhow::Error {
        let Some(stage) = &self.current else {
            return if err.is::<UserCancelled>() || err.is::<RecoveryAvailable>() {
                err
            } else {
                err.context("Запись не началась. Данные колонки не изменены")
            };
        };
        let mut reason = format!("Возможна частичная запись. Этап — {stage}");
        if let Some((done, total)) = self.position {
            reason.push_str(&format!(" ({done} из {total} байт)"));
        }
        if let Some(last) = &self.last_verified {
            reason.push_str(&format!(". Последний проверенный раздел — {last}"));
        }
        err.context(WriteInterrupted(reason))
    }
}

fn run_flash(
    backend: &mut dyn Backend,
    identity: &Identity,
    firmware: &FirmwareCache,
    params: &Params,
    confirm: Confirm,
    progress: ProgressFn,
) -> Result<(WriteOutcome, Option<scenario::AdbCheck>)> {
    let reader = backend.firmware_reader();
    // A preview is optional. Verify the current system before taking
    // a new automatic snapshot, then re-read it after a reconnect.
    if !identity.restricted_loader
        && let Some(info) = firmware.current(backend, progress)?
    {
        // Even a matching version number cannot identify the board.
        info.package(identity.model)?;
    }
    let check = |platform: &mut dyn Platform, backup: Option<&BackupEntry>| {
        if let Some(entry) = backup {
            firmware.inspect_verified(entry, identity, reader)?;
        }
        if identity.restricted_firstgen() {
            return Update::firstgen(platform.firstgen_boot(progress)?).map(Some);
        }
        match firmware.current(platform, progress)? {
            Some(info) => planned_update(identity.model, backup, info),
            None => Ok(None), // restricted stock loader
        }
    };
    let (update, outcome, adb) = scenario::flash(backend, params, &check, confirm, progress)?;
    if let Some(update) = update {
        firmware.device.lock().unwrap().firmware = update.installed();
    }
    Ok((outcome, adb))
}

/// A pre-write failure or cancellation keeps the backup preview available,
/// but the next restore must identify the live target again.
enum Recovery {
    Inactive,
    Offered(RecoveryAvailable),
    PreviewOnly,
}

fn run_restore(
    backend: &mut dyn Backend,
    identity: &Identity,
    firmware: &FirmwareCache,
    recovery: &mut Recovery,
    ota: bool,
    confirm: Confirm,
    progress: ProgressFn,
) -> Result<WriteOutcome> {
    // A damaged active system must not block an ordinary Rockchip restore.
    let available = if backend.supports_layout_recovery() {
        match recovery {
            Recovery::Offered(offer) => Some(offer.clone()),
            Recovery::Inactive | Recovery::PreviewOnly => match firmware.current(backend, progress)
            {
                Err(err) => Some(err.downcast::<RecoveryAvailable>()?),
                Ok(_) => None,
            },
        }
    } else {
        None
    };
    let Some(available) = available else {
        *recovery = Recovery::Inactive;
        anyhow::ensure!(
            !ota,
            "восстановление из OTA доступно только при неопознанной прошивке Мини"
        );
        return scenario::restore(backend, confirm, progress);
    };
    *recovery = Recovery::PreviewOnly;
    // Reopen the current manifest before confirmation. Never switch sources on a failure.
    let (entry, info);
    let source = if ota {
        RecoverySource::Ota
    } else {
        (entry, info) = firmware
            .recovery_entry(backend, identity)?
            .context("для восстановления разметки нужен полный бэкап этой колонки")?;
        RecoverySource::Backup {
            entry: &entry,
            version: &info.fw_version,
        }
    };
    scenario::recover_layout(backend, &available, source, confirm, progress)
}

fn worker(
    mut backend: Box<dyn Backend>,
    wait: Option<Duration>,
    commands: Receiver<Command>,
    events: Sender<Event>,
    waiting: &AtomicBool,
    firmware: FirmwareCache,
) {
    log::info!(
        "Capsula JB {} · {}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS
    );
    let identity = match wait_for_backend(backend.as_mut(), wait, &events, waiting) {
        Ok(identity) => identity,
        Err(e) => {
            let _ = events.send(Event::Finished(Err(e)));
            return;
        }
    };
    let confirm = |plan: &WritePlan| -> Result<()> {
        ask_user(&events, |reply| Event::ConfirmRequested {
            plan: plan.clone(),
            reply,
        })?;
        log::info!("Подтверждено · {} · {}", plan.partition, plan.summary());
        Ok(())
    };
    let data_partition = backend.data_partition();
    let mut recovery = Recovery::Inactive;
    let mut invalid_backup = None;
    let mut adb_check = None;
    for cmd in commands {
        let flash = matches!(cmd, Command::Jailbreak(_));
        let diagnostics_only = matches!(cmd, Command::CheckAdb);
        let writes_device = flash || matches!(cmd, Command::Restore | Command::RestoreStock);
        if writes_device {
            adb_check = None;
        }
        let write = RefCell::new(WriteProgress::default());
        let progress = |ev: Progress| {
            let mut status = write.borrow_mut();
            if let Progress::WaitingForDevice { wait: gate, .. } = &ev {
                if status.current.is_none() {
                    gate.limit(wait);
                }
                firmware.clear_device();
            }
            if let Progress::WriteStarted { name } = &ev
                && status.current.is_none()
            {
                if flash && name == data_partition {
                    firmware.device.lock().unwrap().jailbreak = None;
                } else {
                    firmware.clear_device();
                }
            }
            if matches!(
                ev,
                Progress::AdbChecked(AdbStatus::Connected(_) | AdbStatus::NoIp { .. })
            ) {
                firmware.device.lock().unwrap().jailbreak = Some(JailbreakStatus::Current);
            }
            status.observe(&ev);
            let _ = events.send(Event::Progress(ev));
        };
        if !matches!(
            cmd,
            Command::RestoreStock | Command::Restore | Command::InspectBackup | Command::CheckAdb
        ) {
            recovery = Recovery::Inactive;
        }
        let checks_backup = matches!(
            cmd,
            Command::InspectBackup
                | Command::Backup
                | Command::Restore
                | Command::Jailbreak(Params {
                    no_backup: false,
                    ..
                })
        );
        let result = (|| -> Result<Option<WriteOutcome>> {
            if identity.model.diagnostics_only() {
                anyhow::ensure!(
                    matches!(cmd, Command::InspectDevice),
                    "Для {} доступна только диагностика.",
                    identity.model.label()
                );
                firmware.clear_device();
                let info = backend.inspect_loader(&progress)?;
                log::info!(
                    "GPT · разделов {} · активный слот {} · userdata {}",
                    info.partitions,
                    info.active_slot,
                    crate::format::humansize(info.data_bytes)
                );
                if let Some(installed) = &info.firmware {
                    log::info!("прошивка на колонке: {installed}");
                } else {
                    log::warn!(
                        "Штатный Loader не даёт прочитать систему. Платформа и версия на колонке не подтверждены."
                    );
                }
                firmware.device.lock().unwrap().loader = Some(info);
                return Ok(None);
            }
            match cmd {
                Command::Jailbreak(params) => {
                    let (outcome, check) = run_flash(
                        backend.as_mut(),
                        &identity,
                        &firmware,
                        &params,
                        &confirm,
                        &progress,
                    )?;
                    adb_check = check;
                    return Ok(Some(outcome));
                }
                Command::CheckAdb => {
                    let check = adb_check
                        .as_ref()
                        .context("В этом сеансе нет завершённой прошивки с ADB.")?;
                    check.run(backend.as_ref(), &progress);
                }
                Command::InspectDevice => firmware.inspect_device(backend.as_mut(), &progress)?,
                Command::Restore | Command::RestoreStock => {
                    return run_restore(
                        backend.as_mut(),
                        &identity,
                        &firmware,
                        &mut recovery,
                        matches!(cmd, Command::RestoreStock),
                        &confirm,
                        &progress,
                    )
                    .map(Some);
                }
                Command::Backup => {
                    let entry = scenario::backup(backend.as_mut(), &progress)?;
                    firmware.inspect_verified(&entry, &identity, backend.firmware_reader())?;
                }
                Command::InspectBackup if !matches!(recovery, Recovery::Inactive) => {
                    if let Some((_, info)) = firmware.recovery_entry(backend.as_ref(), &identity)? {
                        let _ = events.send(Event::RecoveryBackupReady {
                            version: info.fw_version,
                        });
                    }
                }
                Command::InspectBackup => {
                    firmware.inspect_existing(backend.as_ref(), &identity)?;
                }
            }
            Ok(None)
        })();
        if diagnostics_only {
            let _ = events.send(Event::Finished(result));
            continue;
        }
        let write = write.into_inner();
        let mut result = if writes_device {
            result.map_err(|err| write.failure(err))
        } else {
            result
        };
        if let Ok(Some(outcome)) = &mut result {
            write.complete(outcome);
        }
        if write.current.is_some() || matches!(result, Ok(Some(_))) {
            recovery = Recovery::Inactive;
        } else if let Err(e) = &result
            && let Some(available) = e.downcast_ref::<RecoveryAvailable>()
        {
            recovery = Recovery::Offered(available.clone());
        }
        // A metadata-only lookup must never undo a failed integrity check.
        let mut state = backend.backup_state();
        if state.dir().is_none() {
            firmware.clear_backup();
            invalid_backup = None;
        } else if let Err(error) = &result
            && error.is::<InvalidBackup>()
        {
            firmware.clear_backup();
            invalid_backup = Some(format!("{error:#}"));
        } else if let Some(dir) = state.dir() {
            firmware.discard_stale_preview(dir, &identity);
            if checks_backup && result.is_ok() {
                invalid_backup = None;
            }
        }
        if let (Some(reason), Some(dir)) = (&invalid_backup, state.dir()) {
            state = BackupState::Invalid {
                dir: dir.to_owned(),
                reason: reason.clone(),
            };
        }
        let _ = events.send(Event::BackupState(state));
        let _ = events.send(Event::Finished(result));
    }
}

/// One blocking user round trip: emit the event carrying a fresh reply
/// channel and wait for the decision. An abort or a dropped reply
/// channel returns [`UserCancelled`].
fn ask_user(
    events: &Sender<Event>,
    mk_event: impl FnOnce(Sender<Decision>) -> Event,
) -> Result<()> {
    let (reply, answer) = channel::<Decision>();
    if events.send(mk_event(reply)).is_ok() && answer.recv() == Ok(Decision::Proceed) {
        Ok(())
    } else {
        bail!(UserCancelled)
    }
}

/// Wait for the chosen backend. Keep the same instance across retries.
/// Emits [`Event::WaitingForDevice`] once while the bus is empty. Two
/// connect outcomes are user round trips: [`ConnectError::Attention`] (a
/// degraded flow the user must consent to) and
/// [`ConnectError::Fatal`] (a device-state problem — nothing was
/// touched, the connect is identity-only, so a retry is always safe).
/// On `Proceed` the backend returns to the wait (itself narrowing what
/// it accepts where applicable), the hints re-announce and the `--wait`
/// deadline renews (the time the user spent on the modal must not eat
/// it); an abort ends the run.
fn wait_for_backend(
    backend: &mut dyn Backend,
    wait: Option<Duration>,
    events: &Sender<Event>,
    waiting: &AtomicBool,
) -> Result<Identity> {
    if !waiting.load(Ordering::SeqCst) {
        bail!(UserCancelled);
    }
    // Let the platform stage drivers before asking for a connection.
    // Setup time does not consume the user's --wait budget.
    backend.prepare_connection()?;
    let mut start = Instant::now();
    let mut hint_shown = false;
    loop {
        if !waiting.load(Ordering::SeqCst) {
            bail!(UserCancelled);
        }
        if backend.present()? {
            // Cancellation may have won while present() was enumerating USB.
            if !waiting.swap(false, Ordering::SeqCst) {
                bail!(UserCancelled);
            }
            log::info!("платформа: {}", backend.name());
            let progress = |ev: Progress| {
                if let Progress::WaitingForDevice { wait: gate, .. } = &ev {
                    gate.limit(wait);
                }
                let _ = events.send(Event::Progress(ev));
            };
            let _ = events.send(Event::Connecting);
            let error = match backend.connect(wait, &progress) {
                Ok(identity) => {
                    log::info!(
                        "{}, серийный номер колонки {}",
                        identity.model.label(),
                        identity.serial
                    );
                    let _ = events.send(Event::DeviceConnected {
                        identity: identity.clone(),
                    });
                    let _ = events.send(Event::BackupState(backend.backup_state()));
                    return Ok(identity);
                }
                Err(error) => error,
            };
            // The UI can return to waiting as soon as it answers the prompt.
            waiting.store(true, Ordering::SeqCst);
            match error {
                ConnectError::WaitEnded(e) => return Err(e),
                ConnectError::Attention { notice } => {
                    ask_user(events, |reply| Event::AttentionRequested { notice, reply })
                }
                ConnectError::Fatal(e) => {
                    let why = format!("{e:#}");
                    log::error!("подключение не удалось: {why}");
                    ask_user(events, |reply| Event::ConnectFailed { why, reply })
                }
            }?;
            hint_shown = false;
            start = Instant::now();
        } else if !hint_shown {
            let hints = backend.wait_hint().map(str::to_owned).into_iter().collect();
            let _ = events.send(Event::WaitingForDevice { hints });
            hint_shown = true;
        }
        if let Some(t) = wait
            && start.elapsed() >= t
        {
            bail!(WaitTimeout);
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}
