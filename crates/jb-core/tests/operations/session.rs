use super::{Call, Device, SERIAL, catalog};
use anyhow::{Result, anyhow};
use jb_core::backend::ConnectError;
use jb_core::firmware::{FirmwareError, REQUIRED_VERSION};
use jb_core::progress::{DeviceWait, Progress};
use jb_core::scenario::{BackupState, Params};
use jb_core::session::{Command, Decision, Event, Session};
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;
use tempfile::tempdir;

// Bound every wait. An unexpected prompt should fail the test, not hang CI.
const TIMEOUT: Duration = Duration::from_secs(3);

fn next(session: &Session) -> Event {
    session
        .events()
        .recv_timeout(TIMEOUT)
        .expect("missing session event")
}

fn connected(session: &Session) -> BackupState {
    assert!(matches!(next(session), Event::Connecting));
    assert!(!session.cancel_wait());
    let Event::DeviceConnected { identity } = next(session) else {
        panic!("no identity")
    };
    assert_eq!(identity.key, SERIAL);
    let Event::BackupState(state) = next(session) else {
        panic!("no backup state")
    };
    state
}

fn finished(session: &Session) -> Result<()> {
    let result = match next(session) {
        Event::Finished(result) => result,
        event => panic!("expected completion, got {event:?}"),
    };
    assert!(matches!(next(session), Event::BackupState(_)));
    result
}

fn stopped(session: &Session) {
    assert!(matches!(next(session), Event::Finished(Err(_))));
    assert!(matches!(
        session.events().recv_timeout(TIMEOUT),
        Err(RecvTimeoutError::Disconnected)
    ));
}

#[test]
fn cancel_stops_an_indefinite_wait() {
    let device = Device {
        absent: true,
        ..Device::default()
    };
    let session = Session::spawn(Box::new(device), None);
    assert!(matches!(next(&session), Event::WaitingForDevice { .. }));
    assert!(session.cancel_wait());
    stopped(&session);
}

#[test]
fn each_retry_needs_consent_and_the_queued_command_runs_once() {
    let fatal = || ConnectError::Fatal(anyhow!("wrong mode"));
    let device = Device {
        connection_errors: [
            fatal(),
            fatal(),
            ConnectError::Attention {
                notice: vec!["partial".into()],
            },
        ]
        .into(),
        ..Device::default()
    };
    let trace = device.trace.clone();
    let session = Session::spawn(Box::new(device), None);
    session.command(Command::Backup);
    for _ in 0..2 {
        assert!(matches!(next(&session), Event::Connecting));
        let Event::ConnectFailed { why, reply } = next(&session) else {
            panic!("no retry")
        };
        assert_eq!(why, "wrong mode");
        reply.send(Decision::Proceed).unwrap();
    }
    assert!(matches!(next(&session), Event::Connecting));
    let Event::AttentionRequested { notice, reply } = next(&session) else {
        panic!("no consent")
    };
    assert_eq!(notice, ["partial"]);
    reply.send(Decision::Proceed).unwrap();
    connected(&session);
    finished(&session).unwrap();
    assert_eq!(trace.take(), [Call::Backup, Call::Report]);
}

#[test]
fn declined_or_expired_connection_does_not_run_queued_commands() {
    for error in [
        ConnectError::Fatal(anyhow!("wrong mode")),
        ConnectError::Attention { notice: vec![] },
        ConnectError::WaitEnded(anyhow!("cancelled")),
    ] {
        let expired = matches!(error, ConnectError::WaitEnded(_));
        let device = Device {
            connection_errors: [error].into(),
            ..Device::default()
        };
        let trace = device.trace.clone();
        let session = Session::spawn(Box::new(device), None);
        session.command(Command::Backup);
        assert!(matches!(next(&session), Event::Connecting));
        if !expired {
            match next(&session) {
                Event::ConnectFailed { reply, .. } | Event::AttentionRequested { reply, .. } => {
                    reply.send(Decision::Abort).unwrap()
                }
                event => panic!("expected prompt, got {event:?}"),
            }
        }
        stopped(&session);
        assert!(trace.take().is_empty());
    }
}

