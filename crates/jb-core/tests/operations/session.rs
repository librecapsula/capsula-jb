use super::{Call, Device, SERIAL, catalog};
use anyhow::{Result, anyhow};
use jb_core::backend::ConnectError;
use jb_core::firmware::{BootSlot, FirmwareError};
use jb_core::model::Model::{Capsula, CapsulaMiniAmlogic, PrestigioSmartvoice};
use jb_core::overlay::JailbreakStatus;
use jb_core::progress::{AdbStatus, DeviceWait, Progress, UserCancelled};
use jb_core::scenario::{BackupState, DataAction, Params};
use jb_core::session::{Command, Decision, Event, Session};
use std::collections::VecDeque;
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;
use tempfile::tempdir;

// Bound every wait. An unexpected prompt should fail the test, not hang CI.
const TIMEOUT: Duration = Duration::from_secs(3);

fn raw_event(session: &Session) -> Event {
    session
        .events()
        .recv_timeout(TIMEOUT)
        .expect("missing session event")
}

fn next(session: &Session) -> Event {
    loop {
        match raw_event(session) {
            Event::Progress(
                Progress::WriteStarted { .. }
                | Progress::Unverified { .. }
                | Progress::Verified { .. },
            ) => continue,
            event => return event,
        }
    }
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

fn completed(session: &Session) -> (BackupState, Result<Option<jb_core::scenario::WriteOutcome>>) {
    let Event::BackupState(state) = next(session) else {
        panic!("no final backup state")
    };
    match next(session) {
        Event::Finished(result) => (state, result),
        event => panic!("expected completion, got {event:?}"),
    }
}

fn finished(session: &Session) -> Result<()> {
    completed(session).1.map(|_| ())
}

fn stopped(session: &Session) {
    assert!(matches!(next(session), Event::Finished(Err(_))));
    assert!(matches!(
        session.events().recv_timeout(TIMEOUT),
        Err(RecvTimeoutError::Disconnected)
    ));
}

#[test]
fn restricted_loader_rejects_backup_inspection_without_scanning_disk() {
    let device = Device {
        restricted_loader: true,
        ..Device::default()
    };
    let trace = device.trace.clone();
    let session = Session::spawn(Box::new(device), None);
    connected(&session);
    session.command(Command::InspectBackup);
    finished(&session).unwrap_err();
    assert!(trace.take().is_empty());
}

#[test]
fn prestigio_offers_the_correct_ota_without_reading_or_changing_userdata() {
    use jb_core::ota::BootPriorities::Preserve;
    use jb_core::scenario::WriteKind;
    for decision in [Decision::Abort, Decision::Proceed] {
        let device = Device {
            model: Some(PrestigioSmartvoice),
            restricted_loader: true,
            boot_priorities: Some(Preserve),
            ..Device::default()
        };
        let trace = device.trace.clone();
        let session = Session::spawn(Box::new(device), None);
        assert!(matches!(connected(&session), BackupState::None));
        session.command(Command::RestoreStock);
        let Event::ConfirmRequested { plan, reply } = next(&session) else {
            panic!("no stock prompt")
        };
        assert_eq!(trace.take(), [Call::InspectBoot]);
        assert_eq!(plan.kind, WriteKind::RestoreStock);
        assert_eq!(plan.data, DataAction::Preserve);
        assert!(plan.backup.is_none());
        let update = plan.update.unwrap();
        assert_eq!(update.platform(), "prestigio-smartvoice-1");
        assert_eq!(update.target_version(), "29.13.4-prod");
        assert_eq!(update.source_version(), None);
        assert!(update.description().contains("vbmeta_a"));
        reply.send(decision).unwrap();
        if decision == Decision::Abort {
            assert!(finished(&session).unwrap_err().is::<UserCancelled>());
            assert!(trace.take().is_empty());
        } else {
            let outcome = completed(&session).1.unwrap().unwrap();
            assert!(outcome.adb.is_none());
            assert_eq!(
                trace.take(),
                [
                    Call::Update(BootSlot::B),
                    Call::Update(BootSlot::A),
                    Call::Reboot
                ]
            );
        }
    }
}

#[test]
fn full_access_requires_a_live_firmware_before_creating_a_backup() {
    let device = Device::default();
    let trace = device.trace.clone();
    let session = Session::spawn(Box::new(device), None);
    connected(&session);
    session.command(Command::Jailbreak(Params::default()));
    assert_eq!(
        finished(&session)
            .unwrap_err()
            .downcast_ref::<FirmwareError>(),
        Some(&FirmwareError::Unknown)
    );
    assert_eq!(trace.take(), [Call::ReadFirmware]);
}

#[test]
fn other_rockchip_platform_is_rejected_before_backup_even_with_matching_version() {
    let device = Device {
        live_platform: Some("prestigio-smartvoice-1"),
        live: Some((BootSlot::B, "44.90")),
        ..Device::default()
    };
    let trace = device.trace.clone();
    let session = Session::spawn(Box::new(device), None);
    connected(&session);
    session.command(Command::Jailbreak(Params::default()));
    assert!(matches!(
        finished(&session)
            .unwrap_err()
            .downcast_ref::<FirmwareError>(),
        Some(FirmwareError::UnsupportedPlatform(_))
    ));
    assert_eq!(trace.take(), [Call::ReadFirmware]);
}

#[test]
fn failed_preparation_precedes_discovery_and_any_queued_operation() {
    for absent in [true, false] {
        let device = Device {
            absent,
            prepare_error: Some(anyhow!("driver setup failed")),
            ..Device::default()
        };
        let trace = device.trace.clone();
        let session = Session::spawn(Box::new(device), None);
        session.command(Command::Backup);
        let Event::Finished(Err(error)) = raw_event(&session) else {
            panic!("must not announce discovery or connect before setup succeeds");
        };
        assert_eq!(error.to_string(), "driver setup failed");
        assert!(trace.take().is_empty());
    }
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
                notice: vec!["restricted".into()],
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
    assert_eq!(notice, ["restricted"]);
    reply.send(Decision::Proceed).unwrap();
    connected(&session);
    finished(&session).unwrap();
    assert_eq!(trace.take(), [Call::Backup]);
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
        live: Some((BootSlot::B, Capsula.firmware_version())),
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
    assert_eq!(live.fw_version, Capsula.firmware_version());

    session.command(Command::Backup);
    finished(&session).unwrap();
    assert_eq!(trace.take(), [Call::Backup]);
    assert_eq!(session.verified_backup().unwrap().0, "2026-01-01T00:00:00Z");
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
        let slots = session.backup_slots().unwrap();
        assert_eq!(slots.active_slot, Some(BootSlot::A));
        assert_eq!(slots.version(BootSlot::A), Some(version));
        assert_eq!(slots.version(BootSlot::B), Some("28.7-prod"));
        drop(reply); // Losing the UI must never imply consent.
        finished(&session).unwrap_err();
    }
    session.forget_backup();
    assert!(session.backup_firmware().is_none());
    assert!(session.backup_slots().is_none());
    assert!(session.verified_backup().is_none());
    assert_eq!(session.device_firmware(), Some(live));
    assert_eq!(session.device_jailbreak(), Some(installed));
}

