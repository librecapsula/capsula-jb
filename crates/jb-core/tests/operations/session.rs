use super::{Call, Device, SERIAL, catalog};
use anyhow::{Result, anyhow};
use jb_core::backend::ConnectError;
use jb_core::firmware::{BootSlot, FirmwareError, REQUIRED_VERSION};
use jb_core::overlay::JailbreakStatus;
use jb_core::progress::{DeviceWait, Progress, UserCancelled};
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
    assert_eq!(identity.serial, SERIAL);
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
fn settings_read_the_device_without_a_backup_and_keep_it_when_the_manifest_changes() {
    let dir = tempdir().unwrap();
    let installed = JailbreakStatus::Different("0.0.1".into());
    let device = Device {
        live: Some((BootSlot::B, REQUIRED_VERSION)),
        jailbreak: Some(installed.clone()),
        capture: Some((dir.path().to_owned(), "32.70")),
        ..Device::default()
    };
    let trace = device.trace.clone();
    let session = Session::spawn(Box::new(device), None);
    session.command(Command::InspectDevice);
    assert!(matches!(connected(&session), BackupState::None));
    finished(&session).unwrap();
    assert_eq!(trace.take(), [Call::ReadFirmware, Call::ReadJailbreak]);
    assert_eq!(session.device_jailbreak(), Some(installed.clone()));
    assert!(session.backup_firmware().is_none());
    let live = session.device_firmware().unwrap();
    assert_eq!(live.active_slot, BootSlot::B);
    assert_eq!(live.fw_version, REQUIRED_VERSION);

    session.command(Command::Backup);
    finished(&session).unwrap();
    assert_eq!(trace.take(), [Call::Backup, Call::Report]);
    // Same directory, timestamp and file length, different image digest.
    for version in ["32.70", "45.00"] {
        if version == "45.00" {
            catalog::publish_system(dir.path(), version);
        }
        session.command(Command::Jailbreak(Params::default()));
        let Event::ConfirmRequested { plan, reply } = next(&session) else {
            panic!("no write prompt")
        };
        assert!(plan.update.is_none());
        assert_eq!(trace.take(), [Call::Backup, Call::Measure]);
        let saved = session.backup_firmware().unwrap();
        assert_eq!(saved.active_slot, BootSlot::A);
        assert_eq!(saved.fw_version, version);
        drop(reply); // Losing the UI must never imply consent.
        finished(&session).unwrap_err();
    }
    session.forget_backup();
    assert!(session.backup_firmware().is_none());
    assert_eq!(session.device_firmware(), Some(live));
    assert_eq!(session.device_jailbreak(), Some(installed));
}

#[test]
fn existing_old_or_unrecognised_backup_does_not_trigger_an_update_on_44_90() {
    for (saved, no_backup, status) in [
        ("32.7-prod", false, JailbreakStatus::Current),
        (
            "invalid",
            false,
            JailbreakStatus::Different("99.0.0".into()),
        ),
        ("32.7-prod", true, JailbreakStatus::Unknown),
        ("32.7-prod", false, JailbreakStatus::Legacy),
    ] {
        let dir = tempdir().unwrap();
        let entry = catalog::publish_system(dir.path(), saved);
        let device = Device {
            live: Some((BootSlot::A, REQUIRED_VERSION)),
            jailbreak: Some(status.clone()),
            capture: Some((dir.path().to_owned(), saved)),
            ..Device::default()
        };
        let trace = device.trace.clone();
        let session = Session::spawn(Box::new(device), None);
        connected(&session);
        session.command(Command::InspectDevice);
        finished(&session).unwrap();
        session.command(Command::InspectBackup);
        finished(&session).unwrap();
        assert_eq!(trace.take(), [Call::ReadFirmware, Call::ReadJailbreak]);
        assert_eq!(session.device_jailbreak(), Some(status));
        session.command(Command::Jailbreak(Params {
            no_backup,
            adbd: false,
            ..Params::default()
        }));
        let Event::ConfirmRequested { plan, reply } = next(&session) else {
            panic!("no write prompt")
        };
        assert!(plan.update.is_none());
        reply.send(Decision::Proceed).unwrap();
        finished(&session).unwrap();
        assert_eq!(session.device_jailbreak(), Some(JailbreakStatus::Current));
        assert_eq!(
            trace.take(),
            [
                if no_backup {
                    Call::SkipBackup
                } else {
                    Call::Backup
                },
                Call::Measure,
                Call::Build {
                    base: None,
                    adbd: false
                },
                Call::Write,
                Call::Reboot
            ]
        );
        assert_eq!(
            jb_core::backup_catalog::read(dir.path()).unwrap().manifest,
            entry.manifest
        );
    }
}

