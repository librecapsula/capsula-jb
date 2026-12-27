//! Iced desktop UI. The binary provides the backend factory. Only
//! selecting a speaker starts a session or touches the USB bus.

mod app;
mod logger;
mod ui;

use app::{App, Message};
use iced::{Size, Subscription, Task, keyboard, time, window};
use jb_core::backend::Backend;
use jb_core::model::Model;
use std::sync::mpsc;
use std::time::Duration;

pub fn run(for_model: fn(Model) -> Box<dyn Backend>) -> anyhow::Result<()> {
    let (tx, rx) = mpsc::channel();
    logger::install(tx);
    let result = iced::application(
        move || App::new(for_model),
        move |app: &mut App, message| {
            match message {
                Message::Tick => {
                    app.poll_events();
                    app.extend_logs(rx.try_iter());
                }
                Message::Activate(focus) => app.activate(focus),
                Message::Key(key, modifiers) => app.on_key(key, modifiers),
                Message::Close => app.request_quit(),
            }
            if app.quit { iced::exit() } else { Task::none() }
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
    let keys = keyboard::listen().filter_map(|event| match event {
        keyboard::Event::KeyPressed {
            key,
            modifiers,
            repeat: false,
            ..
        } => Some(Message::Key(key, modifiers)),
        _ => None,
    });
    let close = window::close_requests().map(|_| Message::Close);
    // Session and logger are std channels. Don't wake the UI behind
    // the model picker or block the window loop on recv().
    let tick = if app.session.is_some() {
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