#[test]
fn replacing_a_backup_while_a_prompt_is_open_revokes_its_version_label() {
    let dir = tempdir().unwrap();
    let session = Session::spawn(
        Box::new(Device {
            live: Some((BootSlot::A, Capsula.firmware_version())),
            capture: Some((dir.path().to_owned(), "32.70")),
            ..Default::default()
        }),
        None,
    );
    connected(&session);
    session.command(Command::Jailbreak(Params::default()));
    let Event::ConfirmRequested { reply, .. } = next(&session) else {
        panic!("no confirm")
    };
    assert_eq!(session.backup_firmware().unwrap().fw_version, "32.70");
    catalog::publish_system(dir.path(), "45.00");
    reply.send(Decision::Abort).unwrap();
    let (state, result) = completed(&session);
    assert!(matches!(state, BackupState::Complete { .. }));
    assert!(result.unwrap_err().is::<UserCancelled>());
    assert!(session.backup_firmware().is_none());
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
            live: Some((BootSlot::A, Capsula.firmware_version())),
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
        assert!(session.device_jailbreak().is_none());
        assert_eq!(
            session.device_firmware().unwrap().fw_version,
            Capsula.firmware_version()
        );
        let mut expected = vec![];
        if !no_backup {
            expected.push(Call::Backup);
        }
        expected.extend([
            Call::Measure,
            Call::ReadData,
            Call::Build {
                base: Some(0),
                adbd: false,
            },
            Call::Write,
            Call::Reboot,
        ]);
        assert_eq!(trace.take(), expected);
        assert_eq!(
            jb_core::backup_catalog::read(dir.path()).unwrap().manifest,
            entry.manifest
        );
    }
}