#[test]
fn missing_rollback_image_stops_before_offering_an_update() {
    let dir = tempdir().unwrap();
    let mut entry = catalog::publish_system(dir.path(), REQUIRED_VERSION);
    entry.manifest.images.retain(|i| i.partition != "vbmeta_b");
    jb_core::backup_catalog::publish(dir.path(), entry.manifest).unwrap();
    let device = Device {
        live: Some((BootSlot::B, "41.4")),
        capture: Some((dir.path().to_owned(), REQUIRED_VERSION)),
        ..Device::default()
    };
    let trace = device.trace.clone();
    let session = Session::spawn(Box::new(device), None);
    connected(&session);
    session.command(Command::Jailbreak(Params::default()));
    let error = finished(&session).unwrap_err();
    assert!(format!("{error:#}").contains("vbmeta_b"));
    assert_eq!(
        trace.take(),
        [Call::Backup, Call::ReadFirmware, Call::ReadJailbreak]
    );
}

#[test]
fn update_consent_covers_the_slot_and_userdata_with_one_reboot() {
    for (decision, fail_update) in [
        (Decision::Abort, false),
        (Decision::Proceed, true),
        (Decision::Proceed, false),
    ] {
        let dir = tempdir().unwrap();
        let device = Device {
            live: Some((BootSlot::B, "32.7-prod")),
            capture: Some((dir.path().to_owned(), REQUIRED_VERSION)),
            base: Some("original.img".into()),
            fail_update,
            ..Device::default()
        };
        let trace = device.trace.clone();
        let session = Session::spawn(Box::new(device), None);
        connected(&session);
        session.command(Command::Jailbreak(Params::default()));
        let Event::ConfirmRequested { plan, reply } = next(&session) else {
            panic!("no update prompt")
        };
        assert_eq!(
            trace.take(),
            [
                Call::Backup,
                Call::ReadFirmware,
                Call::ReadJailbreak,
                Call::Measure
            ]
        );
        assert_eq!(session.device_jailbreak(), Some(JailbreakStatus::NotFound));
        let update = plan.update.unwrap();
        assert_eq!(update.slot(), BootSlot::B);
        assert!(update.description().contains("Capsule-14"));
        assert!(update.description().contains("32.7-prod"));
        assert!(!plan.fresh && plan.kind == jb_core::scenario::WriteKind::Jailbreak);
        reply.send(decision).unwrap();
        let mut expected = Vec::new();
        if decision == Decision::Proceed {
            expected.push(Call::Build {
                base: Some("original.img".into()),
                adbd: true,
            });
            expected.push(Call::Update(BootSlot::B));
        }
        if decision == Decision::Proceed && !fail_update {
            assert!(matches!(
                next(&session),
                Event::Progress(Progress::WaitingForAdb)
            ));
            assert!(matches!(
                next(&session),
                Event::Progress(Progress::AdbChecked(_))
            ));
            finished(&session).unwrap();
            expected.extend([Call::Write, Call::Reboot, Call::CheckAdb]);
        } else {
            let error = finished(&session).unwrap_err();
            assert_eq!(error.is::<UserCancelled>(), decision == Decision::Abort);
        }
        assert_eq!(trace.take(), expected);
        assert_eq!(
            session.backup_firmware().unwrap().fw_version,
            REQUIRED_VERSION
        );
        let current = session.device_firmware();
        if fail_update {
            assert!(current.is_none());
            assert!(session.device_jailbreak().is_none());
        } else {
            let expected = if decision == Decision::Proceed {
                REQUIRED_VERSION
            } else {
                "32.7-prod"
            };
            assert_eq!(current.unwrap().fw_version, expected);
        }
        jb_core::backup_catalog::read(dir.path())
            .unwrap()
            .verify()
            .unwrap();
    }
}

