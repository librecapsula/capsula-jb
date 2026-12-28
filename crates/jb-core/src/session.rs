//! The event-driven session: a worker thread that owns the backends
//! and drives the blocking scenario, plus the command/event channels
//! every UI (the CLI loop, the GUI) talks over. Logs keep flowing
//! through the `log` facade — each UI installs its own sink.
//!
//! The worker waits for a device of any known platform, connects it
//! (identity event), reports the local backup state and then serves
//! [`Command`]s one at a time. A confirmation requested mid-operation
//! blocks the worker until the UI answers (or its end of the channel
//! closes — that aborts).

use crate::backend::{Backend, ConnectError};
use crate::backup_catalog::{self, BackupEntry, BackupManifest};
use crate::backup_store::BackupStore;
use crate::firmware::{self, FirmwareError, FirmwareInfo};
use crate::model::Model;
use crate::progress::Progress;
use crate::scenario::{self, BackupState, Params, Prepared, WritePlan};
use anyhow::{Context, Result, bail, ensure};
use std::path::Path;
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

fn matching_backup(dir: &Path, identity: &Identity) -> Result<BackupEntry> {
    let entry = backup_catalog::read(dir).context("не удалось открыть backup.json")?;
    ensure!(
        entry.manifest.model == identity.model
            && entry.manifest.key == BackupStore::dir_name(&identity.key),
        "бэкап принадлежит другой колонке"
    );
    Ok(entry)
}

