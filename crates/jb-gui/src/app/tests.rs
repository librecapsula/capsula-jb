//! Exercise the safety guards at the UI boundary with session events only.

use super::*;
use iced::keyboard::{Key, Modifiers, key::Named};
use jb_core::firmware::{BootSlot, FirmwareInfo};
use jb_core::ota::Update;
use jb_core::session::Decision;
use std::sync::mpsc::{Receiver, channel};

fn test_app() -> App {
    App::new(|_| panic!("unexpected session"), None)
}

fn pending_write(update: Option<Update>) -> (App, Receiver<Decision>) {
    let mut app = test_app();
    app.on_session_event(Event::DeviceConnected {
        identity: Identity {
            model: Model::Capsula,
            serial: "TEST".into(),
            firstgen: false,
            caveats: vec![],
        },
    });
    app.busy = Busy::Jailbreak;
    let (reply, answer) = channel();
    app.on_session_event(Event::ConfirmRequested {
        plan: WritePlan {
            partition: "data",
            size: 4096,
            fresh: true,
            no_backup: update.is_none(),
            kind: jb_core::scenario::WriteKind::Jailbreak,
            update,
            mode: String::new(),
        },
        reply,
    });
    (app, answer)
}

#[test]
fn repeated_enter_cannot_approve_a_write_or_deletion() {
    let update = Update::new(
        Model::Capsula,
        FirmwareInfo {
            active_slot: BootSlot::A,
            platform: "Capsule-14".into(),
            fw_version: "41.4".into(),
        },
    )
    .unwrap();
    for offer in [None, Some(update)] {
        let (mut app, answer) = pending_write(offer);
        app.on_key(Key::Named(Named::Enter), Modifiers::default());
        assert_eq!(answer.try_recv().unwrap(), Decision::Abort);
    }

    let mut app = test_app();
    app.show_prompt(Confirm::DeleteBackup {
        dir: PathBuf::new(),
    });
    assert_eq!(app.focus, Focus::ModalCancel);
}

#[test]
fn cancelling_a_write_leaves_the_dashboard_clear_but_failures_are_visible() {
    let (mut app, answer) = pending_write(None);
    app.activate(Focus::ModalCancel);
    assert_eq!(answer.try_recv().unwrap(), Decision::Abort);
    app.on_session_event(Event::Finished(Err(
        anyhow::Error::new(UserCancelled).context("подтверждение записи")
    )));
    assert_eq!(app.screen, Screen::Main);
    assert_eq!(app.busy, Busy::None);
    assert!(app.error.is_none() && app.notice.is_none() && app.confirm.is_none());
    assert!(!app.needs_reconnect);

    app.busy = Busy::Jailbreak;
    app.on_session_event(Event::Finished(Err(std::io::Error::other("USB").into())));
    assert!(app.error.is_some());
}

#[test]
fn confirmed_write_cannot_be_cancelled_during_reconnect() {
    let (mut app, answer) = pending_write(None);
    app.activate(Focus::ModalOk);
    assert_eq!(answer.try_recv().unwrap(), Decision::Proceed);

    let (progress, events) = channel();
    let send = |event| progress.send(Event::Progress(event)).unwrap();
    let wait = DeviceWait::begin("reconnect", &send);
    app.on_session_event(events.try_recv().unwrap());
    app.activate(Focus::BackToModels);
    app.request_quit();
    assert!(!app.quit);

    wait.finish(&send).expect("write was interrupted");
    app.on_session_event(events.try_recv().unwrap());
    app.on_session_event(Event::Progress(Progress::WaitingForAdb));
    assert!(matches!(app.confirm, Some(Confirm::WaitingForAdb { .. })));
    app.request_quit();
    assert!(app.quit);
}

#[test]
fn opening_the_journal_during_adb_wait_keeps_the_check_and_its_result() {
    let (mut app, _answer) = pending_write(None);
    app.activate(Focus::ModalOk);
    app.on_session_event(Event::Progress(Progress::WaitingForAdb));
    app.activate(Focus::ModalCancel);
    assert!(app.confirm.is_none() && !app.quit);
    assert_eq!(app.busy, Busy::WaitingForAdb(None));

    let status = AdbStatus::Connected([192, 0, 2, 42].into());
    app.on_session_event(Event::Progress(Progress::AdbChecked(status.clone())));
    app.on_session_event(Event::Finished(Ok(())));
    assert!(
        matches!(app.confirm, Some(Confirm::FlashSuccess { adb: Some(result), .. }) if result == status)
    );
}

