//! Exercise the safety guards at the UI boundary with session events only.

use super::*;
use iced::keyboard::{Key, Modifiers, key::Named};
use jb_core::firmware::{BootSlot, FirmwareInfo};
use jb_core::ota::Update;
use jb_core::scenario::{WriteKind, WriteOutcome};
use jb_core::session::Decision;
use std::sync::mpsc::{Receiver, channel};

fn test_app() -> App {
    App::new(|_| panic!("unexpected session"), None)
}

fn success(kind: WriteKind, adb: Option<AdbStatus>) -> Event {
    Event::Finished(Ok(Some(WriteOutcome {
        kind,
        message: "Итог из сессии".into(),
        adb,
    })))
}

fn pending_write(update: Option<Update>) -> (App, Receiver<Decision>) {
    let mut app = test_app();
    app.on_session_event(Event::DeviceConnected {
        identity: Identity {
            model: Model::Capsula,
            serial: "TEST".into(),
            firstgen: false,
            restricted_loader: false,
        },
    });
    app.busy = Busy::Jailbreak;
    let (reply, answer) = channel();
    app.on_session_event(Event::ConfirmRequested {
        plan: WritePlan {
            model: Model::Capsula,
            partition: "data",
            size: 4096,
            data: jb_core::scenario::DataAction::Format,
            backup: update.as_ref().map(|_| jb_core::scenario::PlanBackup {
                created_utc: "2026-01-01T00:00:00Z".into(),
                recovery_version: None,
            }),
            kind: jb_core::scenario::WriteKind::Jailbreak,
            update,
            mode: String::new(),
        },
        reply,
    });
    (app, answer)
}

#[test]
fn restricted_loaders_load_the_profile_but_never_remember_consent_to_erase() {
    for model in [Model::Capsula, Model::PrestigioSmartvoice] {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app();
        app.settings_dir = Some(dir.path().into());
        app.selected_model = model;
        let identity = Identity {
            model,
            serial: "TEST".into(),
            firstgen: model == Model::Capsula,
            restricted_loader: true,
        };
        profiles::save(
            dir.path(),
            &identity,
            &Params {
                adbd: false,
                disable_voice_agent: true,
                no_backup: true,
                format_userdata: true,
                ..Params::default()
            },
        )
        .unwrap();
        app.on_session_event(Event::DeviceConnected { identity });
        let next = app.on_session_event(Event::BackupState(BackupState::None));
        assert!(matches!(next, Next::None));
        assert_eq!(app.busy, Busy::None);
        assert!(app.backup_or_restore(Focus::TakeBackup).is_none());
        assert!(!app.settings.adbd && app.settings.disable_voice_agent);
        assert!(!app.settings.no_backup && !app.settings.format_userdata);
        assert!(!app.can_prepare_flash());
        assert_eq!(app.primary_focus(), Focus::Advanced);
        assert!(!app.enabled(Focus::RestoreStock));
        app.on_key(Key::Named(Named::Escape), Modifiers::default());
        assert!(app.quit);
    }
}

#[test]
fn shortcuts_and_repeated_enter_cannot_approve_a_write() {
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
        for modifiers in [Modifiers::default(), Modifiers::CTRL, Modifiers::LOGO] {
            app.on_key(Key::Character("y".into()), modifiers);
        }
        assert!(answer.try_recv().is_err());
        app.on_key(Key::Named(Named::Enter), Modifiers::default());
        assert_eq!(answer.try_recv().unwrap(), Decision::Abort);
    }
}