impl Session {
    /// Start the worker over the given backends. Commands may be sent
    /// immediately — they queue until a device connects.
    pub fn spawn(backends: Vec<Box<dyn Backend>>, wait: Option<Duration>) -> Self {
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
                    backends,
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
    backends: Vec<Box<dyn Backend>>,
    wait: Option<Duration>,
    commands: Receiver<Command>,
    events: Sender<Event>,
    waiting: &AtomicBool,
    firmware: FirmwareCache,
) {
    let (mut backend, identity) = match wait_for_backend(backends, wait, &events, waiting) {
        Ok(b) => b,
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
    let inspect_prepared = |prepared: &Prepared| -> Result<()> {
        let (Some(dir), Some(reader)) = (prepared.dir.as_deref(), reader) else {
            // --no-backup skips disk I/O, but a known mismatch still applies.
            return Ok(());
        };
        if !prepared.complete {
            firmware.clear();
            return Ok(());
        }
        let entry = matching_backup(dir, &identity).inspect_err(|_| firmware.clear())?;
        firmware.inspect(entry, reader);
        Ok(())
    };
    let check_firmware = |prepared: &Prepared| -> Result<()> {
        inspect_prepared(prepared)?;
        Ok(firmware.check()?)
    };
    for cmd in commands {
        let result = match cmd {
            Command::Jailbreak(params) => scenario::jailbreak(
                backend.platform(),
                &params,
                &check_firmware,
                &confirm,
                &progress,
            ),
            Command::Backup => scenario::backup(backend.platform(), &progress).map(|prepared| {
                if let Err(e) = inspect_prepared(&prepared) {
                    log::warn!("прошивка не определена: {e:#}");
                }
            }),
            Command::InspectBackup => (|| {
                firmware.clear();
                if let Some(reader) = reader
                    && let BackupState::Verified { dir } = backend.platform().backup_state()
                {
                    let entry = matching_backup(&dir, &identity)?;
                    backend.verify_backup(&entry).context("проверка бэкапа")?;
                    firmware.inspect(entry, reader);
                }
                Ok(())
            })(),
            Command::Restore => scenario::restore(backend.platform(), &confirm, &progress),
        };
        let _ = events.send(Event::Finished(result));
        let _ = events.send(Event::BackupState(backend.platform().backup_state()));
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
    if events.send(mk_event(reply)).is_err() {
        bail!("прервано пользователем");
    }
    match answer.recv() {
        Ok(Decision::Proceed) => Ok(()),
        Ok(Decision::Abort) | Err(_) => bail!("прервано пользователем"),
    }
}

/// Poll every backend's presence, connect the first one that shows up.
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
    mut backends: Vec<Box<dyn Backend>>,
    wait: Option<Duration>,
    events: &Sender<Event>,
    waiting: &AtomicBool,
) -> Result<(Box<dyn Backend>, Identity)> {
    let mut start = Instant::now();
    let mut hint_shown = false;
    loop {
        if !waiting.load(Ordering::SeqCst) {
            bail!("прервано пользователем");
        }
        let mut chosen: Option<usize> = None;
        for (i, b) in backends.iter().enumerate() {
            if b.present()? {
                chosen = Some(i);
                break;
            }
        }
        if let Some(i) = chosen {
            // Cancellation may have won while present() was enumerating USB.
            if !waiting.swap(false, Ordering::SeqCst) {
                bail!("прервано пользователем");
            }
            let mut b = backends.swap_remove(i);
            log::info!("платформа: {}", b.name());
            let progress = |ev: Progress| {
                let _ = events.send(Event::Progress(ev));
            };
            let _ = events.send(Event::Connecting);
            let error = match b.connect(wait, &progress) {
                Ok(identity) => {
                    let _ = events.send(Event::DeviceConnected {
                        identity: identity.clone(),
                    });
                    let _ = events.send(Event::BackupState(b.platform().backup_state()));
                    return Ok((b, identity));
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
            backends.push(b);
            hint_shown = false;
            start = Instant::now();
        } else if !hint_shown {
            let hints = backends
                .iter()
                .filter_map(|b| b.wait_hint().map(str::to_owned))
                .collect::<Vec<_>>();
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scenario::Prepared;
    use std::cell::{Cell, RefCell};
    use std::path::{Path, PathBuf};

    /// A scriptable backend: presence is a counter (0 = absent), the
    /// platform records hook calls and echoes a canned identity. The
    /// first `fatals` connects fail with a Fatal (a device-state
    /// problem), then the first `attentions` connects return an
    /// Attention (a degraded-flow consent) before the identity
    /// succeeds.
    struct FakeBackend {
        present_after: u32,
        polls: RefCell<u32>,
        calls: RefCell<Vec<&'static str>>,
        fatals: u32,
        attentions: u32,
        connect_attempts: Cell<u32>,
        identity: Identity,
        base: Option<PathBuf>,
    }

    impl FakeBackend {
        fn online() -> Self {
            FakeBackend {
                present_after: 1,
                polls: RefCell::new(0),
                calls: RefCell::new(vec![]),
                fatals: 0,
                attentions: 0,
                connect_attempts: Cell::new(0),
                identity: Identity {
                    model: Model::Capsula,
                    key: "TESTSERIAL".into(),
                    firstgen: false,
                    caveats: vec![],
                },
                base: None,
            }
        }

        fn with_attentions(attentions: u32) -> Self {
            let mut b = Self::online();
            b.attentions = attentions;
            b
        }

        fn with_fatal_connects(fatals: u32) -> Self {
            let mut b = Self::online();
            b.fatals = fatals;
            b
        }
    }

    impl crate::scenario::Platform for FakeBackend {
        fn ensure_backup(
            &mut self,
            no_backup: bool,
            _progress: crate::progress::ProgressFn,
        ) -> Result<Prepared> {
            self.calls.borrow_mut().push("ensure_backup");
            let base = if no_backup { None } else { self.base.clone() };
            Ok(Prepared {
                base,
                dumped: false,
                dir: None,
                complete: true,
            })
        }

        fn backup_state(&self) -> BackupState {
            BackupState::None
        }

        fn data_size(&mut self, _progress: crate::progress::ProgressFn) -> Result<u64> {
            self.calls.borrow_mut().push("data_size");
            Ok(4096)
        }

        fn data_partition(&self) -> &'static str {
            "testpart"
        }

        fn describe_write(&self, _fresh: bool, _no_backup: bool) -> String {
            "test write".into()
        }

        fn describe_restore(&self) -> String {
            "test restore".into()
        }

        fn build_data_image(
            &self,
            _base: Option<&Path>,
            _out: &Path,
            _size: u64,
            _files: &[crate::overlay::OverlayFile],
            _progress: crate::progress::ProgressFn,
        ) -> Result<()> {
            self.calls.borrow_mut().push("build");
            Ok(())
        }

        fn write_data_image(
            &mut self,
            _image: &Path,
            _progress: crate::progress::ProgressFn,
        ) -> Result<()> {
            self.calls.borrow_mut().push("write");
            Ok(())
        }

        fn restore_set(&mut self) -> Result<(Vec<crate::scenario::RestoreItem>, Vec<String>)> {
            Ok((vec![], vec![]))
        }

        fn write_restore(
            &mut self,
            _items: &[crate::scenario::RestoreItem],
            _progress: crate::progress::ProgressFn,
        ) -> Result<()> {
            Ok(())
        }

        fn finish(&mut self, _progress: crate::progress::ProgressFn) -> Result<()> {
            self.calls.borrow_mut().push("finish");
            Ok(())
        }

        fn wait_for_adb(&self, _: Duration) -> Result<()> {
            self.calls.borrow_mut().push("adb");
            Ok(())
        }

        fn report_backup(&self, _prepared: &Prepared) {}
    }

    impl Backend for FakeBackend {
        fn name(&self) -> &'static str {
            "fake"
        }

        fn present(&self) -> Result<bool> {
            *self.polls.borrow_mut() += 1;
            Ok(*self.polls.borrow() >= self.present_after)
        }

        fn connect(
            &mut self,
            _wait: Option<Duration>,
            _progress: crate::progress::ProgressFn,
        ) -> Result<Identity, ConnectError> {
            self.calls.borrow_mut().push("connect");
            let attempt = self.connect_attempts.get();
            self.connect_attempts.set(attempt + 1);
            if attempt < self.fatals {
                return Err(ConnectError::Fatal(anyhow::anyhow!(
                    "wrong device mode: лоадер (330d) не отвечает"
                )));
            }
            if attempt < self.fatals + self.attentions {
                return Err(ConnectError::Attention {
                    notice: vec!["degraded".into()],
                });
            }
            Ok(self.identity.clone())
        }

        fn platform(&mut self) -> &mut dyn crate::scenario::Platform {
            self
        }
    }

    #[test]
    fn cancelling_an_indefinite_wait_stops_the_worker() {
        let mut backend = FakeBackend::online();
        backend.present_after = u32::MAX;
        let session = Session::spawn(vec![Box::new(backend)], None);
        let next = || session.events().recv_timeout(Duration::from_secs(2));
        assert!(matches!(next(), Ok(Event::WaitingForDevice { .. })));
        assert!(session.cancel_wait());
        assert!(matches!(next(), Ok(Event::Finished(Err(_)))));
        assert!(matches!(
            next(),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        ));
    }

    #[test]
    fn cancellation_cannot_abandon_a_connecting_device() {
        let session = Session::spawn(vec![Box::new(FakeBackend::online())], None);
        assert!(matches!(session.events().recv(), Ok(Event::Connecting)));
        assert!(!session.cancel_wait());
        assert!(matches!(
            session.events().recv(),
            Ok(Event::DeviceConnected { .. })
        ));
    }

    #[test]
    fn connect_then_jailbreak_event_sequence() {
        let session = Session::spawn(vec![Box::new(FakeBackend::online())], None);
        session.command(Command::Jailbreak(Params::default()));

        let mut saw_identity = false;
        let mut saw_backup_state = false;
        let mut saw_connecting = false;
        loop {
            match session.events().recv().unwrap() {
                Event::WaitingForDevice { .. } => {}
                Event::Connecting => saw_connecting = true,
                Event::DeviceConnected { identity } => {
                    assert_eq!(identity.key, "TESTSERIAL");
                    saw_identity = true;
                }
                Event::BackupState(_) => saw_backup_state = true,
                Event::ConfirmRequested { plan, reply } => {
                    assert_eq!(plan.mode, "test write");
                    let _ = reply.send(Decision::Proceed);
                }
                Event::Finished(r) => {
                    r.unwrap();
                    break;
                }
                Event::Progress(_) => {}
                Event::AttentionRequested { .. } => unreachable!("без attention"),
                Event::ConnectFailed { .. } => unreachable!("без ошибки connect"),
            }
        }
        assert!(saw_identity && saw_backup_state && saw_connecting);
    }

    #[test]
    fn attention_round_trip_reconnects() {
        // First connect asks for a degraded-flow consent; after Proceed
        // the worker waits for the device again and connects.
        let session = Session::spawn(vec![Box::new(FakeBackend::with_attentions(1))], None);
        let mut identity = false;
        loop {
            match session.events().recv().unwrap() {
                Event::AttentionRequested { notice, reply } => {
                    assert_eq!(notice, vec!["degraded".to_string()]);
                    reply.send(Decision::Proceed).unwrap();
                }
                Event::DeviceConnected { identity: id } => {
                    assert_eq!(id.key, "TESTSERIAL");
                    identity = true;
                    // finish the run: without a command the worker just
                    // serves events forever
                    session.command(Command::Backup);
                }
                Event::Finished(r) => {
                    r.unwrap();
                    break;
                }
                _ => {}
            }
        }
        assert!(identity, "после Proceed колонка должна подключиться");
    }

    #[test]
    fn attention_abort_ends_the_worker() {
        let session = Session::spawn(vec![Box::new(FakeBackend::with_attentions(u32::MAX))], None);
        loop {
            match session.events().recv().unwrap() {
                Event::AttentionRequested { reply, .. } => {
                    let _ = reply.send(Decision::Abort);
                }
                Event::Finished(r) => {
                    assert_eq!(r.unwrap_err().to_string(), "прервано пользователем");
                    break;
                }
                _ => {}
            }
        }
        // the worker is gone: the channel closes
        assert!(session.events().recv().is_err());
    }

    #[test]
    fn connect_fatal_round_trip_retries_connect() {
        // The first connect fails with a Fatal (a wedged persona); after
        // Proceed the worker waits for the device again and connects.
        let session = Session::spawn(vec![Box::new(FakeBackend::with_fatal_connects(1))], None);
        session.command(Command::Backup);
        let mut identity = false;
        loop {
            match session.events().recv().unwrap() {
                Event::ConnectFailed { why, reply } => {
                    assert!(why.contains("wrong device mode"), "текст ошибки: {why}");
                    reply.send(Decision::Proceed).unwrap();
                }
                Event::DeviceConnected { identity: id } => {
                    assert_eq!(id.key, "TESTSERIAL");
                    identity = true;
                }
                Event::Finished(r) => {
                    r.unwrap();
                    break;
                }
                _ => {}
            }
        }
        assert!(identity, "после Proceed колонка должна подключиться");
    }

    #[test]
    fn repeated_connect_fatals_keep_offering_the_retry() {
        // Two Fatals in a row: each one is its own blocking round trip
        // — answer every modal with Proceed; the worker survives the
        // failed retries and finally connects (any platform's connect
        // goes through this same generic worker path).
        let session = Session::spawn(vec![Box::new(FakeBackend::with_fatal_connects(2))], None);
        session.command(Command::Backup);
        let mut refusals = 0;
        let mut identity = false;
        loop {
            match session.events().recv().unwrap() {
                Event::ConnectFailed { reply, .. } => {
                    refusals += 1;
                    reply.send(Decision::Proceed).unwrap();
                }
                Event::DeviceConnected { .. } => identity = true,
                Event::Finished(r) => {
                    r.unwrap();
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(refusals, 2, "каждая ошибка — свой раунд-трип");
        assert!(identity, "после двух Proceed колонка должна подключиться");
    }

    #[test]
    fn connect_fatal_abort_ends_the_worker() {
        let session = Session::spawn(
            vec![Box::new(FakeBackend::with_fatal_connects(u32::MAX))],
            None,
        );
        loop {
            match session.events().recv().unwrap() {
                Event::ConnectFailed { reply, .. } => {
                    let _ = reply.send(Decision::Abort);
                }
                Event::Finished(r) => {
                    assert_eq!(r.unwrap_err().to_string(), "прервано пользователем");
                    break;
                }
                _ => {}
            }
        }
        // the worker is gone: the channel closes
        assert!(session.events().recv().is_err());
    }

    #[test]
    fn confirm_abort_stops_before_any_write() {
        let session = Session::spawn(vec![Box::new(FakeBackend::online())], None);
        session.command(Command::Jailbreak(Params::default()));

        loop {
            match session.events().recv().unwrap() {
                Event::ConfirmRequested { reply, .. } => {
                    let _ = reply.send(Decision::Abort);
                }
                Event::Finished(r) => {
                    let err = r.unwrap_err();
                    assert_eq!(err.to_string(), "прервано пользователем");
                    break;
                }
                _ => {}
            }
        }
    }

    #[test]
    fn worker_error_surfaces_as_finished() {
        // present() fails immediately -> wait_for_backend bails ->
        // Finished(Err) and the worker ends.
        struct Broken;
        impl Backend for Broken {
            fn name(&self) -> &'static str {
                "broken"
            }
            fn present(&self) -> Result<bool> {
                bail!("usb сломан")
            }
            fn connect(
                &mut self,
                _wait: Option<Duration>,
                _progress: crate::progress::ProgressFn,
            ) -> Result<Identity, ConnectError> {
                unreachable!()
            }
            fn platform(&mut self) -> &mut dyn crate::scenario::Platform {
                unreachable!()
            }
        }
        impl crate::scenario::Platform for Broken {
            fn ensure_backup(
                &mut self,
                _no_backup: bool,
                _progress: crate::progress::ProgressFn,
            ) -> Result<Prepared> {
                unreachable!()
            }
            fn backup_state(&self) -> BackupState {
                BackupState::None
            }
            fn data_size(&mut self, _p: crate::progress::ProgressFn) -> Result<u64> {
                unreachable!()
            }
            fn data_partition(&self) -> &'static str {
                ""
            }
            fn describe_write(&self, _f: bool, _n: bool) -> String {
                String::new()
            }
            fn describe_restore(&self) -> String {
                String::new()
            }
            fn build_data_image(
                &self,
                _b: Option<&Path>,
                _o: &Path,
                _s: u64,
                _f: &[crate::overlay::OverlayFile],
                _p: crate::progress::ProgressFn,
            ) -> Result<()> {
                unreachable!()
            }
            fn write_data_image(
                &mut self,
                _i: &Path,
                _p: crate::progress::ProgressFn,
            ) -> Result<()> {
                unreachable!()
            }
            fn restore_set(&mut self) -> Result<(Vec<crate::scenario::RestoreItem>, Vec<String>)> {
                unreachable!()
            }
            fn write_restore(
                &mut self,
                _items: &[crate::scenario::RestoreItem],
                _p: crate::progress::ProgressFn,
            ) -> Result<()> {
                unreachable!()
            }
            fn finish(&mut self, _p: crate::progress::ProgressFn) -> Result<()> {
                unreachable!()
            }
            fn wait_for_adb(&self, _: Duration) -> Result<()> {
                unreachable!()
            }
            fn report_backup(&self, _p: &Prepared) {}
        }

        let session = Session::spawn(vec![Box::new(Broken)], None);
        match session.events().recv().unwrap() {
            Event::Finished(r) => assert!(r.is_err()),
            other => panic!("неожиданное событие: {other:?}"),
        }
    }
}