#[test]
fn flash_success_keeps_the_address_or_warning_and_requires_reconnect() {
    for adb in [
        None,
        Some(AdbStatus::Connected([192, 0, 2, 42].into())),
        Some(AdbStatus::Unavailable("timeout".into())),
        Some(AdbStatus::NoIp {
            wifi_requested: true,
        }),
    ] {
        let (mut app, _answer) = pending_write(None);
        app.activate(Focus::ModalOk);
        if let Some(status) = adb.clone() {
            app.on_session_event(Event::Progress(Progress::WaitingForAdb));
            app.on_session_event(Event::Progress(Progress::AdbChecked(status)));
        }
        app.on_session_event(Event::Finished(Ok(())));
        assert!(app.needs_reconnect && app.error.is_none());
        assert!(
            matches!(&app.confirm, Some(Confirm::FlashSuccess { adb: report, .. }) if report == &adb)
        );
        app.activate(Focus::CopyIp);
        let expected = match adb {
            Some(AdbStatus::Connected(ip)) => Some(ip),
            _ => None,
        };
        assert_eq!(app.copy_ip.take(), expected);
        assert!(app.confirm.is_some() && !app.quit);
        app.activate(Focus::ModalCancel);
        app.activate(Focus::CopyIp);
        assert!(app.copy_ip.is_none());
    }
}

#[test]
fn only_a_verified_recovery_offer_replaces_the_normal_controls() {
    let mut app = test_app();
    app.busy = Busy::InspectDevice;
    app.on_session_event(Event::Finished(Err(std::io::Error::other("USB").into())));
    assert!(app.recovery.is_none());
    app.busy = Busy::InspectDevice;
    app.on_session_event(Event::Finished(
        Err(RecoveryAvailable { size: 1024 }.into()),
    ));
    assert_eq!(app.focus, Focus::RestoreStock);
    assert!(app.recovery.is_some());
    assert!(!app.write_confirmed);
}

fn mini(serial: &str) -> Identity {
    Identity {
        model: Model::CapsulaMiniAmlogic,
        serial: serial.into(),
        firstgen: false,
        caveats: vec![],
    }
}

#[test]
fn stock_restore_unlocks_controls_without_reusing_the_usb_connection() {
    let mut app = test_app();
    app.on_session_event(Event::DeviceConnected {
        identity: mini("A"),
    });
    app.recovery = Some(RecoveryAvailable { size: 1024 });
    app.busy = Busy::RestoreStock;
    app.on_session_event(Event::Finished(Ok(())));
    app.on_session_event(Event::BackupState(BackupState::None));
    assert!(app.needs_reconnect);
    assert!(!app.enabled(Focus::RestoreStock));
    assert!(app.enabled(Focus::Flash));
    assert!(app.enabled(Focus::TakeBackup));
    assert!(!app.enabled(Focus::Restore));
    app.activate(Focus::SetFormat);
    assert!(app.settings.format_userdata);

    app.on_session_event(Event::BackupState(BackupState::Complete {
        dir: "test".into(),
    }));
    assert!(!app.enabled(Focus::TakeBackup));
    assert!(app.enabled(Focus::Restore));
    app.activate(Focus::DeleteBackup);
    assert!(matches!(app.confirm, Some(Confirm::DeleteBackup { .. })));
    assert_eq!(app.focus, Focus::ModalCancel);
}

fn settings_app(dir: &Path) -> App {
    let mut app = test_app();
    app.settings_dir = Some(dir.into());
    app.on_session_event(Event::DeviceConnected {
        identity: mini("A"),
    });
    app.busy = Busy::None;
    app.needs_reconnect = true;
    app
}

