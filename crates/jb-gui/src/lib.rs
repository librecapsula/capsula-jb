//! Iced desktop UI. The binary provides the backend factory. Only
//! selecting a speaker starts a session or touches the USB bus.

mod app;
mod logger;
mod ui;

use app::{App, Focus, Message, Screen};
use iced::advanced::widget;
use iced::widget::{operation, text_editor};
use iced::{Size, Subscription, Task, keyboard, time, window};
use jb_core::backend::Backend;
use jb_core::model::Model;
use std::sync::mpsc;
use std::time::Duration;

pub fn run(for_model: fn(Model) -> Box<dyn Backend>) -> anyhow::Result<()> {
    let icon = ui::window_icon()?;
    let (tx, rx) = mpsc::channel();
    logger::install(tx);
    let result = iced::application(
        move || {
            let settings_dir = std::env::home_dir()
                .filter(|home| home.is_absolute())
                .map(|home| home.join(".capsula-jb"));
            App::new(for_model, settings_dir)
        },
        move |app: &mut App, message| {
            // The logger outlives sessions. Discard pending records from a
            // cancelled wait before starting another model's worker.
            let selecting = app.screen == Screen::ModelSelect;
            if selecting {
                rx.try_iter().for_each(drop);
            } else if matches!(message, Message::Activate(_) | Message::Key(..)) {
                // A preview or clipboard action may arrive between two ticks.
                app.journal.extend(rx.try_iter());
            }
            let previous = app.focus;
            let saving = matches!(message, Message::Activate(Focus::SaveSettings));
            match message {
                Message::Tick => {
                    app.poll_events();
                    app.journal.extend(rx.try_iter());
                }
                Message::Journal(action) => {
                    if app.can_read_journal() {
                        let select_all = action == text_editor::Action::SelectAll;
                        app.journal.interact(action);
                        if select_all {
                            return operation::focus(ui::JOURNAL_ID);
                        }
                    }
                }
                Message::Activate(focus) => app.activate(focus),
                Message::EditWifi(field, value) => {
                    app.edit_wifi(field, value);
                    return Task::none();
                }
                Message::Key(key, modifiers) => app.on_key(key, modifiers),
                Message::Close => app.request_quit(),
            }
            if !selecting && app.screen == Screen::ModelSelect {
                // Capture the cancellation record before discarding late messages.
                app.journal.extend(rx.try_iter());
            }
            if app.quit {
                return iced::exit();
            }
            if let Some(content) = app.clipboard.take() {
                return iced::clipboard::write(content);
            }
            if app.advanced.is_some() && (previous != app.focus || saving) {
                // Synchronize the dashboard's Tab order with native text editing.
                return match app.focus {
                    Focus::WifiSsid => operation::focus(ui::SSID_ID),
                    Focus::WifiPassword => operation::focus(ui::PASSWORD_ID),
                    _ => widget::operate(widget::operation::focusable::unfocus()),
                };
            }
            Task::none()
        },
        ui::view,
    )
    // Leave the theme unset so Iced follows the OS, including live changes.
    .title("Capsula JB")
    .default_font(iced::Font::with_name("Fira Sans"))
    .window(window::Settings {
        size: Size::new(920.0, 680.0),
        min_size: Some(Size::new(760.0, 560.0)),
        position: window::Position::Centered,
        icon: Some(icon),
        // All close requests must go through the same busy guard as Esc.
        exit_on_close_request: false,
        ..Default::default()
    })
    .subscription(subscription)
    .run();
    logger::detach();
    result.map_err(|e| anyhow::anyhow!("{e}"))
}

fn subscription(app: &App) -> Subscription<Message> {
    let keys = iced::event::listen_with(|event, status, _| match event {
        iced::Event::Keyboard(keyboard::Event::KeyPressed {
            key,
            modifiers,
            repeat: false,
            ..
        }) if status == iced::event::Status::Ignored => Some(Message::Key(key, modifiers)),
        // Text inputs consume Escape when they release focus.
        iced::Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Escape),
            repeat: false,
            ..
        }) => Some(Message::Activate(Focus::CancelSettings)),
        _ => None,
    });
    let close = window::close_requests().map(|_| Message::Close);
    // Session and logger are std channels. Don't wake the UI behind
    // the model picker or block the window loop on recv().
    let tick = if app.session.is_some() || app.journal.recently_copied().is_some() {
        time::every(Duration::from_millis(50)).map(|_| Message::Tick)
    } else {
        Subscription::none()
    };
    Subscription::batch([keys, close, tick])
}

fn hint_text(model: Model) -> String {
    jb_core::config::Config::embedded()
        .connect_text(model)
        .to_owned()
}
