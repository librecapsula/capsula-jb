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

use crate::backend::{Backend, ConnectError};
use crate::backup_catalog::{self, BackupEntry};
use crate::firmware::{self, FirmwareInfo, RecoveryAvailable};
use crate::model::Model;
use crate::ota::Update;
use crate::overlay::JailbreakStatus;
use crate::progress::{Progress, ProgressFn, UserCancelled};
use crate::scenario::{
    self, BackupState, Params, Platform, Prepared, RecoverySource, WriteKind, WritePlan,
};
use anyhow::{Context, Result, bail};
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
    /// First generation (rockchip only): the full backup is impossible
    /// (0xCC above the 32 MiB read mask), userdata is always built
    /// from scratch.
    pub firstgen: bool,
    /// Platform caveats to show next to the identity.
    pub caveats: Vec<String>,
}

/// What the UI asks the session to run. Served one at a time; the
/// result arrives as [`Event::Finished`].
#[derive(Debug, Clone)]
pub enum Command {
    Jailbreak(Params),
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
    /// The connected column's backup situation (also re-emitted after
    /// every finished operation — a backup may have appeared).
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
    Finished(Result<()>),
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
}

struct InspectedBackup {
    entry: BackupEntry,
    // None here means a complete backup with an unrecognised devinfo.
    info: Option<FirmwareInfo>,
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

    /// The GUI preloads both values. Mini preflight in the CLI may already
    /// have read just the system. Restore never needs to inspect data.
    fn inspect_device(
        &self,
        platform: &mut dyn Platform,
        progress: ProgressFn,
    ) -> Result<Option<FirmwareInfo>> {
        let cached = self.device.lock().unwrap().clone();
        if cached.jailbreak.is_some() && cached.firmware.is_some() {
            return Ok(cached.firmware);
        }
        let firmware = match cached.firmware {
            Some(info) => Some(info),
            None => self.read_device(platform, progress)?,
        };
        let status = if firmware.is_some() {
            platform.read_jailbreak(progress)?
        } else {
            JailbreakStatus::Unknown // restricted stock loader
        };
        log::info!("{status}");
        // A verified reconnect during the transfer clears the old cache.
        *self.device.lock().unwrap() = DeviceInfo {
            firmware: firmware.clone(),
            jailbreak: Some(status),
        };
        Ok(firmware)
    }

    fn planned_update(
        &self,
        prepared: &Prepared,
        current: &FirmwareInfo,
    ) -> Result<Option<Update>> {
        let Err(mismatch) = current.check_version() else {
            return Ok(None);
        };
        if prepared.dir.is_none() || !prepared.complete {
            // A previous inspection never authorizes OTA with --no-backup.
            return Err(mismatch.into());
        }
        let cached = self.backup.lock().unwrap();
        let backup = cached
            .as_ref()
            .context("для обновления нужен проверенный бэкап")?;
        let update = Update::new(backup.entry.manifest.model, current.clone())?;
        // A manifest marked complete must actually contain rollback images
        // for every firmware partition about to be overwritten.
        for partition in update.partitions() {
            backup
                .entry
                .patch_base(partition)
                .context("проверка бэкапа перед обновлением")?;
        }
        Ok(Some(update))
    }

    fn clear_backup(&self) {
        *self.backup.lock().unwrap() = None;
    }

    fn inspect_existing(&self, backend: &dyn Backend, identity: &Identity) -> Result<()> {
        self.clear_backup();
        if let BackupState::Complete { dir } = backend.backup_state() {
            let entry = backup_catalog::read_for(&dir, identity.model, &identity.serial)?;
            backend.verify_backup(&entry).context("проверка бэкапа")?;
            self.inspect(entry, backend.firmware_reader());
        }
        Ok(())
    }

    fn inspect_prepared(
        &self,
        prepared: &Prepared,
        identity: &Identity,
        reader: firmware::Reader,
    ) -> Result<()> {
        let Some(dir) = prepared.dir.as_deref() else {
            // --no-backup leaves the displayed rollback point alone.
            return Ok(());
        };
        if !prepared.complete {
            self.clear_backup();
            return Ok(());
        }
        let entry = backup_catalog::read_for(dir, identity.model, &identity.serial)
            .inspect_err(|_| self.clear_backup())?;
        self.inspect(entry, reader);
        Ok(())
    }

    /// Reuse only the saved active slot's version. The incoming manifest,
    /// checksums and layout are verified again before confirmation.
    fn recovery_entry(
        &self,
        backend: &dyn Backend,
        identity: &Identity,
    ) -> Result<Option<(BackupEntry, FirmwareInfo)>> {
        let BackupState::Complete { dir } = backend.backup_state() else {
            return Ok(None);
        };
        let entry = backup_catalog::read_for(&dir, identity.model, &identity.serial)?;
        anyhow::ensure!(
            entry.manifest.status == backup_catalog::Status::Complete,
            "бэкап неполный"
        );
        let info = self
            .inspect(entry.clone(), backend.firmware_reader())
            .context("не удалось определить версию прошивки из бэкапа")?;
        backend
            .verify_recovery_backup(&entry, &info)
            .context("бэкап не подходит для восстановления разметки")
            .inspect_err(|_| self.clear_backup())?;
        Ok(Some((entry, info)))
    }

