//! State-machine tests over a fake backend — no terminal, no hardware.

use super::*;
use iced::keyboard::{Key, Modifiers, key::Named};
use jb_core::backend::{Backend, ConnectError};
use jb_core::backup_catalog::{self, BackupEntry, BackupManifest, ImageEntry};
use jb_core::firmware::{BootSlot, FirmwareInfo, Reader};
use jb_core::model::Model;
use jb_core::progress::Progress;
use jb_core::scenario::Prepared;
use jb_core::session::{Event, Identity};
use std::time::Duration;

/// The same fake as jb-core's session tests, reused through a
/// fresh Session per case (the worker serves one op at a time).
/// `fatals`: how many first connects fail with a Fatal (a
/// device-state problem, the reconnect modal); `attentions`: how many
/// next connects return the degraded-flow Attention before the
/// identity succeeds (the rockchip first-gen settlement).
struct FakeBackend {
    identity: Identity,
    present: bool,
    fatals: std::cell::Cell<u32>,
    attentions: std::cell::Cell<u32>,
    capture: Option<(tempfile::TempDir, &'static str)>,
}

impl jb_core::scenario::Platform for FakeBackend {
    fn ensure_backup(
        &mut self,
        no_backup: bool,
        _p: jb_core::progress::ProgressFn,
    ) -> anyhow::Result<Prepared> {
        if let Some((dir, version)) = &self.capture
            && !no_backup
        {
            let dumped = backup_catalog::read(dir.path()).is_none();
            if dumped {
                publish_capture(dir.path(), self.identity.model, version);
            }
            return Ok(Prepared {
                base: None,
                dumped,
                dir: Some(dir.path().into()),
                complete: true,
            });
        }
        Ok(Prepared {
            base: if no_backup { None } else { Some("x".into()) },
            dumped: false,
            dir: None,
            complete: true,
        })
    }
    fn backup_state(&self) -> jb_core::scenario::BackupState {
        if let Some((dir, _)) = &self.capture
            && backup_catalog::read(dir.path()).is_some()
        {
            return jb_core::scenario::BackupState::Verified {
                dir: dir.path().into(),
            };
        }
        jb_core::scenario::BackupState::None
    }
    fn data_size(&mut self, _p: jb_core::progress::ProgressFn) -> anyhow::Result<u64> {
        Ok(4096)
    }
    fn data_partition(&self) -> &'static str {
        "testpart"
    }
    fn describe_write(&self, _f: bool, _n: bool) -> String {
        "test".into()
    }
    fn describe_restore(&self) -> String {
        "test-restore".into()
    }
    fn build_data_image(
        &self,
        _b: Option<&Path>,
        _o: &Path,
        _s: u64,
        _f: &[jb_core::overlay::OverlayFile],
        _p: jb_core::progress::ProgressFn,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    fn write_data_image(
        &mut self,
        _i: &Path,
        _p: jb_core::progress::ProgressFn,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    fn restore_set(
        &mut self,
    ) -> anyhow::Result<(Vec<jb_core::scenario::RestoreItem>, Vec<String>)> {
        Ok((
            vec![jb_core::scenario::RestoreItem {
                partition: "testpart".into(),
                image: "mock.img".into(),
                size: 4096,
            }],
            vec!["skipped-partition".into()],
        ))
    }
    fn write_restore(
        &mut self,
        _items: &[jb_core::scenario::RestoreItem],
        _p: jb_core::progress::ProgressFn,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    fn finish(&mut self, _p: jb_core::progress::ProgressFn) -> anyhow::Result<()> {
        Ok(())
    }
    fn wait_for_adb(&self, _: Duration) -> anyhow::Result<()> {
        Ok(())
    }
    fn report_backup(&self, _p: &Prepared) {}
}

impl Backend for FakeBackend {
    fn firmware_reader(&self) -> Option<Reader> {
        self.capture.as_ref()?;
        Some(|entry: &BackupEntry| {
            FirmwareInfo::from_backup(entry, BootSlot::A, |data| Ok(data.to_vec()))
        })
    }

    fn name(&self) -> &'static str {
        "fake"
    }
    fn present(&self) -> anyhow::Result<bool> {
        Ok(self.present)
    }
    fn connect(
        &mut self,
        _w: Option<Duration>,
        _p: jb_core::progress::ProgressFn,
    ) -> Result<Identity, ConnectError> {
        if self.fatals.get() > 0 {
            self.fatals.set(self.fatals.get() - 1);
            return Err(ConnectError::Fatal(anyhow::anyhow!(
                "wrong device mode: лоадер (330d) не отвечает"
            )));
        }
        if self.attentions.get() > 0 {
            self.attentions.set(self.attentions.get() - 1);
            return Err(ConnectError::Attention {
                notice: vec!["кажется, первое поколение".into()],
            });
        }
        Ok(self.identity.clone())
    }
    fn platform(&mut self) -> &mut dyn jb_core::scenario::Platform {
        self
    }
}

fn fake_identity() -> Identity {
    Identity {
        model: Model::Capsula,
        key: "KEY".into(),
        firstgen: false,
        caveats: vec![],
    }
}

// Only the large speaker is online, so the Mini waits until cancelled.
fn fake_for_model(model: Model) -> Box<dyn Backend> {
    Box::new(FakeBackend {
        identity: Identity {
            model,
            ..fake_identity()
        },
        present: model == Model::Capsula,
        capture: None,
        fatals: std::cell::Cell::new(0),
        attentions: std::cell::Cell::new(0),
    })
}

/// The fake that asks for the degraded-flow consent on the first
/// connect (the rockchip first-generation path).
fn firstgen_for_model(_: Model) -> Box<dyn Backend> {
    Box::new(FakeBackend {
        identity: fake_identity(),
        present: true,
        fatals: std::cell::Cell::new(0),
        attentions: std::cell::Cell::new(1),
        capture: None,
    })
}

/// The fake whose first connect fails with a Fatal (a wedged loader
/// persona — the reconnect modal path).
fn failing_for_model(_: Model) -> Box<dyn Backend> {
    Box::new(FakeBackend {
        identity: fake_identity(),
        present: true,
        fatals: std::cell::Cell::new(1),
        capture: None,
        attentions: std::cell::Cell::new(0),
    })
}

fn app() -> App {
    App::new(fake_for_model)
}

fn key(app: &mut App, key: Named) {
    app.on_key(Key::Named(key), Modifiers::default());
}

/// Drains worker events into the app until the predicate holds.
fn pump(app: &mut App, until: impl Fn(&App) -> bool) {
    for _ in 0..100 {
        if until(app) {
            return;
        }
        let ev = match app
            .session
            .as_ref()
            .expect("сессия не запущена")
            .events()
            .recv_timeout(Duration::from_secs(2))
        {
            Ok(ev) => ev,
            Err(_) => panic!("событие не пришло"),
        };
        app.on_session_event(ev);
    }
    panic!("условие не наступило");
}

#[test]
fn worker_spawns_at_the_model_commit_and_advances() {
    let mut a = app();
    assert!(a.session.is_none()); // no worker behind the menu
    a.activate(Focus::Model(0)); // commit -> spawn + Waiting
    assert!(a.session.is_some());
    assert_eq!(a.screen, Screen::Waiting);
    // device seen -> Connecting -> the preparing screen -> Main
    pump(&mut a, |a| a.screen == Screen::Preparing);
    a.activate(Focus::BackToModels);
    assert_eq!(a.screen, Screen::Preparing);
    pump(&mut a, |a| a.screen == Screen::Main);
    assert_eq!(a.identity.as_ref().unwrap().key, "KEY");
}

/// The rockchip first-generation settlement: the connect asks for the
/// degraded-flow consent — the modal over the waiting screen; Continue
/// (ModalOk) answers Proceed, the worker re-connects and lands on Main.
#[test]
fn firstgen_attention_modal_continues_to_main() {
    let mut a = App::new(firstgen_for_model);
    a.activate(Focus::Model(0));
    pump(&mut a, |a| {
        matches!(a.confirm, Some(Confirm::Firstgen { .. }))
    });
    // the modal sits over the waiting screen (the loader-mode hints)
    assert_eq!(a.screen, Screen::Waiting);
    assert_eq!(a.focus, Focus::ModalOk);
    assert!(!a.enabled(Focus::BackToModels));
    key(&mut a, Named::Enter); // ModalOk -> Proceed
    assert!(a.confirm.is_none());
    pump(&mut a, |a| a.screen == Screen::Main);
    assert_eq!(a.identity.as_ref().unwrap().key, "KEY");
}

/// Esc on the first-gen modal aborts the run: the worker dies with
/// "прервано пользователем" and the error surfaces.
#[test]
fn firstgen_attention_esc_aborts() {
    let mut a = App::new(firstgen_for_model);
    a.activate(Focus::Model(0));
    pump(&mut a, |a| {
        matches!(a.confirm, Some(Confirm::Firstgen { .. }))
    });
    key(&mut a, Named::Escape);
    assert!(a.confirm.is_none());
    pump(&mut a, |a| a.error.is_some());
    assert!(a.error.as_deref().unwrap().contains("прервано"));
}

/// A Fatal connect error (a wedged loader persona) becomes the
/// reconnect modal over the waiting screen; Continue answers Proceed,
/// the worker waits for the column and lands on Main.
#[test]
fn connect_fatal_modal_continues_to_main() {
    let mut a = App::new(failing_for_model);
    a.activate(Focus::Model(0));
    pump(&mut a, |a| {
        matches!(a.confirm, Some(Confirm::Reconnect { .. }))
    });
    // the modal sits over the waiting screen (the loader-mode hints)
    assert_eq!(a.screen, Screen::Waiting);
    assert_eq!(a.focus, Focus::ModalOk);
    let Some(Confirm::Reconnect { why, .. }) = &a.confirm else {
        unreachable!();
    };
    assert!(why.contains("wrong device mode"));
    key(&mut a, Named::Enter); // ModalOk -> Proceed
    assert!(a.confirm.is_none());
    pump(&mut a, |a| a.screen == Screen::Main);
    assert_eq!(a.identity.as_ref().unwrap().key, "KEY");
}

/// Esc on the reconnect modal aborts the run like the first-gen one.
#[test]
fn connect_fatal_esc_aborts() {
    let mut a = App::new(failing_for_model);
    a.activate(Focus::Model(0));
    pump(&mut a, |a| {
        matches!(a.confirm, Some(Confirm::Reconnect { .. }))
    });
    key(&mut a, Named::Escape);
    assert!(a.confirm.is_none());
    pump(&mut a, |a| a.error.is_some());
    assert!(a.error.as_deref().unwrap().contains("прервано"));
    // The failed session's log stays available until the user goes back.
    key(&mut a, Named::Escape);
    assert_eq!(a.screen, Screen::ModelSelect);
    assert!(a.error.is_none());
    assert!(!a.quit);
}

#[test]
fn arrows_then_enter_choose_the_model_and_seed_the_hints() {
    let mut a = app();
    key(&mut a, Named::ArrowDown); // cursor to the second row
    key(&mut a, Named::Enter); // choose -> spawn + Waiting
    assert_eq!(a.selected_model, Model::CapsulaMiniAmlogic);
    assert_eq!(a.screen, Screen::Waiting);
    assert!(a.session.is_some());
    assert_eq!(a.hints, vec![crate::hint_text(Model::CapsulaMiniAmlogic)]);
}

#[test]
fn esc_stops_waiting_and_keeps_the_previous_model_selected() {
    let mut a = app();
    a.activate(Focus::Model(1));
    a.journal
        .extend(std::iter::once("предыдущая сессия".into()));
    key(&mut a, Named::Escape);
    assert!(!a.quit);
    assert_eq!(a.screen, Screen::ModelSelect);
    assert_eq!(a.focus, Focus::Model(1));
    assert!(a.session.is_none());
    assert!(a.hints.is_empty());
    assert!(a.journal.content().is_empty());
    key(&mut a, Named::ArrowLeft);
    key(&mut a, Named::Enter);
    pump(&mut a, |a| a.screen == Screen::Main);
    assert_eq!(a.identity.unwrap().model, Model::Capsula);
}

#[test]
fn disconnect_starts_a_new_wait_without_replaying_the_command() {
    let mut a = app();
    a.activate(Focus::Model(0));
    pump(&mut a, |a| a.backup == BackupSnapshot::None);
    a.busy = Busy::Restore;
    a.settings.adbd = false;
    a.journal.extend(std::iter::once("запись журнала".into()));
    a.on_session_event(Event::Finished(Err(
        anyhow::Error::new(DeviceDisconnected).context("чтение GPT")
    )));
    assert_eq!(a.screen, Screen::Waiting);
    assert!(a.error.is_none());
    assert!(a.identity.is_none());
    assert_eq!(a.backup, BackupSnapshot::Unknown);
    assert!(a.enabled(Focus::BackToModels));
    assert!(!a.hints.is_empty());
    pump(&mut a, |a| a.backup == BackupSnapshot::None);
    assert_eq!(a.screen, Screen::Main);
    assert_eq!(a.busy, Busy::None);
    assert!(!a.settings.adbd);
    assert!(a.confirm.is_none());
    assert!(a.journal.content().text().contains("запись журнала"));
}

fn device_wait(a: &mut App, hint: &str) -> DeviceWait {
    let (tx, rx) = std::sync::mpsc::channel();
    let wait = DeviceWait::begin(hint, &|p| tx.send(p).unwrap());
    a.on_session_event(Event::Progress(rx.recv().unwrap()));
    wait
}

#[test]
fn identifying_wait_offers_only_cancel_and_resumes_on_device_found() {
    let hint = "Включите колонку, удерживая Recovery.";
    for cancel in [true, false] {
        let mut a = app();
        a.activate(Focus::Model(0));
        pump(&mut a, |a| a.screen == Screen::Preparing);
        let wait = device_wait(&mut a, hint);
        assert!(a.confirm.is_none() && a.error.is_none());
        let mut ui = simulator(&a);
        ui.find(hint).unwrap();
        assert!(ui.find("Ошибка подключения").is_err());
        assert!(ui.find("Продолжить").is_err());
        assert!(ui.find("← К выбору модели").is_err());
        ui.click("Отмена").unwrap();
        let Some(Message::Activate(focus)) = ui.into_messages().next() else {
            panic!("missing cancel action");
        };
        if cancel {
            a.activate(focus);
            assert!(wait.check().is_err());
            assert_eq!(a.screen, Screen::ModelSelect);
            assert!(a.session.is_none());
        } else {
            // The loader appeared first. A late click cannot cancel preparation.
            let (tx, rx) = std::sync::mpsc::channel();
            wait.finish(&|p| tx.send(p).unwrap()).unwrap();
            a.on_session_event(Event::Progress(rx.recv().unwrap()));
            assert_eq!(a.screen, Screen::Preparing);
            a.activate(focus);
            pump(&mut a, |a| a.screen == Screen::Main);
            assert!(a.confirm.is_none());
        }
    }
}

#[test]
fn backup_power_cycle_shows_wait_resumes_and_can_be_cancelled() {
    let mut a = app();
    a.activate(Focus::Model(0));
    pump(&mut a, |a| a.backup == BackupSnapshot::None);
    a.busy = Busy::Backup;
    a.on_session_event(Event::Progress(Progress::TransferStart {
        name: "bootloader".into(),
        bytes: 4096,
    }));
    let first = device_wait(&mut a, "Переподключите питание колонки.");
    assert!(a.progress.is_none());
    assert_eq!(a.screen, Screen::Waiting);
    assert_eq!(a.busy, Busy::Backup);
    assert!(a.enabled(Focus::BackToModels));
    let mut ui = simulator(&a);
    ui.find("Ждём подключения по USB").unwrap();
    ui.find("Переподключите питание колонки.").unwrap();
    ui.find("← К выбору модели").unwrap();
    drop(ui);

    // The device was found just before a stale Back click.
    let (tx, rx) = std::sync::mpsc::channel();
    first.finish(&|p| tx.send(p).unwrap()).unwrap();
    a.activate(Focus::BackToModels);
    a.on_session_event(Event::Progress(rx.recv().unwrap()));
    assert_eq!(a.screen, Screen::Main);
    assert_eq!(a.busy, Busy::Backup);
    assert_eq!(a.identity.as_ref().unwrap().key, "KEY");
    assert!(!a.enabled(Focus::Flash));

    let second = device_wait(&mut a, "Переподключите питание колонки.");
    key(&mut a, Named::Escape);
    assert_eq!(a.screen, Screen::ModelSelect);
    assert!(second.check().is_err());
    assert!(
        second
            .finish(&|_| panic!("cancelled wait resumed"))
            .is_err()
    );
    assert!(a.session.is_none());
}

#[test]
fn flash_sends_jailbreak_and_confirm_modal_proceeds() {
    let mut a = app();
    a.activate(Focus::Model(0)); // commit -> the worker starts
    pump(&mut a, |a| a.screen == Screen::Main);
    pump(&mut a, |a| a.backup == BackupSnapshot::None);
    // Disabled Restore and Delete are skipped.
    for _ in 0..4 {
        key(&mut a, Named::Tab);
    }
    assert_eq!(a.focus, Focus::Flash);
    a.settings.adbd = false;
    key(&mut a, Named::Enter);
    assert_eq!(a.busy, Busy::Jailbreak);
    pump(&mut a, |a| a.confirm.is_some());
    let Confirm::Write { plan, .. } = a.confirm.as_ref().unwrap() else {
        panic!("не write-модалка")
    };
    assert_eq!(plan.partition, "testpart");
    assert!(!plan.fresh);
    assert_eq!(a.focus, Focus::ModalCancel);
    key(&mut a, Named::Tab);
    key(&mut a, Named::Enter); // ModalOk -> Proceed
    assert!(a.confirm.is_none());
    let wait = device_wait(&mut a, "Переподключите питание колонки.");
    assert!(!a.enabled(Focus::BackToModels));
    key(&mut a, Named::Escape);
    assert_eq!(a.screen, Screen::Waiting);
    assert!(wait.check().is_ok());
    wait.finish(&|_| {}).unwrap();
    a.on_session_event(Event::Progress(Progress::DeviceFound));
    pump(&mut a, |a| a.busy == Busy::None);
    assert!(a.error.is_none());
    assert!(a.done);
    assert!(matches!(
        a.confirm,
        Some(Confirm::FlashSuccess {
            adb_confirmed: false
        })
    ));
    simulator(&a)
        .find("Колонка перезагружается. Проверка ADB отключена.")
        .unwrap();
    key(&mut a, Named::Escape);
    assert!(!a.quit && a.confirm.is_none());
    assert!(!a.enabled(Focus::Flash));
}

#[test]
fn success_waits_for_adb_then_offers_exit_or_journal() {
    for (label, quit) in [("К журналу", false), ("Закрыть программу", true)]
    {
        let mut a = app();
        a.activate(Focus::Model(0));
        pump(&mut a, |a| a.backup == BackupSnapshot::None);
        a.journal.extend(std::iter::once("запись журнала".into()));
        a.activate(Focus::Flash);
        pump(&mut a, |a| matches!(a.confirm, Some(Confirm::Write { .. })));
        a.activate(Focus::ModalOk);
        pump(&mut a, |a| a.busy == Busy::WaitingForAdb);
        assert!(!a.done && a.confirm.is_none());
        simulator(&a)
            .find("Ждём стабильного подключения ADB…")
            .unwrap();
        pump(&mut a, |a| a.done);
        a.poll_events(); // the trailing backup state must not steal focus
        assert_eq!(a.focus, Focus::ModalOk);
        assert!(!a.quit && !a.can_copy_log());
        assert!(matches!(
            a.confirm,
            Some(Confirm::FlashSuccess {
                adb_confirmed: true
            })
        ));
        let mut ui = simulator(&a);
        ui.find("Прошивка успешно завершена").unwrap();
        ui.click(label).unwrap();
        let Some(Message::Activate(focus)) = ui.into_messages().next() else {
            panic!("нет реакции на {label}")
        };
        a.activate(focus);
        assert_eq!(a.quit, quit);
        assert!(a.confirm.is_none() && a.done);
        assert!(!a.enabled(Focus::Flash));
        if !quit {
            assert!(a.can_copy_log());
        }
    }
}

#[test]
fn backup_and_failed_adb_check_never_offer_flash_success() {
    let mut a = app();
    a.activate(Focus::Model(0));
    pump(&mut a, |a| a.backup == BackupSnapshot::None);
    a.activate(Focus::TakeBackup);
    pump(&mut a, |a| a.busy == Busy::None);
    assert!(a.confirm.is_none() && !a.done);
    a.busy = Busy::Jailbreak;
    a.on_session_event(Event::Progress(Progress::WaitingForAdb));
    a.on_session_event(Event::Finished(Err(anyhow::anyhow!("таймаут ADB"))));
    assert!(a.confirm.is_none() && !a.done && a.error.is_some());
    assert!(!a.enabled(Focus::Flash));
}

#[test]
fn closing_is_safe_during_the_final_passive_usb_poll() {
    let mut a = app();
    a.busy = Busy::WaitingForAdb;
    a.request_quit();
    assert!(a.quit);
}

#[test]
fn confirm_abort_reaches_the_worker() {
    let mut a = app();
    a.activate(Focus::Model(0)); // commit -> the worker starts
    pump(&mut a, |a| a.screen == Screen::Main);
    a.activate(Focus::Flash);
    pump(&mut a, |a| a.confirm.is_some());
    key(&mut a, Named::Escape); // cancel -> Abort
    assert!(a.confirm.is_none());
    pump(&mut a, |a| a.busy == Busy::None);
    assert!(a.error.is_some());
}

#[test]
fn quit_is_blocked_while_busy() {
    let mut a = app();
    a.activate(Focus::Model(0)); // commit -> the worker starts
    pump(&mut a, |a| a.screen == Screen::Main);
    a.activate(Focus::Flash);
    assert_ne!(a.busy, Busy::None);
    a.on_key(Key::Character("q".into()), Modifiers::default());
    assert!(!a.quit);
    assert!(a.notice.is_some());
}

#[test]
fn ctrl_c_never_requests_quit() {
    let mut a = app();
    a.on_key(Key::Character("c".into()), Modifiers::CTRL);
    assert!(!a.quit);

    let mut a = app();
    a.activate(Focus::Model(0)); // commit -> the worker starts
    pump(&mut a, |a| a.screen == Screen::Main);
    a.activate(Focus::Flash);
    a.on_key(Key::Character("c".into()), Modifiers::CTRL);
    assert!(!a.quit);
    assert!(a.notice.is_none());
}

#[test]
fn settings_toggle_and_params() {
    let mut a = app();
    a.activate(Focus::Model(0));
    pump(&mut a, |a| a.screen == Screen::Main);
    assert!(a.settings.adbd);
    a.activate(Focus::SetAdbd);
    a.activate(Focus::SetFormat);
    assert!(!a.settings.adbd && a.settings.format_userdata && !a.settings.no_backup);
    a.activate(Focus::Flash);
    a.activate(Focus::SetNoBackup);
    pump(&mut a, |a| a.confirm.is_some());
    let Some(Confirm::Write { plan, .. }) = &a.confirm else {
        panic!()
    };
    assert!(plan.fresh && !plan.no_backup);
    assert!(!a.settings.no_backup);
}

#[test]
fn progress_events_map_to_the_line_and_log() {
    let mut a = app();
    a.on_session_event(Event::Progress(Progress::PartitionStart {
        name: "userdata".into(),
        sectors: 100,
    }));
    assert_eq!(a.progress.as_ref().unwrap().label, "userdata");
    a.on_session_event(Event::Progress(Progress::PartitionProgress {
        name: "userdata".into(),
        done: 40,
        total: 100,
    }));
    assert_eq!(a.progress.as_ref().unwrap().done, 40);
    // A step is a log record: it goes through the bridge (timestamp +
    // level prefix), never a raw pane push.
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    crate::logger::install_for_test(tx);
    a.on_session_event(Event::Progress(Progress::Step("шаг".into())));
    assert!(a.progress.is_none());
    // The global logger also receives other tests' worker messages.
    // The call above logs synchronously, so our line is already queued.
    let line = rx
        .try_iter()
        .find(|line| line.ends_with("шаг"))
        .expect("шаг не ушёл в лог");
    assert!(line.contains("INFO"), "{line}");
    assert!(
        a.journal.content().is_empty(),
        "панель наполняет только канал моста"
    );
    a.on_session_event(Event::Finished(Err(anyhow::anyhow!("ошибка чтения"))));
    assert!(
        rx.try_iter()
            .any(|line| line.contains("ERROR") && line.ends_with("ошибка чтения"))
    );
}

#[test]
fn focus_ring_cycles_and_modal_captures() {
    let mut a = app();
    assert_eq!(a.focus, Focus::Model(0));
    key(&mut a, Named::Tab);
    assert_eq!(a.focus, Focus::Model(1));
    a.on_key(Key::Named(Named::Tab), Modifiers::SHIFT);
    assert_eq!(a.focus, Focus::Model(0));
    // a modal captures the ring
    a.confirm = Some(Confirm::DeleteBackup {
        dir: "/tmp/x".into(),
    });
    a.focus = Focus::ModalOk;
    key(&mut a, Named::Tab);
    assert_eq!(a.focus, Focus::ModalCancel);
}

fn simulator(a: &App) -> iced_test::Simulator<'_, Message> {
    iced_test::Simulator::with_size(
        iced::Settings::default(),
        (760.0, 560.0),
        crate::ui::view(a),
    )
}

#[test]
fn clicking_the_photo_selects_its_model() {
    let a = app();
    for (i, model) in Model::ALL.iter().enumerate() {
        let mut ui = simulator(&a);
        let label = ui.find(model.label()).unwrap().bounds();
        ui.point_at((label.center_x(), label.y - 100.0));
        ui.simulate(iced_test::simulator::click());
        assert!(matches!(
            ui.into_messages().next(),
            Some(Message::Activate(Focus::Model(index))) if index == i
        ));
    }
}

#[test]
fn mouse_picks_model_and_can_return_while_waiting() {
    let mut a = app();
    let mut ui = simulator(&a);
    ui.click(Model::CapsulaMiniAmlogic.label()).unwrap();
    let Some(Message::Activate(focus)) = ui.into_messages().next() else {
        panic!()
    };
    a.activate(focus);
    assert_eq!(a.selected_model, Model::CapsulaMiniAmlogic);
    let mut ui = simulator(&a);
    ui.find("Ждём подключения по USB").unwrap();
    assert!(ui.find("Прошить").is_err());
    ui.click("← К выбору модели").unwrap();
    let Some(Message::Activate(back)) = ui.into_messages().next() else {
        panic!()
    };
    a.activate(Focus::Flash);
    assert_eq!(a.busy, Busy::None);
    a.activate(back);
    assert_eq!(a.screen, Screen::ModelSelect);
    assert!(a.session.is_none());
    assert!(!a.quit);
    simulator(&a).find("Выберите колонку").unwrap();
}

#[test]
fn modal_blocks_clicks_and_close_cannot_interrupt_the_worker() {
    let mut a = app();
    a.activate(Focus::Model(0));
    pump(&mut a, |a| a.backup == BackupSnapshot::None);
    let mut ui = simulator(&a);
    ui.click("Прошить").unwrap();
    let Some(Message::Activate(focus)) = ui.into_messages().next() else {
        panic!()
    };
    a.activate(focus);
    pump(&mut a, |a| a.confirm.is_some());
    a.request_quit();
    assert!(!a.quit);
    assert!(a.confirm.is_some());
    let mut ui = simulator(&a);
    ui.click("Снять бэкап").unwrap();
    assert!(ui.into_messages().next().is_none());
    let mut ui = simulator(&a);
    ui.click("Отмена").unwrap();
    let Some(Message::Activate(focus)) = ui.into_messages().next() else {
        panic!()
    };
    assert_eq!(focus, Focus::ModalCancel);
    a.activate(focus);
    pump(&mut a, |a| a.busy == Busy::None);
    assert!(!a.done);
}

#[test]
fn delete_is_confirmed_and_cannot_be_triggered_by_enter_twice() {
    let mut a = app();
    a.activate(Focus::Model(0));
    pump(&mut a, |a| a.backup == BackupSnapshot::None);
    let dir = std::env::temp_dir().join(format!("jb-gui-delete-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    a.backup = BackupSnapshot::Verified { dir: dir.clone() };
    a.activate(Focus::DeleteBackup);
    key(&mut a, Named::Enter);
    assert!(dir.exists());
    a.activate(Focus::DeleteBackup);
    a.activate(Focus::ModalOk);
    assert!(!dir.exists());
    assert_eq!(a.backup, BackupSnapshot::None);
}

#[test]
fn incomplete_backup_allows_retry_and_disables_restore_and_delete() {
    let mut a = app();
    a.activate(Focus::Model(0));
    pump(&mut a, |a| a.backup == BackupSnapshot::None);
    for resumable in [false, true] {
        a.busy = Busy::Backup;
        a.on_session_event(Event::Finished(Err(anyhow::anyhow!(
            "bootloader: чтение прервано"
        ))));
        a.on_session_event(Event::BackupState(
            jb_core::scenario::BackupState::Incomplete { resumable },
        ));
        assert!(a.notice.is_none());
        assert!(a.backup.dir().is_none());
        assert!(a.enabled(Focus::TakeBackup));
        assert!(!a.enabled(Focus::Restore));
        assert!(!a.enabled(Focus::DeleteBackup));
        let mut ui = simulator(&a);
        ui.find("Бэкап не создан.").unwrap();
        assert!(ui.find("Бэкап с ограничениями").is_err());
        ui.click("Восстановить").unwrap();
        ui.click("Снять бэкап").unwrap();
        assert!(matches!(
            ui.into_messages().next(),
            Some(Message::Activate(Focus::TakeBackup))
        ));
    }
}

#[test]
fn restore_shows_skipped_partitions_and_disables_actions_after_reboot() {
    let mut a = app();
    a.activate(Focus::Model(0));
    pump(&mut a, |a| a.backup == BackupSnapshot::None);
    a.on_session_event(Event::BackupState(
        jb_core::scenario::BackupState::Unusable {
            dir: "mock".into(),
            why: vec!["partial".into()],
        },
    ));
    assert!(!a.enabled(Focus::TakeBackup));
    a.activate(Focus::Restore);
    pump(&mut a, |a| a.confirm.is_some());
    let Some(Confirm::Write { plan, .. }) = &a.confirm else {
        panic!()
    };
    assert!(plan.restore && plan.mode.contains("skipped-partition"));
    assert_eq!(a.focus, Focus::ModalCancel);
    a.activate(Focus::ModalOk);
    pump(&mut a, |a| a.busy == Busy::None);
    assert!(a.done);
    assert!(a.confirm.is_none());
    assert!(!a.enabled(Focus::Flash));
    assert!(!a.enabled(Focus::DeleteBackup));
}

#[test]
fn journal_can_be_selected_by_mouse_and_copied_after_the_session() {
    use iced::mouse::{Button, Event as Mouse};
    use iced_test::futures::futures::{StreamExt, executor::block_on};
    use iced_test::{runtime, selector};

    let mut a = app();
    a.screen = Screen::Waiting;
    let mut ui = simulator(&a);
    ui.click("Копировать всё").unwrap();
    assert!(ui.into_messages().next().is_none());

    a.journal
        .extend(["подключено".into(), "проверка".into()].into_iter());
    let mut ui = simulator(&a);
    let bounds = ui
        .find(selector::id(crate::ui::JOURNAL_ID))
        .unwrap()
        .visible_bounds()
        .unwrap();
    ui.point_at((bounds.x + 1.0, bounds.y + 3.0));
    ui.simulate([iced::Event::Mouse(Mouse::ButtonPressed(Button::Left))]);
    let position = iced::Point::new(bounds.center_x(), bounds.y + 3.0);
    ui.point_at(position);
    ui.simulate([
        iced::Event::Mouse(Mouse::CursorMoved { position }),
        iced::Event::Mouse(Mouse::ButtonReleased(Button::Left)),
    ]);
    for message in ui.into_messages() {
        let Message::Journal(action) = message else {
            panic!()
        };
        a.journal.interact(action);
    }
    assert_eq!(a.journal.content().selection().unwrap(), "подключено");
    let mut ui = simulator(&a);
    ui.click("Копировать всё").unwrap();
    assert!(matches!(ui.into_messages().next(), Some(Message::CopyLog)));
    let mut effects = runtime::task::into_stream(a.journal.copy_all()).unwrap();
    let Some(runtime::Action::Clipboard(runtime::clipboard::Action::Write { contents, .. })) =
        block_on(effects.next())
    else {
        panic!("ожидалась запись в буфер обмена");
    };
    assert_eq!(contents, "подключено\nпроверка");
    simulator(&a).find("Скопировано").unwrap();
}

#[test]
fn journal_clipboard_shortcuts_support_russian_layout() {
    use iced::advanced::{Clipboard, clipboard::Kind, renderer::Headless, widget::operation};
    use iced::keyboard::{
        Event as KeyEvent,
        key::{Code, Physical},
    };
    use iced_test::{futures::futures::executor::block_on, runtime::UserInterface};
    #[derive(Default)]
    struct Capture(String);
    impl Clipboard for Capture {
        fn read(&self, _: Kind) -> Option<String> {
            panic!("read-only")
        }
        fn write(&mut self, kind: Kind, contents: String) {
            assert_eq!(kind, Kind::Standard);
            self.0 = contents;
        }
    }
    let mut a = app();
    a.screen = Screen::Waiting;
    a.journal
        .extend(["начало".into(), "конец".into()].into_iter());
    a.journal
        .interact(iced::widget::text_editor::Action::SelectLine);
    let mut renderer = block_on(<iced::Renderer as Headless>::new(
        iced::Font::default(),
        16.0.into(),
        None,
    ))
    .unwrap();
    let mut clipboard = Capture::default();
    let mut messages = vec![];
    let mut cache = Default::default();
    for (i, modifier) in [Modifiers::COMMAND, Modifiers::CTRL]
        .into_iter()
        .enumerate()
    {
        let shortcut = |text: &str, code| {
            let mut k = iced_test::simulator::press_key(Key::Character(text.into()), None);
            if let iced::Event::Keyboard(KeyEvent::KeyPressed {
                modifiers,
                physical_key,
                ..
            }) = &mut k
            {
                *modifiers = modifier;
                *physical_key = Physical::Code(code);
            }
            k
        };
        let mut ui = UserInterface::build(
            crate::ui::view(&a),
            (760., 560.).into(),
            cache,
            &mut renderer,
        );
        if i == 0 {
            ui.operate(
                &renderer,
                &mut operation::focusable::focus(crate::ui::JOURNAL_ID.into()),
            );
        }
        let (_, status) = ui.update(
            &[shortcut("с", Code::KeyC), shortcut("ф", Code::KeyA)],
            iced::mouse::Cursor::Unavailable,
            &mut renderer,
            &mut clipboard,
            &mut messages,
        );
        assert!(status.iter().all(|s| *s == iced::event::Status::Captured));
        assert_eq!(clipboard.0, "начало");
        assert!(matches!(
            messages.as_slice(),
            [Message::Journal(
                iced::widget::text_editor::Action::SelectAll
            )]
        ));
        messages.clear();
        clipboard.0.clear();
        cache = ui.into_cache();
        a.progress = Some(ActiveProgress {
            label: "чтение".into(),
            done: 1,
            total: 10,
        });
        a.journal.extend(std::iter::once("обновление".into()));
    }
}

const FIRMWARE_SERIAL: &str = "0123456789ABCDEF";

// For session/UI tests use the devinfo payload itself as the fake system
// image. The catalog and its checksum pass are real, USB is never touched.
fn publish_capture(dir: &Path, model: Model, version: &str) {
    let path = dir.join("06_system_a.img");
    let platform = match model {
        Model::Capsula => "Capsule-15",
        Model::CapsulaMiniAmlogic => "Capsula-mini-6",
    };
    let data = format!("\x7fELF\0{platform}\0PLATFORM=%s\n\0{version}\0FW_VERSION=%s\n\0");
    std::fs::write(&path, &data).unwrap();
    let manifest = BackupManifest {
        format: backup_catalog::FORMAT,
        model,
        key: FIRMWARE_SERIAL.into(),
        created_utc: "2026-01-01T00:00:00Z".into(),
        tool_version: "test".into(),
        status: backup_catalog::Status::Complete,
        notes: vec![],
        images: vec![ImageEntry {
            partition: "system_a".into(),
            file: "06_system_a.img".into(),
            size: data.len() as u64,
            complete: true,
            sha256: jb_core::backup_store::file_sha256(&path).unwrap(),
        }],
        extras: vec![],
    };
    backup_catalog::publish(dir, manifest).unwrap();
}

fn with_firmware(model: Model, version: &'static str, existing: bool) -> Box<dyn Backend> {
    let dir = tempfile::tempdir().unwrap();
    if existing {
        publish_capture(dir.path(), model, version);
    }
    Box::new(FakeBackend {
        identity: Identity {
            model,
            key: FIRMWARE_SERIAL.into(),
            ..fake_identity()
        },
        present: true,
        fatals: std::cell::Cell::new(0),
        attentions: std::cell::Cell::new(0),
        capture: Some((dir, version)),
    })
}

#[test]
fn speaker_details_share_the_title_row_at_minimum_window_size() {
    for (index, platform) in ["Capsule-15", "Capsula-mini-6"].into_iter().enumerate() {
        let mut a = App::new(|model| with_firmware(model, "44.90", true));
        a.activate(Focus::Model(index));
        pump(&mut a, |a| a.backup.dir().is_some() && a.busy == Busy::None);
        let mut ui = simulator(&a);
        let title = ui.find(Model::ALL[index].label()).unwrap().bounds();
        let mut end = title.x + title.width;
        for label in [FIRMWARE_SERIAL, platform, "44.90", "Подключено"] {
            let field = ui.find(label).unwrap().bounds();
            assert!(field.x > end, "{label} overlaps its neighbour");
            assert!((field.center_y() - title.center_y()).abs() < 1.0, "{label}");
            assert!(field.height <= title.height, "{label} wraps");
            end = field.x + field.width;
        }
        let backup = ui.find("Бэкап колонки").unwrap().bounds();
        let slot = ui.find("Слот A").unwrap().bounds();
        assert!((backup.center_y() - slot.center_y()).abs() < 1.0);
    }
}

#[test]
fn existing_firmware_shows_in_dashboard_and_alert_has_no_write_action() {
    let mut a = App::new(|model| with_firmware(model, "28.7-prod", true));
    a.activate(Focus::Model(0));
    pump(&mut a, |a| a.backup.dir().is_some() && a.busy == Busy::None);
    let mut ui = simulator(&a);
    ui.find("28.7-prod").unwrap();
    ui.click("Прошить").unwrap();
    let Some(Message::Activate(focus)) = ui.into_messages().next() else {
        panic!()
    };
    a.activate(focus);
    assert_eq!(a.busy, Busy::None);
    assert!(matches!(
        a.confirm,
        Some(Confirm::Firmware(FirmwareError::Incompatible(_)))
    ));
    let mut ui = simulator(&a);
    ui.find("Необходимо обновить прошивку").unwrap();
    assert!(ui.find("Записать").is_err());
    ui.click("Понятно").unwrap();
    let Some(Message::Activate(focus)) = ui.into_messages().next() else {
        panic!()
    };
    a.activate(focus);
    assert!(!a.done && a.confirm.is_none() && !a.quit);
    assert_eq!(a.focus, Focus::Flash);
    a.activate(Focus::SetNoBackup);
    a.activate(Focus::Flash);
    assert!(matches!(a.confirm, Some(Confirm::Firmware(_))));
    key(&mut a, Named::Escape);
    assert!(!a.quit && a.confirm.is_none());
    a.activate(Focus::DeleteBackup);
    a.activate(Focus::ModalOk);
    assert!(a.session().firmware().is_none());
}

#[test]
fn firmware_after_manual_backup_allows_supported_flash() {
    let mut a = App::new(|model| with_firmware(model, "44.90", false));
    a.activate(Focus::Model(0));
    pump(&mut a, |a| a.backup == BackupSnapshot::None);
    assert!(a.session().firmware().is_none());
    a.activate(Focus::TakeBackup);
    pump(&mut a, |a| a.backup.dir().is_some() && a.busy == Busy::None);
    assert_eq!(a.session().firmware().unwrap().fw_version, "44.90");
    a.activate(Focus::Flash);
    pump(&mut a, |a| a.confirm.is_some());
    assert!(matches!(a.confirm, Some(Confirm::Write { .. })));
    key(&mut a, Named::Escape);
    pump(&mut a, |a| a.busy == Busy::None);
    // Even a replacement with the same path and timestamp must be rechecked.
    publish_capture(a.backup.dir().unwrap(), a.selected_model, "45.0");
    a.activate(Focus::Flash);
    pump(&mut a, |a| a.confirm.is_some());
    assert!(matches!(
        a.confirm,
        Some(Confirm::Firmware(FirmwareError::Incompatible(_)))
    ));
    assert_eq!(a.session().firmware().unwrap().fw_version, "45.0");
}

#[test]
fn firmware_from_automatic_backup_stops_flash_before_confirmation() {
    let mut a = App::new(|model| with_firmware(model, "32.7.2-prod", false));
    a.activate(Focus::Model(0));
    pump(&mut a, |a| a.backup == BackupSnapshot::None);
    a.activate(Focus::Flash);
    pump(&mut a, |a| a.confirm.is_some());
    assert!(matches!(
        a.confirm,
        Some(Confirm::Firmware(FirmwareError::Incompatible(_)))
    ));
    assert_eq!(a.session().firmware().unwrap().fw_version, "32.7.2-prod");
    key(&mut a, Named::Enter);
    assert!(!a.done && a.confirm.is_none() && !a.quit);
    assert_eq!(a.busy, Busy::None);
}

#[test]
fn unknown_firmware_preserves_backup_and_blocks_flash() {
    let mut a = App::new(|model| with_firmware(model, "invalid", false));
    a.activate(Focus::Model(0));
    pump(&mut a, |a| a.backup == BackupSnapshot::None);
    a.activate(Focus::TakeBackup);
    pump(&mut a, |a| a.backup.dir().is_some() && a.busy == Busy::None);
    assert!(a.session().firmware().is_none());
    simulator(&a)
        .find("Версия прошивки в бэкапе неизвестна.")
        .unwrap();
    assert!(a.enabled(Focus::Restore) && a.error.is_none());
    a.activate(Focus::Flash);
    pump(&mut a, |a| a.confirm.is_some());
    assert!(matches!(
        a.confirm,
        Some(Confirm::Firmware(FirmwareError::Unknown))
    ));
}

#[test]
fn corrupt_backup_never_populates_session_firmware() {
    let mut a = App::new(|model| {
        let mut backend = with_firmware(model, "44.90", true);
        let jb_core::scenario::BackupState::Verified { dir } = backend.platform().backup_state()
        else {
            panic!()
        };
        std::fs::write(dir.join("06_system_a.img"), b"broken").unwrap();
        backend
    });
    a.activate(Focus::Model(0));
    pump(&mut a, |a| a.error.is_some());
    assert!(a.session().firmware().is_none());
    assert!(a.error.as_deref().unwrap().contains("SHA256"));
}