#[test]
fn manual_backup_allows_flash_but_replacing_the_manifest_invalidates_the_version() {
    let dir = tempdir().unwrap();
    let device = Device {
        capture: Some((dir.path().to_owned(), REQUIRED_VERSION)),
        ..Device::default()
    };
    let session = Session::spawn(Box::new(device), None);
    assert!(matches!(connected(&session), BackupState::None));
    session.command(Command::Backup);
    finished(&session).unwrap();
    assert_eq!(session.firmware().unwrap().fw_version, REQUIRED_VERSION);

    session.command(Command::Jailbreak(Params::default()));
    let Event::ConfirmRequested { reply, .. } = next(&session) else {
        panic!("no write prompt")
    };
    drop(reply); // Losing the UI must never imply consent.
    finished(&session).unwrap_err();

    // Same directory, timestamp and file length, different image digest.
    catalog::publish_system(dir.path(), "45.00");
    session.command(Command::Jailbreak(Params::default()));
    let error = finished(&session).unwrap_err();
    assert_eq!(
        error.downcast::<FirmwareError>().unwrap(),
        FirmwareError::Incompatible("45.00".into())
    );
}

#[test]
fn incompatible_or_unknown_firmware_stops_automatic_flash_before_confirmation() {
    for (version, reason) in [
        ("32.7-prod", FirmwareError::Incompatible("32.7-prod".into())),
        ("invalid", FirmwareError::Unknown),
    ] {
        let dir = tempdir().unwrap();
        let device = Device {
            capture: Some((dir.path().to_owned(), version)),
            ..Device::default()
        };
        let trace = device.trace.clone();
        let session = Session::spawn(Box::new(device), None);
        connected(&session);
        session.command(Command::Jailbreak(Params::default()));
        let error = finished(&session).unwrap_err();
        assert_eq!(error.downcast_ref::<FirmwareError>(), Some(&reason));
        assert_eq!(trace.take(), [Call::Backup]);
        jb_core::backup_catalog::read(dir.path())
            .unwrap()
            .verify()
            .unwrap();

        // Skipping a new dump does not erase a known incompatibility.
        session.command(Command::Jailbreak(Params {
            no_backup: true,
            ..Params::default()
        }));
        let error = finished(&session).unwrap_err();
        assert_eq!(error.downcast_ref::<FirmwareError>(), Some(&reason));
        assert_eq!(trace.take(), [Call::SkipBackup]);
        session.forget_firmware();
        assert!(session.firmware().is_none());
        session.check_firmware().unwrap();
    }
}

#[test]
fn inspecting_an_existing_backup_verifies_the_whole_capture_before_caching() {
    let dir = tempdir().unwrap();
    catalog::publish_system(dir.path(), REQUIRED_VERSION);
    let device = Device {
        capture: Some((dir.path().to_owned(), REQUIRED_VERSION)),
        ..Device::default()
    };
    let session = Session::spawn(Box::new(device), None);
    assert!(matches!(connected(&session), BackupState::Complete { .. }));
    session.command(Command::InspectBackup);
    finished(&session).unwrap();
    assert!(session.firmware().is_some());

    // The active system image is still readable. Corrupt only the other slot.
    let path = dir.path().join("system_b.img");
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[0] ^= 1;
    std::fs::write(path, bytes).unwrap();
    session.command(Command::InspectBackup);
    finished(&session).unwrap_err();
    assert!(session.firmware().is_none());
}

#[test]
fn a_flash_waits_for_explicit_consent_then_reports_the_passive_adb_check() {
    let device = Device::default();
    let trace = device.trace.clone();
    let session = Session::spawn(Box::new(device), None);
    session.command(Command::Jailbreak(Params::default()));
    connected(&session);
    let Event::ConfirmRequested { reply, .. } = next(&session) else {
        panic!("no write prompt")
    };
    assert_eq!(trace.take(), [Call::Backup, Call::Measure]);
    reply.send(Decision::Proceed).unwrap();
    assert!(matches!(
        next(&session),
        Event::Progress(Progress::WaitingForAdb)
    ));
    finished(&session).unwrap();
}

#[test]
fn only_the_current_reconnect_can_be_cancelled() {
    let (tx, rx) = std::sync::mpsc::channel();
    let report = |event| tx.send(event).unwrap();
    let begin = || {
        let device = DeviceWait::begin("reconnect", &report);
        let Progress::WaitingForDevice { wait, .. } = rx.try_recv().unwrap() else {
            panic!("no wait")
        };
        (device, wait)
    };
    let (device, stale) = begin();
    device.finish(&report).unwrap();
    assert!(matches!(rx.try_recv(), Ok(Progress::DeviceFound)));

    let (device, current) = begin();
    assert!(!stale.cancel());
    device.check().unwrap();
    assert!(current.cancel());
    assert!(device.finish(&report).is_err());
    assert!(rx.try_recv().is_err());
}