#[test]
fn a_failed_device_read_is_retried_and_never_replaced_by_backup_metadata() {
    let dir = tempdir().unwrap();
    let device = Device {
        live: Some((BootSlot::B, "invalid")),
        capture: Some((dir.path().to_owned(), REQUIRED_VERSION)),
        ..Device::default()
    };
    let trace = device.trace.clone();
    let session = Session::spawn(Box::new(device), None);
    connected(&session);
    session.command(Command::InspectDevice);
    finished(&session).unwrap_err();
    session.command(Command::Backup);
    finished(&session).unwrap();
    assert_eq!(
        trace.take(),
        [Call::ReadFirmware, Call::Backup, Call::Report]
    );
    for no_backup in [false, true] {
        session.command(Command::Jailbreak(Params {
            no_backup,
            ..Params::default()
        }));
        let error = finished(&session).unwrap_err();
        assert_eq!(
            error.downcast_ref::<FirmwareError>(),
            Some(&FirmwareError::Unknown)
        );
        assert_eq!(
            trace.take(),
            [
                if no_backup {
                    Call::SkipBackup
                } else {
                    Call::Backup
                },
                Call::ReadFirmware
            ]
        );
    }
}

#[test]
fn skipping_backup_does_not_authorize_an_update_even_with_a_cached_backup() {
    let dir = tempdir().unwrap();
    let device = Device {
        live: Some((BootSlot::B, "41.4")),
        capture: Some((dir.path().to_owned(), REQUIRED_VERSION)),
        ..Device::default()
    };
    let trace = device.trace.clone();
    let session = Session::spawn(Box::new(device), None);
    connected(&session);
    session.command(Command::Backup);
    finished(&session).unwrap();
    session.command(Command::Jailbreak(Params {
        no_backup: true,
        ..Params::default()
    }));
    let error = finished(&session).unwrap_err();
    assert_eq!(
        error.downcast_ref::<FirmwareError>(),
        Some(&FirmwareError::Incompatible("41.4".into()))
    );
    assert_eq!(
        trace.take(),
        [
            Call::Backup,
            Call::Report,
            Call::SkipBackup,
            Call::ReadFirmware,
            Call::ReadJailbreak
        ]
    );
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
    assert!(session.backup_firmware().is_some());

    // The active system image is still readable. Corrupt only the other slot.
    let path = dir.path().join("system_b.img");
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[0] ^= 1;
    std::fs::write(path, bytes).unwrap();
    session.command(Command::InspectBackup);
    finished(&session).unwrap_err();
    assert!(session.backup_firmware().is_none());
}