#[test]
fn advanced_settings_apply_together_and_block_background_actions() {
    let dir = tempfile::tempdir().unwrap();
    let connect = || settings_app(dir.path());
    let mut app = connect();
    assert!(!app.settings.format_userdata && !app.settings.no_backup);
    app.activate(Focus::SetFormat);
    app.activate(Focus::SetNoBackup);
    app.activate(Focus::Advanced);
    let draft = app.advanced.as_ref().unwrap();
    assert!(draft.adbd && !draft.disable_voice_agent && !draft.wifi);
    assert!(!app.enabled(Focus::Flash) && !app.enabled(Focus::SetNoBackup));
    app.activate(Focus::SetAdbd);
    app.activate(Focus::SetVoiceAgent);
    app.activate(Focus::SetWifi);
    app.edit_wifi(Focus::WifiSsid, "Дом".into());
    app.activate(Focus::SaveSettings);
    assert!(app.advanced.as_ref().unwrap().error.is_some());
    assert!(!dir.path().join("settings.toml").exists());
    assert!(app.settings.adbd && !app.settings.disable_voice_agent && app.settings.wifi.is_none());
    app.edit_wifi(Focus::WifiPassword, "password".into());
    app.activate(Focus::SaveSettings);
    assert!(app.advanced.is_none() && app.enabled(Focus::Flash));
    assert!(!app.settings.adbd && app.settings.disable_voice_agent);
    assert_eq!(app.settings.wifi.as_ref().unwrap().ssid(), "Дом");

    let mut app = connect();
    assert!(!app.settings.format_userdata && !app.settings.no_backup);
    app.activate(Focus::Advanced);
    let draft = app.advanced.as_ref().unwrap();
    assert!(!draft.adbd && draft.disable_voice_agent && draft.wifi);
    assert!(draft.password.is_empty() && draft.has_saved_key(&app.settings));
    app.activate(Focus::SaveSettings);
    assert!(app.advanced.is_none());
    app.activate(Focus::Advanced);
    app.edit_wifi(Focus::WifiSsid, "Другая".into());
    app.activate(Focus::SaveSettings);
    assert!(app.advanced.is_some(), "a saved key is bound to its SSID");
    app.activate(Focus::SetWifi);
    app.on_key(Key::Named(Named::Escape), Modifiers::default());
    assert!(!app.quit && app.advanced.is_none());
    assert_eq!(connect().settings.wifi.as_ref().unwrap().ssid(), "Дом");
    app.activate(Focus::Advanced);
    app.activate(Focus::SetWifi);
    app.activate(Focus::SaveSettings);
    assert!(connect().settings.wifi.is_none());
}

#[test]
fn failed_save_warns_but_keeps_current_choices_on_a_planned_reconnect() {
    let blocked = tempfile::NamedTempFile::new().unwrap();
    let mut app = settings_app(blocked.path());
    app.activate(Focus::Advanced);
    app.activate(Focus::SetAdbd);
    app.activate(Focus::SaveSettings);
    assert!(app.error.is_some() && !app.settings.adbd);

    app.pending = Some((mini("A"), Focus::Flash));
    app.on_session_event(Event::DeviceConnected {
        identity: mini("A"),
    });
    assert!(app.pending.is_some() && !app.settings.adbd);
}

#[test]
fn another_speaker_cannot_inherit_a_pending_flash_or_its_settings() {
    let mut app = test_app();
    app.settings.no_backup = true;
    app.settings.wifi = Some(jb_core::overlay::WifiNetwork::new("test", "password").unwrap());
    app.pending = Some((mini("A"), Focus::Flash));
    app.on_session_event(Event::DeviceConnected {
        identity: mini("B"),
    });
    assert!(app.pending.is_none());
    assert!(!app.settings.no_backup);
    assert!(app.settings.wifi.is_none());
    assert!(app.error.is_some());
}

#[test]
fn failed_inspection_discards_the_pending_action() {
    let mut app = test_app();
    app.pending = Some((mini("A"), Focus::TakeBackup));
    app.on_session_event(Event::DeviceConnected {
        identity: mini("A"),
    });
    assert!(app.pending.is_some());
    app.on_session_event(Event::Finished(Err(std::io::Error::other("USB").into())));
    assert!(app.pending.is_none());
    assert_eq!(app.busy, Busy::None);
    assert!(app.error.is_some());
}

#[test]
fn layout_recovery_prefers_verified_backup_then_unlocks_after_reboot() {
    let mut app = test_app();
    app.on_session_event(Event::DeviceConnected {
        identity: mini("A"),
    });
    app.on_session_event(Event::Finished(
        Err(RecoveryAvailable { size: 1024 }.into()),
    ));
    app.on_session_event(Event::BackupState(BackupState::Complete {
        dir: "test".into(),
    }));
    assert!(app.recovery_backup_version.is_none());
    assert_eq!(app.focus, Focus::RestoreStock);
    app.busy = Busy::InspectBackup;
    app.on_session_event(Event::RecoveryBackupReady {
        version: "41.4".into(),
    });
    app.on_session_event(Event::Finished(Ok(())));
    assert_eq!(app.focus, Focus::Restore);
    app.busy = Busy::Restore;
    app.on_session_event(Event::Finished(Ok(())));
    assert!(app.needs_reconnect);
    assert!(app.recovery.is_none() && app.recovery_backup_version.is_none());
    assert!(app.enabled(Focus::Flash));
    assert!(app.enabled(Focus::Restore));
}

#[test]
fn an_unreadable_saved_slot_never_offers_a_firmware_update() {
    let mut app = test_app();
    app.recovery = Some(RecoveryAvailable { size: 1024 });
    app.busy = Busy::InspectBackup;
    app.on_session_event(Event::Finished(Err(FirmwareError::Unknown.into())));
    assert!(app.recovery.is_some());
    assert!(app.recovery_backup_version.is_none());
    assert!(app.error.is_some() && app.confirm.is_none());
}
