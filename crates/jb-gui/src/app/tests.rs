//! Exercise the safety guards at the UI boundary with session events only.

use super::*;
use iced::keyboard::{Key, Modifiers, key::Named};
use jb_core::firmware::{BootSlot, FirmwareInfo};
use jb_core::ota::Update;
use jb_core::session::Decision;
use std::sync::mpsc::{Receiver, channel};

fn pending_write(update: Option<Update>) -> (App, Receiver<Decision>) {
    let mut app = App::new(|_| panic!("unexpected session"));
    app.on_session_event(Event::DeviceConnected {
        identity: Identity {
            model: Model::Capsula,
            key: "TEST".into(),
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
            restore: false,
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

    let mut app = App::new(|_| panic!("unexpected session"));
    app.show_prompt(Confirm::DeleteBackup {
        dir: PathBuf::new(),
    });
    assert_eq!(app.focus, Focus::ModalCancel);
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
    app.request_quit();
    assert!(app.quit);
}
