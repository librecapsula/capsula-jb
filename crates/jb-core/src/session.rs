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
use crate::backup_catalog::{self, BackupEntry, BackupManifest};
use crate::firmware::{self, FirmwareError, FirmwareInfo};
use crate::model::Model;
use crate::progress::Progress;
use crate::scenario::{self, BackupState, Params, Prepared, WritePlan};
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
    /// The backup key: the loader serial (rockchip) or the deviceid
    /// from the u-boot environment (amlogic).
    pub key: String,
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
    /// Validate the connected speaker's existing backup on disk only.
    InspectBackup,
    Restore,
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

/// One verified capture per session. A replaced manifest invalidates the
/// result, even if the device key and backup directory stayed the same.
#[derive(Clone, Default)]
struct FirmwareCache(Arc<Mutex<Option<InspectedBackup>>>);

struct InspectedBackup {
    manifest: BackupManifest,
    // None here means a complete backup with an unrecognised devinfo.
    info: Option<FirmwareInfo>,
}

impl FirmwareCache {
    fn info(&self) -> Option<FirmwareInfo> {
        self.0
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|cached| cached.info.clone())
    }

    fn check(&self) -> Result<(), FirmwareError> {
        let cached = self.0.lock().unwrap();
        let Some(backup) = cached.as_ref() else {
            // No full capture, e.g. a first-generation speaker.
            return Ok(());
        };
        backup
            .info
            .as_ref()
            .ok_or(FirmwareError::Unknown)?
            .check_version()
    }

    fn clear(&self) {
        *self.0.lock().unwrap() = None;
    }

    fn inspect_existing(&self, backend: &dyn Backend, identity: &Identity) -> Result<()> {
        self.clear();
        if let BackupState::Complete { dir } = backend.backup_state() {
            let entry = backup_catalog::read_for(&dir, identity.model, &identity.key)?;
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
            // --no-backup skips disk I/O, but a known mismatch still applies.
            return Ok(());
        };
        if !prepared.complete {
            self.clear();
            return Ok(());
        }
        let entry = backup_catalog::read_for(dir, identity.model, &identity.key)
            .inspect_err(|_| self.clear())?;
        self.inspect(entry, reader);
        Ok(())
    }

    fn inspect(&self, entry: BackupEntry, reader: firmware::Reader) {
        {
            let mut cached = self.0.lock().unwrap();
            if let Some(backup) = cached.as_ref()
                && backup.manifest == entry.manifest
            {
                return;
            }
            *cached = None;
        }
        // UBIFS replay can take a while. Never hold the UI lock during I/O.
        let info = firmware::inspect(&entry, reader);
        if let Some(info) = &info {
            log::info!("прошивка из бэкапа: {info}");
        }
        *self.0.lock().unwrap() = Some(InspectedBackup {
            manifest: entry.manifest,
            info,
        });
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

    /// Firmware recorded in the verified backup, not a live USB query.
    pub fn firmware(&self) -> Option<FirmwareInfo> {
        self.firmware.info()
    }

    pub fn check_firmware(&self) -> Result<(), FirmwareError> {
        self.firmware.check()
    }

    pub fn forget_firmware(&self) {
        self.firmware.clear();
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
        let _ = events.send(Event::Progress(ev));
    };
    let confirm = |plan: &WritePlan| -> Result<()> {
        ask_user(&events, |reply| Event::ConfirmRequested {
            plan: plan.clone(),
            reply,
        })
    };

    let reader = backend.firmware_reader();
    let check_firmware = |prepared: &Prepared| -> Result<()> {
        firmware.inspect_prepared(prepared, &identity, reader)?;
        Ok(firmware.check()?)
    };
    for cmd in commands {
        let result = match cmd {
            Command::Jailbreak(params) => scenario::jailbreak(
                backend.as_mut(),
                &params,
                &check_firmware,
                &confirm,
                &progress,
            ),
            Command::Backup => scenario::backup(backend.as_mut(), &progress).map(|prepared| {
                if let Err(e) = firmware.inspect_prepared(&prepared, &identity, reader) {
                    log::warn!("прошивка не определена: {e:#}");
                }
            }),
            Command::InspectBackup => firmware.inspect_existing(backend.as_ref(), &identity),
            Command::Restore => scenario::restore(backend.as_mut(), &confirm, &progress),
        };
        let _ = events.send(Event::Finished(result));
        let _ = events.send(Event::BackupState(backend.backup_state()));
    }
}

/// One blocking user round trip: emit the event carrying a fresh reply
/// channel and wait for the decision. Ok = Proceed; an abort (or the
/// UI dropping its end) is Err("прервано пользователем").
fn ask_user(
    events: &Sender<Event>,
    mk_event: impl FnOnce(Sender<Decision>) -> Event,
) -> Result<()> {
    let (reply, answer) = channel::<Decision>();
    if events.send(mk_event(reply)).is_ok() && answer.recv() == Ok(Decision::Proceed) {
        Ok(())
    } else {
        bail!("прервано пользователем")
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
            bail!("прервано пользователем");
        }
        if backend.present()? {
            // Cancellation may have won while present() was enumerating USB.
            if !waiting.swap(false, Ordering::SeqCst) {
                bail!("прервано пользователем");
            }
            log::info!("платформа: {}", backend.name());
            let progress = |ev: Progress| {
                let _ = events.send(Event::Progress(ev));
            };
            let _ = events.send(Event::Connecting);
            let error = match backend.connect(wait, &progress) {
                Ok(identity) => {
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