#[test]
fn delete_prompt_defaults_to_cancel_and_never_approves_a_replacement() {
    use jb_core::backup_catalog::{self, BackupManifest, Status};
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("data.img");
    std::fs::write(&image, [1]).unwrap();
    let mut manifest = BackupManifest {
        format: backup_catalog::FORMAT,
        model: Model::CapsulaMiniAmlogic,
        serial: "A".into(),
        created_utc: "2026-01-01T00:00:00Z".into(),
        tool_version: "test".into(),
        status: Status::Complete,
        notes: vec![],
        images: vec![backup_catalog::ImageEntry {
            partition: "data".into(),
            file: "data.img".into(),
            size: 1,
            sha256: jb_core::backup_store::file_sha256(&image).unwrap(),
            complete: true,
        }],
        extras: vec![],
    };
    let mut app = settings_app(dir.path());
    let saved = backup_catalog::publish(dir.path(), manifest.clone()).unwrap();
    app.backup = Some(BackupState::Complete { dir: saved.dir });
    app.activate(Focus::DeleteBackup);
    assert!(
        app.confirm.is_none(),
        "deletion is available only in the details"
    );
    app.activate(Focus::Details);
    app.activate(Focus::DeleteBackup);
    app.on_key(Key::Character("y".into()), Modifiers::CTRL);
    assert_eq!(app.focus, Focus::ModalCancel);
    assert!(matches!(app.confirm, Some(Confirm::DeleteBackup { .. })));

    manifest.created_utc = "2026-01-02T00:00:00Z".into();
    backup_catalog::publish(dir.path(), manifest).unwrap();
    app.activate(Focus::ModalOk);
    assert!(app.error.is_some() && dir.path().join(backup_catalog::MANIFEST).exists());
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
fn waiting_after_consent_can_be_cancelled_before_the_first_write() {
    let (mut app, answer) = pending_write(None);
    app.activate(Focus::ModalOk);
    assert_eq!(answer.try_recv().unwrap(), Decision::Proceed);
    let (progress, events) = channel();
    let wait = DeviceWait::begin("read", &|ev| progress.send(Event::Progress(ev)).unwrap());
    app.on_session_event(events.try_recv().unwrap());
    app.journal.extend(std::iter::once("USB timeout".into()));
    app.activate(Focus::BackToModels);
    assert_eq!(app.screen, Screen::ModelSelect);
    assert!(wait.check().unwrap_err().is::<UserCancelled>());
    assert!(app.journal.has_report());
    app.activate(Focus::Report);
    let preview = app.report_preview.as_deref().unwrap();
    assert!(preview.contains("отмена") && preview.contains("USB timeout"));
}

#[test]
fn writing_and_verification_cannot_be_cancelled_during_reconnect() {
    let (mut app, answer) = pending_write(None);
    assert!(!app.approved && !app.writing());
    app.activate(Focus::ModalOk);
    assert_eq!(answer.try_recv().unwrap(), Decision::Proceed);
    assert!(app.approved && !app.writing());

    app.on_session_event(Event::Progress(Progress::WriteStarted {
        name: "data".into(),
    }));
    app.on_session_event(Event::Progress(Progress::VerifyStarted {
        name: "data".into(),
    }));
    assert_eq!(app.write_stage.as_deref(), Some("Проверяю data"));
    app.on_session_event(Event::Progress(Progress::TransferProgress {
        name: "data".into(),
        done: 16,
        total: 32,
    }));
    let (progress, events) = channel();
    let send = |event| progress.send(Event::Progress(event)).unwrap();
    let wait = DeviceWait::begin("reconnect", &send);
    app.on_session_event(events.try_recv().unwrap());
    assert_eq!(app.progress.as_ref().unwrap().done, 16);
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
fn write_failures_keep_the_whole_diagnostic_and_require_a_new_session() {
    for cause in [
        anyhow::Error::new(DeviceDisconnected),
        anyhow::Error::new(UserCancelled),
        anyhow::Error::new(RecoveryAvailable { size: 512 }),
        anyhow::anyhow!("verify"),
    ] {
        let (mut app, _answer) = pending_write(None);
        app.activate(Focus::ModalOk);
        app.on_session_event(Event::Progress(Progress::WriteStarted {
            name: "data".into(),
        }));
        let error = cause.context("partial write data");
        let expected = format!("{error:#}");
        let next = app.on_session_event(Event::Finished(Err(error)));
        assert!(matches!(next, Next::Reconnect));
        assert_eq!(app.error, Some(expected));
        assert!(app.pending.is_none());
        app.on_session_event(Event::DeviceConnected {
            identity: mini("B"),
        });
        assert!(matches!(
            app.on_session_event(Event::BackupState(BackupState::None)),
            Next::Run(Command::InspectDevice)
        ));
    }
}

#[test]
fn opening_the_journal_during_adb_wait_keeps_the_check_and_its_result() {
    let (mut app, _answer) = pending_write(None);
    app.activate(Focus::ModalOk);
    app.on_session_event(Event::Progress(Progress::WaitingForAdb));
    app.activate(Focus::ModalCancel);
    assert!(app.confirm.is_none() && !app.quit && app.log_open);
    assert_eq!(app.busy, Busy::WaitingForAdb);

    let status = AdbStatus::Connected([192, 0, 2, 42].into());
    app.on_session_event(Event::Progress(Progress::AdbChecked(status.clone())));
    app.on_session_event(success(WriteKind::Jailbreak, Some(status.clone())));
    assert!(
        matches!(app.confirm, Some(Confirm::FlashSuccess { outcome, .. }) if outcome.adb == Some(status))
    );
}

#[test]
fn retrying_adb_shows_the_new_result_and_still_requires_reconnect_before_writing() {
    let mut app = test_app();
    app.screen = Screen::Main;
    app.needs_reconnect = true;
    app.busy = Busy::WaitingForAdb;
    app.retrying_adb = Some(WriteOutcome {
        kind: WriteKind::Jailbreak,
        message: "Запись завершена. Проверка чтением недоступна для userdata.".into(),
        adb: Some(AdbStatus::Unavailable("timeout".into())),
    });
    app.on_session_event(Event::Progress(Progress::WaitingForAdb));
    app.activate(Focus::ModalCancel);
    assert!(app.log_open && !app.writing());
    app.on_session_event(Event::Progress(Progress::AdbChecked(AdbStatus::Connected(
        [192, 0, 2, 17].into(),
    ))));
    assert!(matches!(
        app.on_session_event(Event::Finished(Ok(None))),
        Next::None
    ));
    assert_eq!(app.busy, Busy::None);
    assert!(app.needs_reconnect && app.pending.is_none());
    assert!(app.enabled(Focus::CopyIp) && !app.enabled(Focus::CheckAdb));
    app.activate(Focus::CopyIp);
    assert_eq!(app.clipboard.as_deref(), Some("192.0.2.17"));
    app.activate(Focus::ModalCancel);
    let message = app.notice.unwrap();
    assert!(message.contains("userdata") && message.contains("Запуск подтверждён"));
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
        app.on_session_event(success(WriteKind::Jailbreak, adb.clone()));
        assert!(app.needs_reconnect && app.error.is_none());
        assert!(
            matches!(&app.confirm, Some(Confirm::FlashSuccess { outcome, .. }) if outcome.adb == adb && outcome.message == "Итог из сессии")
        );
        app.activate(Focus::CopyIp);
        let expected = match adb {
            Some(AdbStatus::Connected(ip)) => Some(ip),
            _ => None,
        };
        assert_eq!(app.clipboard.take(), expected.map(|ip| ip.to_string()));
        assert!(!app.enabled(Focus::CopyCommands));
        if let Some(ip) = expected {
            app.activate(Focus::More);
            app.activate(Focus::CopyCommands);
            assert_eq!(
                app.clipboard.take().unwrap(),
                AdbStatus::wifi_commands(ip).join("\n")
            );
        }
        assert!(app.confirm.is_some() && !app.quit);
        app.activate(Focus::ModalCancel);
        app.activate(Focus::CopyIp);
        assert!(app.clipboard.is_none());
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
    assert!(!app.writing());
}

fn mini(serial: &str) -> Identity {
    Identity {
        model: Model::CapsulaMiniAmlogic,
        serial: serial.into(),
        firstgen: false,
        restricted_loader: false,
    }
}

#[test]
fn only_restricted_loaders_require_both_explicit_options() {
    for (model, firstgen, restricted_loader) in [
        (Model::CapsulaMiniAmlogic, false, false),
        (Model::Capsula, false, false),
        (Model::Capsula, true, true),
        (Model::Capsula, false, true),
        (Model::PrestigioSmartvoice, false, true),
    ] {
        let mut app = test_app();
        app.selected_model = model;
        app.screen = Screen::Main;
        app.needs_reconnect = true;
        app.backup = Some(BackupState::None);
        app.identity = Some(Identity {
            model,
            firstgen,
            restricted_loader,
            ..mini("TEST")
        });
        assert_eq!(app.enabled(Focus::TakeBackup), !restricted_loader);
        let default_mode = if restricted_loader {
            DataMode::OptionsRequired
        } else {
            DataMode::Preserve
        };
        assert_eq!(app.data_mode(), default_mode);
        assert_eq!(app.enabled(Focus::Flash), !restricted_loader);
        toggle_option(&mut app, Focus::SetFormat);
        assert!(app.settings.format_userdata && !app.settings.no_backup);
        assert_eq!(app.enabled(Focus::Flash), !restricted_loader);
        if restricted_loader {
            app.activate(Focus::Flash);
            assert!(app.pending.is_none());
        }
        toggle_option(&mut app, Focus::SetNoBackup);
        assert_eq!(app.data_mode(), DataMode::Format);
        assert!(app.enabled(Focus::Flash));
        toggle_option(&mut app, Focus::SetFormat);
        assert!(!app.settings.format_userdata && app.settings.no_backup);
        assert_eq!(app.data_mode(), default_mode);
        assert_eq!(app.enabled(Focus::Flash), !restricted_loader);

        app.backup = Some(BackupState::Complete { dir: "test".into() });
        assert_eq!(app.enabled(Focus::Flash), !restricted_loader);
        app.activate(Focus::Details);
        assert_eq!(app.enabled(Focus::Restore), !restricted_loader);
        assert!(app.enabled(Focus::DeleteBackup));
    }
}

#[test]
fn restricted_connection_consent_cannot_enable_flash_or_resume_a_backup_action() {
    for (focus, state) in [
        (Focus::TakeBackup, BackupState::None),
        (Focus::TakeBackup, BackupState::Incomplete),
        (Focus::Restore, BackupState::Complete { dir: "test".into() }),
    ] {
        let mut app = test_app();
        let normal = Identity {
            model: Model::Capsula,
            ..mini("A")
        };
        app.pending = Some((normal.clone(), focus));
        let (reply, answer) = channel();
        app.on_session_event(Event::AttentionRequested {
            notice: vec![],
            reply,
        });
        app.activate(Focus::ModalOk);
        assert_eq!(answer.try_recv().unwrap(), Decision::Proceed);
        app.on_session_event(Event::DeviceConnected {
            identity: Identity {
                restricted_loader: true,
                ..normal
            },
        });
        let next = app.on_session_event(Event::BackupState(state));
        assert!(matches!(next, Next::None));
        assert!(app.pending.is_none() && app.error.is_some());
        assert!(!app.settings.format_userdata && !app.settings.no_backup);
    }
}

#[test]
fn only_prestigio_offers_a_stock_install_in_details_and_rechecks_identity() {
    for (model, serial, resume) in [
        (Model::Capsula, "A", false),
        (Model::PrestigioSmartvoice, "A", true),
        (Model::PrestigioSmartvoice, "B", false),
    ] {
        let mut app = test_app();
        let id = Identity {
            model,
            serial: "A".into(),
            firstgen: model == Model::Capsula,
            restricted_loader: true,
        };
        app.selected_model = model;
        app.screen = Screen::Main;
        app.identity = Some(id.clone());
        app.needs_reconnect = true;
        assert!(!app.enabled(Focus::RestoreStock));
        app.activate(Focus::Details);
        assert_eq!(app.details, model == Model::PrestigioSmartvoice);
        assert_eq!(app.enabled(Focus::RestoreStock), app.details);

        app.pending = Some((id.clone(), Focus::RestoreStock));
        app.on_session_event(Event::DeviceConnected {
            identity: Identity {
                serial: serial.into(),
                ..id
            },
        });
        let next = app.on_session_event(Event::BackupState(BackupState::None));
        assert_eq!(matches!(next, Next::Run(Command::RestoreStock)), resume);
        assert_eq!(app.error.is_some(), !resume);
    }
}

#[test]
fn incomplete_attempts_can_be_retried_but_invalid_backups_are_protected() {
    let mut app = test_app();
    app.screen = Screen::Main;
    app.needs_reconnect = true;
    app.identity = Some(mini("A"));
    app.on_session_event(Event::BackupState(BackupState::Incomplete));
    assert!(app.enabled(Focus::TakeBackup) && app.enabled(Focus::Flash));
    assert!(!app.enabled(Focus::Restore) && !app.enabled(Focus::DeleteBackup));

    app.on_session_event(Event::BackupState(BackupState::Complete {
        dir: "test".into(),
    }));
    assert!(app.backup_dir().is_some());
    app.busy = Busy::InspectBackup;
    app.on_session_event(Event::BackupState(BackupState::Invalid {
        dir: "test".into(),
        reason: "SHA256".into(),
    }));
    app.on_session_event(Event::Finished(Err(anyhow::anyhow!("SHA256"))));
    assert!(app.backup_dir().is_none());
    for focus in [
        Focus::TakeBackup,
        Focus::Restore,
        Focus::DeleteBackup,
        Focus::Flash,
    ] {
        assert!(!app.enabled(focus));
    }
    toggle_option(&mut app, Focus::SetNoBackup);
    assert!(app.enabled(Focus::Flash));
    assert!(!app.enabled(Focus::Restore) && !app.enabled(Focus::DeleteBackup));
    app.recovery = Some(RecoveryAvailable { size: 1024 });
    assert!(app.enabled(Focus::RestoreStock) && !app.enabled(Focus::Restore));
}

#[test]
fn stock_restore_unlocks_controls_without_reusing_the_usb_connection() {
    let mut app = test_app();
    app.on_session_event(Event::DeviceConnected {
        identity: mini("A"),
    });
    app.recovery = Some(RecoveryAvailable { size: 1024 });
    app.busy = Busy::RestoreStock;
    app.on_session_event(Event::BackupState(BackupState::None));
    app.on_session_event(success(WriteKind::RestoreStock, None));
    assert!(app.needs_reconnect);
    assert!(!app.enabled(Focus::RestoreStock));
    assert!(app.enabled(Focus::Flash));
    assert!(app.enabled(Focus::TakeBackup));
    assert!(!app.enabled(Focus::Restore));
    toggle_option(&mut app, Focus::SetFormat);
    assert!(app.settings.format_userdata);

    app.on_session_event(Event::BackupState(BackupState::Complete {
        dir: "test".into(),
    }));
    assert!(!app.enabled(Focus::TakeBackup));
    assert!(!app.enabled(Focus::Restore));
    app.activate(Focus::Details);
    assert!(app.enabled(Focus::Restore));
    assert!(app.enabled(Focus::DeleteBackup));
}

fn toggle_option(app: &mut App, option: Focus) {
    app.activate(Focus::Advanced);
    app.activate(option);
    app.activate(Focus::SaveSettings);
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
    assert!(!app.enabled(Focus::SetFormat) && !app.enabled(Focus::SetNoBackup));
    app.activate(Focus::Advanced);
    app.activate(Focus::SetFormat);
    app.activate(Focus::SetNoBackup);
    let draft = app.advanced.as_ref().unwrap();
    assert!(draft.adbd && !draft.disable_voice_agent && !draft.wifi);
    assert!(!app.enabled(Focus::Flash) && draft.no_backup && draft.format_userdata);
    assert!(!app.settings.no_backup && !app.settings.format_userdata);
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
    assert!(app.settings.no_backup && app.settings.format_userdata);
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
fn planned_backup_and_restore_check_identity_and_catalog_without_reading_the_marker() {
    let complete = BackupState::Complete { dir: "test".into() };
    for (action, serial, state, allowed) in [
        (Focus::TakeBackup, "A", BackupState::None, true),
        (Focus::TakeBackup, "A", BackupState::Incomplete, true),
        (Focus::Restore, "A", complete.clone(), true),
        (Focus::Restore, "A", BackupState::None, false),
        (Focus::TakeBackup, "A", complete.clone(), false),
        (Focus::Restore, "B", complete, false),
    ] {
        let mut app = test_app();
        app.pending = Some((mini("A"), action));
        app.on_session_event(Event::DeviceConnected {
            identity: mini(serial),
        });
        let next = app.on_session_event(Event::BackupState(state));
        assert!(app.pending.is_none());
        if allowed {
            assert!(matches!(
                (action, next),
                (Focus::TakeBackup, Next::Run(Command::Backup))
                    | (Focus::Restore, Next::Run(Command::Restore))
            ));
        } else {
            assert!(matches!(next, Next::Run(Command::InspectDevice)));
            assert!(app.error.is_some());
        }
    }
}

#[test]
fn successful_writes_clear_only_the_one_off_options_and_show_the_actual_result() {
    for kind in [
        WriteKind::Jailbreak,
        WriteKind::RestoreBackup,
        WriteKind::RecoverBackup,
        WriteKind::RestoreStock,
    ] {
        let mut app = test_app();
        app.settings.no_backup = true;
        app.settings.format_userdata = true;
        app.settings.adbd = false;
        app.settings.disable_voice_agent = true;
        app.on_session_event(success(kind, None));
        assert!(!app.settings.no_backup && !app.settings.format_userdata);
        assert!(!app.settings.adbd && app.settings.disable_voice_agent);
        if kind != WriteKind::Jailbreak {
            assert_eq!(app.notice.as_deref(), Some("Итог из сессии"));
        }
    }
}

#[test]
fn failed_inspection_discards_the_pending_action() {
    let mut app = test_app();
    app.pending = Some((mini("A"), Focus::Flash));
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
    let catalog = || Event::BackupState(BackupState::Complete { dir: "test".into() });
    assert!(matches!(
        app.on_session_event(catalog()),
        Next::Run(Command::InspectDevice)
    ));
    assert!(matches!(app.on_session_event(catalog()), Next::None));
    let next = app.on_session_event(Event::Finished(
        Err(RecoveryAvailable { size: 1024 }.into()),
    ));
    assert!(matches!(next, Next::Run(Command::InspectBackup)));
    assert!(app.recovery_backup_version.is_none());
    assert_eq!(app.focus, Focus::RestoreStock);
    app.busy = Busy::InspectBackup;
    app.on_session_event(Event::RecoveryBackupReady {
        version: "41.4".into(),
    });
    app.on_session_event(Event::Finished(Ok(None)));
    assert_eq!(app.focus, Focus::Restore);
    app.busy = Busy::Restore;
    app.on_session_event(success(WriteKind::RecoverBackup, None));
    assert!(app.needs_reconnect);
    assert!(app.recovery.is_none() && app.recovery_backup_version.is_none());
    assert!(app.enabled(Focus::Flash));
    assert!(!app.enabled(Focus::Restore));
    app.activate(Focus::Details);
    assert!(app.enabled(Focus::Restore));
}

#[test]
fn target_mismatch_blocks_rollback_without_marking_the_copy_corrupt() {
    let mut app = test_app();
    app.on_session_event(Event::DeviceConnected {
        identity: mini("A"),
    });
    // As on the result screen, allow local controls without a live USB session.
    app.needs_reconnect = true;
    app.busy = Busy::Restore;
    app.on_session_event(Event::BackupState(BackupState::Complete {
        dir: "test".into(),
    }));
    app.on_session_event(Event::Finished(Err(jb_core::backup::IncompatibleLayout(
        "BBT",
    )
    .into())));
    assert!(matches!(app.backup, Some(BackupState::Complete { .. })));
    assert!(!app.enabled(Focus::Flash));
    app.activate(Focus::Details);
    assert!(!app.enabled(Focus::Restore));
    assert!(app.enabled(Focus::DeleteBackup));
    app.busy = Busy::InspectBackup;
    app.on_session_event(Event::BackupState(BackupState::Complete {
        dir: "test".into(),
    }));
    app.on_session_event(Event::Finished(Ok(None)));
    assert!(
        app.enabled(Focus::Restore),
        "a replacement may use the same directory"
    );
    app.incompatible_layout = true;
    app.on_session_event(Event::DeviceConnected {
        identity: mini("B"),
    });
    assert!(!app.incompatible_layout);
}

#[test]
fn recovery_recheck_failure_revokes_the_preview_even_if_catalog_still_says_complete() {
    let mut app = test_app();
    app.recovery = Some(RecoveryAvailable { size: 1024 });
    app.recovery_backup_version = Some("41.4".into());
    app.busy = Busy::Restore;
    app.on_session_event(Event::BackupState(BackupState::Complete {
        dir: "test".into(),
    }));
    app.on_session_event(Event::Finished(Err(anyhow::anyhow!("BBT"))));
    assert!(app.recovery_backup_version.is_none() && app.recovery.is_some());
    assert!(app.error.is_some());

    // The verified version arrives before the replacement's catalog event.
    app.on_session_event(Event::BackupState(BackupState::Invalid {
        dir: "test".into(),
        reason: "SHA256".into(),
    }));
    app.busy = Busy::InspectBackup;
    app.on_session_event(Event::RecoveryBackupReady {
        version: "44.90".into(),
    });
    app.on_session_event(Event::BackupState(BackupState::Complete {
        dir: "test".into(),
    }));
    app.on_session_event(Event::Finished(Ok(None)));
    assert_eq!(app.recovery_backup_version.as_deref(), Some("44.90"));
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

#[test]
fn github_report_keeps_the_failure_and_progress_but_excludes_untrusted_text() {
    let mut app = test_app();
    app.selected_model = Model::CapsulaMiniAmlogic;
    let private = "PRIVATE-NETWORK password /Users/testuser 192.0.2.1";
    app.journal.extend(std::iter::once(private.into()));
    app.on_session_event(Event::DeviceConnected {
        identity: mini("SERIAL-PRIVATE"),
    });
    app.on_session_event(Event::BackupState(BackupState::Complete {
        dir: private.into(),
    }));
    app.journal.report.begin(&Command::Restore);
    app.on_session_event(Event::Progress(Progress::TransferProgress {
        name: format!("чтение {private}"),
        done: 42,
        total: 1024,
    }));
    app.on_session_event(Event::Finished(Err(anyhow::anyhow!("{private}"))));
    app.journal.report.begin(&Command::Restore);
    app.on_session_event(Event::Progress(Progress::Verified {
        name: "boot_a".into(),
    }));
    app.on_session_event(Event::Progress(Progress::WriteStarted {
        name: private.into(),
    }));
    app.on_session_event(Event::Progress(Progress::TransferProgress {
        name: private.into(),
        done: 567,
        total: 1024,
    }));
    app.on_session_event(Event::Finished(Err(anyhow::Error::new(
        std::io::Error::from_raw_os_error(1234),
    )
    .context(private))));
    app.on_session_event(Event::WaitingForDevice {
        hints: vec![private.into()],
    });
    app.on_session_event(success(
        WriteKind::Jailbreak,
        Some(AdbStatus::Connected([192, 0, 2, 1].into())),
    ));
    app.on_session_event(Event::Finished(Err(jb_core::progress::WaitTimeout.into())));
    let report = app.journal.report.text(app.selected_model, "GUI");
    assert!(report.contains("capsula-mini-amlogic") && report.contains("567/1024"));
    assert!(report.contains("запись не началась") && report.contains("42/1024"));
    assert!(
        report.contains("1234") && report.contains("boot_a") && report.contains("срок ожидания")
    );
    assert!(report.contains("S/N SERIAL…"));
    for secret in ["SERIAL-", "PRIVATE", "password", "testuser", "192.0.2.1"] {
        assert!(!report.contains(secret), "{report}");
    }
    assert!(app.journal.content().text().contains(private));
}

#[test]
fn cancel_or_apply_one_off_options_without_saving_a_profile() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = settings_app(dir.path());
    app.activate(Focus::Advanced);
    app.activate(Focus::SetFormat);
    app.activate(Focus::SetNoBackup);
    app.on_key(Key::Named(Named::Escape), Modifiers::default());
    assert!(!app.settings.no_backup && !app.settings.format_userdata);
    toggle_option(&mut app, Focus::SetNoBackup);
    assert!(app.settings.no_backup && !app.settings.format_userdata);
    assert!(app.error.is_none());
    assert!(!dir.path().join("settings.toml").exists());
}

#[test]
fn inspecting_a_device_cannot_lose_a_draft_or_focus_a_destructive_action() {
    for state in [
        BackupState::None,
        BackupState::Complete { dir: "test".into() },
    ] {
        let mut app = test_app();
        app.on_session_event(Event::DeviceConnected {
            identity: mini("A"),
        });
        app.needs_reconnect = true;
        app.on_session_event(Event::BackupState(state));
        app.activate(Focus::Advanced);
        assert!(app.advanced.is_none());
        let next = app.on_session_event(Event::Finished(Ok(None)));
        if matches!(next, Next::Run(Command::InspectBackup)) {
            app.busy = Busy::InspectBackup;
            app.on_session_event(Event::Finished(Ok(None)));
        }
        assert_eq!(app.focus, Focus::Flash);
        assert!(!app.enabled(Focus::Restore) && !app.enabled(Focus::DeleteBackup));
        if app.backup_dir().is_none() {
            assert!(
                !app.enabled(Focus::Details),
                "no firmware or backup to show"
            );
            continue;
        }
        app.activate(Focus::Details);
        assert!(app.details);
        app.on_key(Key::Named(Named::Escape), Modifiers::default());
        assert!(!app.quit && !app.details && app.focus == Focus::Flash);
    }
}

#[test]
fn report_copies_the_visible_log_snapshot_and_keeps_the_original_local() {
    let mut app = test_app();
    app.screen = Screen::Waiting;
    let line = "12:34:56.789 ERROR USB timeout for SERIAL-PRIVATE\nfailed reading /mnt/private/SERIAL-PRIVATE/boot_a.img";
    app.journal.extend(std::iter::once(line.into()));
    app.on_session_event(Event::DeviceConnected {
        identity: mini("SERIAL-PRIVATE"),
    });
    app.on_session_event(Event::BackupState(BackupState::Complete {
        dir: "/mnt/private/SERIAL-PRIVATE".into(),
    }));
    assert!(!app.can_read_journal());
    app.activate(Focus::Journal);
    assert!(app.can_read_journal());
    app.activate(Focus::Report);
    let shown = app.report_preview.clone().unwrap();
    assert!(shown.contains("S/N SERIAL…"));
    assert!(
        shown.contains("12:34:56.789 ERROR USB timeout for SERIAL…")
            && shown.contains("boot_a.img")
    );
    assert!(!shown.contains("/mnt/private"));
    app.on_session_event(Event::Connecting);
    app.journal.extend(std::iter::once("later".into()));
    assert!(!app.enabled(Focus::CopyFull) && !shown.contains("PRIVATE"));
    app.activate(Focus::CopyReport);
    assert_eq!(app.clipboard.take().unwrap(), shown);
    app.on_key(Key::Named(Named::Escape), Modifiers::default());
    assert!(app.report_preview.is_none() && !app.quit);
    app.activate(Focus::CopyFull);
    assert_eq!(app.clipboard.unwrap(), format!("{line}\nlater"));
}