#[test]
fn a_flash_waits_for_explicit_consent_then_reports_the_wifi_address() {
    let ip = std::net::Ipv4Addr::new(192, 0, 2, 42);
    let device = Device {
        adb: Some(Ok(ip)),
        ..Default::default()
    };
    let trace = device.trace.clone();
    let session = Session::spawn(Box::new(device), None);
    session.command(Command::Jailbreak(Params::default()));
    connected(&session);
    let Event::ConfirmRequested { plan, reply } = next(&session) else {
        panic!("no write prompt")
    };
    assert!(plan.update.is_none()); // restricted loader
    assert_eq!(session.device_jailbreak(), Some(JailbreakStatus::Unknown));
    assert_eq!(
        trace.take(),
        [Call::Backup, Call::ReadFirmware, Call::Measure]
    );
    reply.send(Decision::Proceed).unwrap();
    assert!(matches!(
        next(&session),
        Event::Progress(Progress::WaitingForAdb)
    ));
    assert!(matches!(next(&session),
        Event::Progress(Progress::AdbChecked(jb_core::progress::AdbStatus::Connected(addr))) if addr == ip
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
    assert!(device.finish(&report).unwrap_err().is::<UserCancelled>());
    assert!(rx.try_recv().is_err());
}

#[test]
fn stock_recovery_requires_its_own_confirmation_and_skips_backup_overlay_and_adb() {
    use jb_core::firmware::RecoveryAvailable;
    use jb_core::scenario::WriteKind;
    for (inspect, decision) in [
        (true, Decision::Abort),
        (true, Decision::Proceed),
        (false, Decision::Proceed),
    ] {
        let device = Device {
            recovery: true,
            ..Device::default()
        };
        let trace = device.trace.clone();
        let session = Session::spawn(Box::new(device), None);
        connected(&session);
        if inspect {
            session.command(Command::InspectDevice);
            assert!(finished(&session).unwrap_err().is::<RecoveryAvailable>());
            session.command(Command::InspectBackup);
            finished(&session).unwrap();
        }
        session.command(Command::RestoreStock);
        let Event::ConfirmRequested { plan, reply } = next(&session) else {
            panic!("expected confirmation")
        };
        assert_eq!(trace.take(), [Call::ReadFirmware]);
        assert_eq!(plan.kind, WriteKind::RestoreStock);
        assert!(plan.no_backup && plan.fresh && plan.update.is_none());
        assert_eq!(plan.size, 5678);
        reply.send(decision).unwrap();
        if decision == Decision::Proceed {
            finished(&session).unwrap();
            assert_eq!(trace.take(), [Call::WriteStock, Call::Reboot]);
        } else {
            assert!(finished(&session).is_err());
            assert!(trace.take().is_empty());
        }
    }
}

#[test]
fn unknown_mini_stops_before_automatic_backup_or_jailbreak_confirmation() {
    let device = Device {
        recovery: true,
        ..Device::default()
    };
    let trace = device.trace.clone();
    let session = Session::spawn(Box::new(device), None);
    connected(&session);
    session.command(Command::Jailbreak(Params::default()));
    assert!(
        finished(&session)
            .unwrap_err()
            .is::<jb_core::firmware::RecoveryAvailable>()
    );
    assert_eq!(trace.take(), [Call::ReadFirmware]);
}

#[test]
fn rockchip_never_offers_mini_recovery() {
    let device = Device::default();
    let trace = device.trace.clone();
    let session = Session::spawn(Box::new(device), None);
    connected(&session);
    session.command(Command::RestoreStock);
    assert!(finished(&session).is_err());
    assert!(trace.take().is_empty());
}

fn recovery_device(dir: &std::path::Path) -> Device {
    let mut entry = catalog::publish_system(dir, "41.4");
    entry.manifest.model = jb_core::model::Model::CapsulaMiniAmlogic;
    jb_core::backup_catalog::publish(dir, entry.manifest).unwrap();
    Device {
        recovery: true,
        capture: Some((dir.to_owned(), "41.4")),
        ..Device::default()
    }
}

#[test]
fn restore_uses_the_local_capture_for_layout_recovery_with_or_without_preview() {
    use jb_core::scenario::WriteKind;
    for (preview, decision) in [
        (false, Decision::Proceed),
        (true, Decision::Proceed),
        (true, Decision::Abort),
    ] {
        let dir = tempdir().unwrap();
        let device = recovery_device(dir.path());
        let trace = device.trace.clone();
        let session = Session::spawn(Box::new(device), None);
        connected(&session);
        if preview {
            session.command(Command::InspectDevice);
            assert!(
                finished(&session)
                    .unwrap_err()
                    .is::<jb_core::firmware::RecoveryAvailable>()
            );
            session.command(Command::InspectBackup);
            assert!(
                matches!(next(&session), Event::RecoveryBackupReady { version } if version == "41.4")
            );
            finished(&session).unwrap();
            assert_eq!(
                trace.take(),
                [Call::ReadFirmware, Call::CheckRecoveryBackup]
            );
        }
        session.command(Command::Restore);
        let Event::ConfirmRequested { plan, reply } = next(&session) else {
            panic!("expected confirmation")
        };
        assert_eq!(plan.kind, WriteKind::RecoverBackup);
        assert!(plan.mode.contains("41.4"));
        assert!(!plan.mode.contains("28.7-prod"));
        assert!(!plan.fresh && !plan.no_backup && plan.update.is_none());
        assert_eq!(plan.size, 5678);
        assert_eq!(plan.partition, "boot_a, boot_b, system_a, system_b, data");
        let before = trace.take();
        if preview {
            assert_eq!(before, [Call::CheckRecoveryBackup]);
        } else {
            assert_eq!(before, [Call::ReadFirmware, Call::CheckRecoveryBackup]);
        }
        reply.send(decision).unwrap();
        if decision == Decision::Proceed {
            finished(&session).unwrap();
            assert_eq!(trace.take(), [Call::RecoverBackup, Call::Reboot]);
        } else {
            assert!(finished(&session).is_err());
            assert!(trace.take().is_empty());
        }
    }
}

#[test]
fn bad_capture_never_substitutes_ota_and_does_not_block_explicit_ota() {
    let dir = tempdir().unwrap();
    let device = recovery_device(dir.path());
    let trace = device.trace.clone();
    std::fs::write(dir.path().join("system_b.img"), b"broken").unwrap();
    let session = Session::spawn(Box::new(device), None);
    connected(&session);
    session.command(Command::InspectDevice);
    assert!(finished(&session).is_err());
    session.command(Command::InspectBackup);
    assert!(finished(&session).is_err());
    session.command(Command::Restore);
    assert!(finished(&session).is_err());
    assert_eq!(
        trace.take(),
        [
            Call::ReadFirmware,
            Call::CheckRecoveryBackup,
            Call::CheckRecoveryBackup
        ]
    );
    session.command(Command::RestoreStock);
    let Event::ConfirmRequested { plan, reply } = next(&session) else {
        panic!("no OTA prompt")
    };
    assert_eq!(plan.kind, jb_core::scenario::WriteKind::RestoreStock);
    reply.send(Decision::Proceed).unwrap();
    finished(&session).unwrap();
    assert_eq!(
        trace.take(),
        [Call::ReadFirmware, Call::WriteStock, Call::Reboot]
    );
}

#[test]
fn layout_recovery_requires_this_speakers_complete_backup() {
    use jb_core::backup_catalog::{self, Status};
    for kind in ["absent", "partial", "wrong serial", "wrong model"] {
        let dir = tempdir().unwrap();
        let device = recovery_device(dir.path());
        let trace = device.trace.clone();
        let mut m = backup_catalog::read(dir.path()).unwrap().manifest;
        match kind {
            "absent" => std::fs::remove_file(dir.path().join(backup_catalog::MANIFEST)).unwrap(),
            "partial" => m.status = Status::Partial,
            "wrong serial" => m.serial = "other".into(),
            "wrong model" => m.model = jb_core::model::Model::Capsula,
            _ => unreachable!(),
        }
        if kind != "absent" {
            backup_catalog::publish(dir.path(), m).unwrap();
        }
        let session = Session::spawn(Box::new(device), None);
        connected(&session);
        session.command(Command::Restore);
        assert!(finished(&session).is_err(), "{kind}");
        assert_eq!(trace.take(), [Call::ReadFirmware]);
    }
}