#[test]
fn missing_rollback_image_stops_before_offering_an_update() {
    let dir = tempdir().unwrap();
    let mut entry = catalog::publish_system(dir.path(), Capsula.firmware_version());
    entry.manifest.images.retain(|i| i.partition != "vbmeta_b");
    jb_core::backup_catalog::publish(dir.path(), entry.manifest).unwrap();
    let device = Device {
        live: Some((BootSlot::B, "41.4")),
        capture: Some((dir.path().to_owned(), Capsula.firmware_version())),
        ..Device::default()
    };
    let trace = device.trace.clone();
    let session = Session::spawn(Box::new(device), None);
    connected(&session);
    session.command(Command::Jailbreak(Params::default()));
    let error = finished(&session).unwrap_err();
    assert!(format!("{error:#}").contains("vbmeta_b"));
    assert_eq!(trace.take(), [Call::ReadFirmware, Call::Backup]);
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
            capture: Some((dir.path().to_owned(), Capsula.firmware_version())),
            live_byte: 0x55,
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
            [Call::ReadFirmware, Call::Backup, Call::Measure]
        );
        assert!(session.device_jailbreak().is_none());
        let update = plan.update.as_ref().unwrap();
        assert_eq!(update.active_slot(), Some(BootSlot::B));
        assert_eq!(update.source_version(), Some("32.7-prod"));
        assert!(update.description().contains("Capsule-14"));
        assert!(update.description().contains("32.7-prod"));
        assert_eq!(plan.data, DataAction::ApplyToCurrent);
        assert_eq!(plan.kind, jb_core::scenario::WriteKind::Jailbreak);
        assert!(plan.summary().contains("OTA 44.90 · слот B"));
        reply.send(decision).unwrap();
        let mut expected = Vec::new();
        if decision == Decision::Proceed {
            expected.push(Call::ReadData);
            expected.push(Call::Build {
                base: Some(0x55),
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
            Capsula.firmware_version()
        );
        let current = session.device_firmware();
        if fail_update {
            assert!(current.is_none());
            assert!(session.device_jailbreak().is_none());
        } else {
            let expected = if decision == Decision::Proceed {
                Capsula.firmware_version()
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
        capture: Some((dir.path().to_owned(), Capsula.firmware_version())),
        ..Device::default()
    };
    let trace = device.trace.clone();
    let session = Session::spawn(Box::new(device), None);
    connected(&session);
    session.command(Command::InspectDevice);
    finished(&session).unwrap_err();
    session.command(Command::Backup);
    finished(&session).unwrap();
    assert_eq!(trace.take(), [Call::ReadFirmware, Call::Backup]);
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
        assert_eq!(trace.take(), [Call::ReadFirmware]);
    }
}

#[test]
fn skipping_backup_does_not_authorize_an_update_even_with_a_cached_backup() {
    let dir = tempdir().unwrap();
    let device = Device {
        live: Some((BootSlot::B, "41.4")),
        capture: Some((dir.path().to_owned(), Capsula.firmware_version())),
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
        Some(&FirmwareError::Incompatible {
            found: "41.4".into(),
            target: "44.90"
        })
    );
    assert_eq!(trace.take(), [Call::Backup, Call::ReadFirmware]);
}

#[test]
fn inspecting_an_existing_backup_verifies_the_whole_capture_before_caching() {
    let dir = tempdir().unwrap();
    catalog::publish_system(dir.path(), Capsula.firmware_version());
    let device = Device {
        capture: Some((dir.path().to_owned(), Capsula.firmware_version())),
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
    assert!(matches!(
        completed(&session),
        (BackupState::Invalid { .. }, Err(_))
    ));
    assert!(session.backup_firmware().is_none());
    assert!(session.backup_slots().is_none());
    catalog::publish_system(dir.path(), Capsula.firmware_version());
    session.command(Command::InspectBackup);
    assert!(matches!(
        completed(&session),
        (BackupState::Complete { .. }, Ok(None))
    ));
}

#[test]
fn firstgen_updates_both_slots_without_claiming_a_verified_version() {
    let params = Params {
        no_backup: true,
        format_userdata: true,
        adbd: false,
        ..Params::default()
    };
    use BootSlot::{A, B};
    use jb_core::ota::BootPriorities::{Preserve, RestorePriorities};
    for (boot, decision, fail_update) in [
        (RestorePriorities, Decision::Abort, false),
        (RestorePriorities, Decision::Proceed, true),
        (Preserve, Decision::Proceed, false),
        (RestorePriorities, Decision::Proceed, false),
    ] {
        let device = Device {
            restricted_loader: true,
            firstgen: true,
            boot_priorities: Some(boot),
            fail_update,
            ..Default::default()
        };
        let trace = device.trace.clone();
        let session = Session::spawn(Box::new(device), None);
        connected(&session);
        // The dashboard preview must not try to read system or userdata either.
        session.command(Command::InspectDevice);
        finished(&session).unwrap();
        assert!(trace.take().is_empty());
        assert!(session.device_firmware().is_none());
        assert_eq!(session.device_jailbreak(), Some(JailbreakStatus::Unknown));
        session.command(Command::Jailbreak(params.clone()));
        let Event::ConfirmRequested { plan, reply } = next(&session) else {
            panic!("missing first-generation OTA prompt")
        };
        assert_eq!(trace.take(), [Call::InspectBoot, Call::Measure]);
        assert!(plan.backup.is_none());
        assert_eq!(plan.data, DataAction::Format);
        assert!(plan.summary().contains("OTA 44.90 · оба слота"));
        let repair = boot == RestorePriorities;
        assert_eq!(plan.summary().contains("misc"), repair);
        assert_eq!(plan.mode.contains("misc"), repair);
        let update = plan.update.unwrap();
        assert_eq!(update.active_slot(), None);
        assert_eq!(update.target_slots(), [B, A]);
        assert_eq!(update.repairs_misc(), repair);
        assert_eq!(update.source_version(), None);
        assert_eq!(update.platform(), "Capsule-14");
        let description = update.description();
        assert!(description.contains(Capsula.firmware_version()));
        assert!(description.contains("оба слота"));
        assert!(description.contains("system_a, boot_a, vbmeta_a"));
        assert!(description.contains("system_b, boot_b, vbmeta_b"));
        reply.send(decision).unwrap();
        let result = completed(&session).1;
        assert!(session.device_firmware().is_none());
        let calls = trace.take();
        if decision == Decision::Abort {
            assert!(result.unwrap_err().is::<UserCancelled>());
            assert!(calls.is_empty());
            continue;
        }
        let mut expected = vec![
            Call::Build {
                base: None,
                adbd: false,
            },
            Call::Update(B),
        ];
        if fail_update {
            assert!(
                result
                    .unwrap_err()
                    .is::<jb_core::session::WriteInterrupted>()
            );
        } else {
            let message = result.unwrap().unwrap().message;
            assert!(message.contains("system_a") && message.contains("system_b"));
            assert_eq!(
                message.contains("Приоритеты загрузки восстановлены"),
                repair
            );
            expected.extend([Call::Update(A), Call::Write]);
            if repair {
                expected.push(Call::RepairBoot);
            }
            expected.push(Call::Reboot);
        }
        assert_eq!(calls, expected);
    }
}

#[test]
fn firstgen_requires_valid_metadata_before_confirmation() {
    let device = Device {
        restricted_loader: true,
        firstgen: true,
        ..Default::default()
    };
    let trace = device.trace.clone();
    let session = Session::spawn(Box::new(device), None);
    connected(&session);
    session.command(Command::Jailbreak(Params {
        no_backup: true,
        format_userdata: true,
        ..Default::default()
    }));
    finished(&session).unwrap_err();
    assert_eq!(trace.take(), [Call::InspectBoot]);
}

#[test]
fn firstgen_never_activates_a_partial_install_or_reboots_after_failed_repair() {
    for fail_write in [true, false] {
        let device = Device {
            restricted_loader: true,
            firstgen: true,
            boot_priorities: Some(jb_core::ota::BootPriorities::RestorePriorities),
            fail_write,
            fail_repair: !fail_write,
            ..Default::default()
        };
        let trace = device.trace.clone();
        let session = Session::spawn(Box::new(device), None);
        connected(&session);
        session.command(Command::Jailbreak(Params {
            no_backup: true,
            format_userdata: true,
            adbd: false,
            ..Params::default()
        }));
        let Event::ConfirmRequested { reply, .. } = next(&session) else {
            panic!("missing first-generation OTA prompt")
        };
        reply.send(Decision::Proceed).unwrap();
        if fail_write {
            assert!(matches!(
                next(&session),
                Event::Progress(Progress::TransferProgress { .. })
            ));
        }
        let error = completed(&session).1.unwrap_err();
        assert!(error.is::<jb_core::session::WriteInterrupted>());
        let calls = trace.take();
        assert!(calls.contains(&Call::Write));
        assert_eq!(calls.contains(&Call::RepairBoot), !fail_write);
        assert!(!calls.contains(&Call::Reboot));
    }
}

#[test]
fn restricted_flash_waits_for_explicit_consent_then_reports_the_wifi_address() {
    use jb_core::ota::BootPriorities::RestorePriorities;
    use jb_core::overlay::WifiNetwork;
    use jb_core::scenario::WriteKind;

    let ip = std::net::Ipv4Addr::new(192, 0, 2, 42);
    let params = Params {
        no_backup: true,
        format_userdata: true,
        disable_voice_agent: true,
        wifi: Some(WifiNetwork::new("network", "password").unwrap()),
        ..Params::default()
    };
    for (model, board, version) in [
        (Capsula, "Capsule-14", "44.90"),
        (
            PrestigioSmartvoice,
            "prestigio-smartvoice-1",
            "29.13.4-prod",
        ),
    ] {
        let device = Device {
            // Revision 010* has a numeric serial, unlike first-generation speakers.
            firstgen: false,
            model: Some(model),
            restricted_loader: true,
            boot_priorities: Some(RestorePriorities),
            adb: VecDeque::from([Ok(Some(ip)), Ok(Some(ip))]).into(),
            ..Default::default()
        };
        let trace = device.trace.clone();
        let session = Session::spawn(Box::new(device), None);
        session.command(Command::Jailbreak(params.clone()));
        connected(&session);
        let Event::ConfirmRequested { plan, reply } = next(&session) else {
            panic!("no write prompt for {board}")
        };
        assert_eq!(plan.kind, WriteKind::Jailbreak);
        assert!(plan.backup.is_none());
        assert_eq!(plan.data, DataAction::Format);
        let update = plan.update.unwrap();
        assert_eq!(update.platform(), board);
        assert_eq!(update.target_version(), version);
        assert!(update.repairs_misc());
        assert!(session.device_jailbreak().is_none());
        assert_eq!(trace.take(), [Call::InspectBoot, Call::Measure]);
        reply.send(Decision::Proceed).unwrap();

        let check_ip = || {
            assert!(matches!(
                next(&session),
                Event::Progress(Progress::WaitingForAdb)
            ));
            assert!(matches!(next(&session),
                Event::Progress(Progress::AdbChecked(AdbStatus::Connected(addr))) if addr == ip
            ));
        };
        check_ip();
        let outcome = completed(&session).1.unwrap().unwrap();
        assert!(outcome.message.contains("Проверка чтением недоступна"));
        assert_eq!(session.device_jailbreak(), Some(JailbreakStatus::Current));
        assert_eq!(
            trace.take(),
            [
                Call::Build {
                    base: None,
                    adbd: true
                },
                Call::Update(BootSlot::B),
                Call::Update(BootSlot::A),
                Call::Write,
                Call::RepairBoot,
                Call::Reboot,
                Call::CheckAdb,
            ]
        );
        session.command(Command::CheckAdb);
        check_ip();
        assert!(matches!(next(&session), Event::Finished(Ok(None))));
        assert_eq!(trace.take(), [Call::CheckAdb]);
    }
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
            model: Some(CapsulaMiniAmlogic),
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
        assert!(plan.backup.is_none() && plan.data == DataAction::Format && plan.update.is_none());
        assert!(plan.summary().contains("из OTA") && plan.summary().contains("оба слота"));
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
        model: Some(CapsulaMiniAmlogic),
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
fn recognised_mini_does_not_offer_destructive_layout_recovery() {
    let device = Device {
        model: Some(CapsulaMiniAmlogic),
        live_platform: Some("Capsula-mini-6"),
        live: Some((BootSlot::A, "44.90")),
        ..Device::default()
    };
    let trace = device.trace.clone();
    let session = Session::spawn(Box::new(device), None);
    connected(&session);
    session.command(Command::RestoreStock);
    finished(&session).unwrap_err();
    assert_eq!(trace.take(), [Call::ReadFirmware]);
}

#[test]
fn capsula_never_offers_stock_restore_even_with_a_restricted_loader() {
    for restricted_loader in [false, true] {
        let device = Device {
            restricted_loader,
            ..Device::default()
        };
        let trace = device.trace.clone();
        let session = Session::spawn(Box::new(device), None);
        connected(&session);
        session.command(Command::RestoreStock);
        assert!(finished(&session).is_err());
        assert!(trace.take().is_empty());
    }
}

fn recovery_device(dir: &std::path::Path) -> Device {
    let mut entry = catalog::publish_system(dir, "41.4");
    entry.manifest.model = CapsulaMiniAmlogic;
    jb_core::backup_catalog::publish(dir, entry.manifest).unwrap();
    Device {
        model: Some(CapsulaMiniAmlogic),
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
        assert!(plan.data == DataAction::Restore && plan.update.is_none());
        assert_eq!(
            plan.backup.as_ref().unwrap().recovery_version.as_deref(),
            Some("41.4")
        );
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
            session.command(Command::InspectBackup);
            finished(&session).unwrap();
            assert!(trace.take().is_empty());
        } else {
            assert!(finished(&session).is_err());
            assert!(trace.take().is_empty());
            session.command(Command::InspectBackup);
            assert!(matches!(next(&session), Event::RecoveryBackupReady { .. }));
            finished(&session).unwrap();
            assert_eq!(trace.take(), [Call::CheckRecoveryBackup]);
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
    assert_eq!(trace.take(), [Call::ReadFirmware]);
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
            "partial" => m.status = Status::LegacyPartial,
            "wrong serial" => m.serial = "other".into(),
            "wrong model" => m.model = jb_core::model::Model::Capsula,
            _ => unreachable!(),
        }
        if kind != "absent" {
            std::fs::write(
                dir.path().join(backup_catalog::MANIFEST),
                serde_json::to_vec(&m).unwrap(),
            )
            .unwrap();
        }
        let session = Session::spawn(Box::new(device), None);
        connected(&session);
        session.command(Command::Restore);
        assert!(finished(&session).is_err(), "{kind}");
        assert_eq!(trace.take(), [Call::ReadFirmware]);
    }
}

#[test]
fn same_size_corruption_after_preview_invalidates_flash_and_recovery() {
    for recovery in [false, true] {
        let dir = tempdir().unwrap();
        let device = if recovery {
            recovery_device(dir.path())
        } else {
            catalog::publish_system(dir.path(), Capsula.firmware_version());
            Device {
                live: Some((BootSlot::A, Capsula.firmware_version())),
                capture: Some((dir.path().to_owned(), Capsula.firmware_version())),
                ..Device::default()
            }
        };
        let trace = device.trace.clone();
        let session = Session::spawn(Box::new(device), None);
        connected(&session);
        if recovery {
            session.command(Command::InspectDevice);
            finished(&session).unwrap_err();
        }
        session.command(Command::InspectBackup);
        if recovery {
            assert!(matches!(next(&session), Event::RecoveryBackupReady { .. }));
        }
        finished(&session).unwrap();
        assert!(session.backup_firmware().is_some());
        trace.take();
        let path = dir.path().join("system_b.img");
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[0] ^= 1;
        std::fs::write(&path, &bytes).unwrap();
        session.command(if recovery {
            Command::Restore
        } else {
            Command::Jailbreak(Params::default())
        });
        let (state, result) = completed(&session);
        assert!(result.unwrap_err().is::<jb_core::backup::InvalidBackup>());
        assert!(
            matches!(state,BackupState::Invalid { reason, .. } if reason.contains("system_b.img"))
        );
        assert!(session.backup_firmware().is_none());
        assert!(!trace.take().contains(&Call::Write));
        if recovery {
            bytes[0] ^= 1;
            std::fs::write(path, bytes).unwrap();
            session.command(Command::InspectBackup);
            assert!(matches!(
                next(&session),
                Event::RecoveryBackupReady { version } if version == "41.4"
            ));
            finished(&session).unwrap();
            assert_eq!(trace.take(), [Call::CheckRecoveryBackup]);

            session.command(Command::Restore);
            let Event::ConfirmRequested { reply, .. } = next(&session) else {
                panic!("no new recovery prompt")
            };
            assert_eq!(
                trace.take(),
                [Call::ReadFirmware, Call::CheckRecoveryBackup]
            );
            reply.send(Decision::Abort).unwrap();
            assert!(finished(&session).unwrap_err().is::<UserCancelled>());
            assert!(trace.take().is_empty());
        }
    }
}

#[test]
fn incompatible_target_does_not_invalidate_files_or_fall_back_to_ota() {
    let dir = tempdir().unwrap();
    let mut device = recovery_device(dir.path());
    device.incompatible_target = true;
    let trace = device.trace.clone();
    let session = Session::spawn(Box::new(device), None);
    connected(&session);
    session.command(Command::Restore);
    let (state, result) = completed(&session);
    assert!(matches!(state, BackupState::Complete { .. }));
    assert!(format!("{:#}", result.unwrap_err()).contains("different layout"));
    assert_eq!(
        trace.take(),
        [Call::ReadFirmware, Call::CheckRecoveryBackup]
    );
}

#[test]
fn failure_before_and_after_first_write_have_different_consequences() {
    for fail_read in [true, false] {
        let dir = tempdir().unwrap();
        let device = Device {
            live: Some((BootSlot::B, "41.4")),
            capture: Some((dir.path().to_owned(), Capsula.firmware_version())),
            fail_read,
            fail_write: !fail_read,
            ..Default::default()
        };
        let trace = device.trace.clone();
        let session = Session::spawn(Box::new(device), None);
        connected(&session);
        session.command(Command::Jailbreak(Params::default()));
        let Event::ConfirmRequested { reply, .. } = next(&session) else {
            panic!("no confirm")
        };
        assert_eq!(
            trace.take(),
            [Call::ReadFirmware, Call::Backup, Call::Measure]
        );
        reply.send(Decision::Proceed).unwrap();
        if !fail_read {
            assert!(
                matches!(raw_event(&session),Event::Progress(Progress::WriteStarted {name}) if name=="system_b")
            );
            assert!(
                matches!(raw_event(&session),Event::Progress(Progress::Verified {name}) if name=="system_b")
            );
            assert!(
                matches!(raw_event(&session),Event::Progress(Progress::WriteStarted {name}) if name=="data")
            );
            assert!(matches!(
                raw_event(&session),
                Event::Progress(Progress::TransferProgress { done: 1024, .. })
            ));
        }
        let (state, result) = completed(&session);
        let err = result.unwrap_err();
        let message = format!("{err:#}");
        assert!(matches!(state, BackupState::Complete { .. }));
        assert_eq!(message.contains("частичная запись"), !fail_read);
        assert_eq!(err.is::<jb_core::session::WriteInterrupted>(), !fail_read);
        assert_eq!(message.contains("Данные колонки не изменены"), fail_read);
        if fail_read {
            assert_eq!(trace.take(), [Call::ReadData]);
            assert_eq!(session.device_firmware().unwrap().fw_version, "41.4");
        } else {
            assert!(err.is::<jb_core::backend::DeviceDisconnected>());
            assert!(
                message.contains("system_b")
                    && message.contains("запись data")
                    && message.contains("1024 из 4096")
            );
            assert!(!trace.take().contains(&Call::Reboot));
            assert!(session.device_firmware().is_none());
        }
        session.command(Command::CheckAdb);
        assert!(matches!(raw_event(&session), Event::Finished(Err(_))));
        assert!(trace.take().is_empty());
    }
}

#[test]
fn formatting_needs_no_preview_and_unavailable_diagnostics_do_not_confirm_boot() {
    let dir = tempdir().unwrap();
    let device = Device {
        live: Some((BootSlot::B, Capsula.firmware_version())),
        capture: Some((dir.path().to_owned(), Capsula.firmware_version())),
        adb: VecDeque::from([Err("timeout")]).into(),
        ..Default::default()
    };
    let trace = device.trace.clone();
    let session = Session::spawn(Box::new(device), None);
    connected(&session);
    session.command(Command::Jailbreak(Params {
        format_userdata: true,
        ..Default::default()
    }));
    let Event::ConfirmRequested { reply, .. } = next(&session) else {
        panic!("no prompt")
    };
    reply.send(Decision::Proceed).unwrap();
    assert!(matches!(
        next(&session),
        Event::Progress(Progress::WaitingForAdb)
    ));
    assert!(matches!(
        next(&session),
        Event::Progress(Progress::AdbChecked(_))
    ));
    let outcome = completed(&session).1.unwrap().unwrap();
    assert!(outcome.summary().contains("Запуск не подтверждён"));
    assert!(session.device_jailbreak().is_none());
    let calls = trace.take();
    assert!(!calls.contains(&Call::ReadJailbreak) && !calls.contains(&Call::ReadData));
}

#[test]
fn retry_checks_only_the_installed_marker_and_sanitizes_the_result() {
    let ip = std::net::Ipv4Addr::new(192, 0, 2, 41);
    let device = Device {
        live: Some((BootSlot::A, Capsula.firmware_version())),
        adb: VecDeque::from([Err("timeout"), Err("private error"), Ok(None), Ok(Some(ip))]).into(),
        ..Default::default()
    };
    let trace = device.trace.clone();
    let session = Session::spawn(Box::new(device), None);
    connected(&session);
    session.command(Command::Jailbreak(Params {
        wifi: Some(jb_core::overlay::WifiNetwork::new("network", "password").unwrap()),
        ..Params::default()
    }));
    let Event::ConfirmRequested { reply, .. } = next(&session) else {
        panic!("no prompt")
    };
    reply.send(Decision::Proceed).unwrap();
    assert!(matches!(
        next(&session),
        Event::Progress(Progress::WaitingForAdb)
    ));
    assert!(matches!(
        next(&session),
        Event::Progress(Progress::AdbChecked(AdbStatus::Unavailable(_)))
    ));
    finished(&session).unwrap();
    trace.take();
    let mut report = jb_core::report::Report::default();
    for (expected, label) in [
        (
            AdbStatus::Unavailable("Не удалось проверить ADB по USB. private error".into()),
            "недоступен",
        ),
        (
            AdbStatus::NoIp {
                wifi_requested: true,
            },
            "нет IP",
        ),
        (AdbStatus::Connected(ip), "есть IP"),
    ] {
        report.begin(&Command::CheckAdb);
        session.command(Command::CheckAdb);
        let mut event = || {
            let event = raw_event(&session);
            report.record(&event);
            event
        };
        assert!(matches!(event(), Event::Progress(Progress::WaitingForAdb)));
        assert!(
            matches!(event(), Event::Progress(Progress::AdbChecked(status)) if status == expected)
        );
        assert!(matches!(event(), Event::Finished(Ok(None))));
        assert_eq!(trace.take(), [Call::CheckAdb]);
        assert_eq!(
            session.device_jailbreak(),
            (!matches!(expected, AdbStatus::Unavailable(_))).then_some(JailbreakStatus::Current)
        );
        let text = report.text(jb_core::model::Model::Capsula, "GUI");
        assert!(text.ends_with(&format!("Повторная проверка ADB — {label}")));
        assert!(!text.contains("private") && !text.contains(&ip.to_string()));
    }
}

#[test]
fn retry_requires_a_completed_flash_with_adb_in_this_session() {
    let device = Device {
        live: Some((BootSlot::A, Capsula.firmware_version())),
        ..Default::default()
    };
    let trace = device.trace.clone();
    let session = Session::spawn(Box::new(device), None);
    connected(&session);
    let refused = || {
        session.command(Command::CheckAdb);
        assert!(matches!(raw_event(&session), Event::Finished(Err(_))));
        assert!(trace.take().is_empty());
    };
    refused();
    session.command(Command::Jailbreak(Params {
        adbd: false,
        ..Params::default()
    }));
    let Event::ConfirmRequested { reply, .. } = next(&session) else {
        panic!("no prompt")
    };
    reply.send(Decision::Proceed).unwrap();
    finished(&session).unwrap();
    assert!(!trace.take().contains(&Call::CheckAdb));
    refused();
}