    fn inspect(&self, entry: BackupEntry, reader: firmware::Reader) -> Option<FirmwareInfo> {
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
        let info = firmware::inspect(&entry, reader);
        if let Some(info) = &info {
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
        self.firmware.device.lock().unwrap().firmware.clone()
    }

    pub fn device_jailbreak(&self) -> Option<JailbreakStatus> {
        self.firmware.device.lock().unwrap().jailbreak.clone()
    }

    pub fn backup_firmware(&self) -> Option<FirmwareInfo> {
        self.firmware
            .backup
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|cached| cached.info.clone())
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

fn worker(
    mut backend: Box<dyn Backend>,
    wait: Option<Duration>,
    commands: Receiver<Command>,
    events: Sender<Event>,
    waiting: &AtomicBool,
    firmware: FirmwareCache,
) {
    let identity = match wait_for_backend(backend.as_mut(), wait, &events, waiting) {
        Ok(identity) => identity,
        Err(e) => {
            let _ = events.send(Event::Finished(Err(e)));
            return;
        }
    };
    let progress = |ev: Progress| {
        if matches!(ev, Progress::WaitingForDevice { .. }) {
            firmware.clear_device();
        }
        let _ = events.send(Event::Progress(ev));
    };
    let confirm = |plan: &WritePlan| -> Result<()> {
        ask_user(&events, |reply| Event::ConfirmRequested {
            plan: plan.clone(),
            reply,
        })?;
        // Even a failed write may have replaced data or the active system.
        let mut device = firmware.device.lock().unwrap();
        device.jailbreak = None;
        if plan.kind != WriteKind::Jailbreak || plan.update.is_some() {
            device.firmware = None;
        }
        Ok(())
    };

    let reader = backend.firmware_reader();
    let check_firmware =
        |platform: &mut dyn Platform, prepared: &Prepared| -> Result<Option<Update>> {
            firmware.inspect_prepared(prepared, &identity, reader)?;
            match firmware.inspect_device(platform, &progress)? {
                Some(info) => firmware.planned_update(prepared, &info),
                None => Ok(None), // restricted stock loader
            }
        };
    // Only the inspection of this connected speaker may supply the offer.
    // Verifying an unrelated disk backup cannot invalidate or grant it.
    let mut offer = None;
    for cmd in commands {
        if !matches!(
            cmd,
            Command::RestoreStock | Command::Restore | Command::InspectBackup
        ) {
            offer = None;
        }
        let result = match cmd {
            Command::Jailbreak(params) => (|| {
                // In the CLI there is no initial InspectDevice. Avoid taking
                // a rollback snapshot of an unknown Mini installation.
                if identity.model == Model::CapsulaMiniAmlogic
                    && firmware.device.lock().unwrap().firmware.is_none()
                {
                    firmware.read_device(backend.as_mut(), &progress)?;
                }
                let update = scenario::jailbreak(
                    backend.as_mut(),
                    &params,
                    &check_firmware,
                    &confirm,
                    &progress,
                )?;
                let mut device = firmware.device.lock().unwrap();
                if let Some(update) = update {
                    device.firmware = Some(update.installed());
                }
                device.jailbreak = Some(JailbreakStatus::Current);
                Ok(())
            })(),
            Command::InspectDevice => {
                firmware.clear_device();
                firmware
                    .inspect_device(backend.as_mut(), &progress)
                    .map(|_| ())
            }
            Command::Restore | Command::RestoreStock => (|| {
                let ota = matches!(cmd, Command::RestoreStock);
                if identity.model != Model::CapsulaMiniAmlogic {
                    anyhow::ensure!(!ota, "нужна Капсула Мини на Amlogic");
                    return scenario::restore(backend.as_mut(), &confirm, &progress);
                }
                // CLI has no initial InspectDevice. Only a verified target
                // permits layout recovery. Never convert an I/O error into one.
                let available = match offer.take() {
                    Some(offer) => Some(offer),
                    None if firmware.device.lock().unwrap().firmware.is_some() => None,
                    None => match firmware.read_device(backend.as_mut(), &progress) {
                        Err(err) => Some(err.downcast::<RecoveryAvailable>()?),
                        Ok(_) => None,
                    },
                };
                let Some(available) = available else {
                    anyhow::ensure!(
                        !ota,
                        "восстановление из OTA доступно только при неопознанной прошивке"
                    );
                    return scenario::restore(backend.as_mut(), &confirm, &progress);
                };
                // Reopen the current manifest before confirmation. A preview is
                // never authority to write or to switch sources on a failure.
                let (entry, info);
                let source = if ota {
                    RecoverySource::Ota
                } else {
                    (entry, info) = firmware
                        .recovery_entry(backend.as_ref(), &identity)?
                        .context("для восстановления разметки нужен полный бэкап этой колонки")?;
                    RecoverySource::Backup {
                        entry: &entry,
                        version: &info.fw_version,
                    }
                };
                scenario::recover_layout(backend.as_mut(), &available, source, &confirm, &progress)
            })(),
            Command::Backup => scenario::backup(backend.as_mut(), &progress).map(|prepared| {
                if let Err(e) = firmware.inspect_prepared(&prepared, &identity, reader) {
                    log::warn!("прошивка не определена: {e:#}");
                }
            }),
            Command::InspectBackup if offer.is_some() => (|| {
                firmware.clear_backup();
                if let Some((_, info)) = firmware.recovery_entry(backend.as_ref(), &identity)? {
                    let _ = events.send(Event::RecoveryBackupReady {
                        version: info.fw_version,
                    });
                }
                Ok(())
            })(),
            Command::InspectBackup => firmware.inspect_existing(backend.as_ref(), &identity),
        };
        if let Err(e) = &result
            && let Some(available) = e.downcast_ref::<RecoveryAvailable>()
        {
            offer = Some(available.clone());
        }
        let _ = events.send(Event::Finished(result));
        let _ = events.send(Event::BackupState(backend.backup_state()));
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
            bail!("ни одна поддерживаемая платформа не появилась на шине (--wait)");
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}
