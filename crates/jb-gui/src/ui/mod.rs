//! Iced views. The session, not the widgets, drives screen changes.
mod colors;
mod dashboard;
mod modal;

use crate::app::{App, Busy, Focus, Message, Screen};
use colors::*;
use iced::widget::{button, column, container, opaque, row, scrollable, space, stack, svg, text};
use iced::{Center, Element, Fill, Font, Theme, border, font};
use jb_core::model::Model;

type View<'a> = Element<'a, Message>;

// Pick a native bold family for headings. The embedded Fira Sans
// regular is available for body text even on a minimal Linux desktop.
const BOLD: Font = Font {
    weight: font::Weight::Bold,
    ..if cfg!(target_os = "macos") {
        Font::with_name("Helvetica Neue")
    } else if cfg!(windows) {
        Font::with_name("Segoe UI")
    } else {
        Font::DEFAULT
    }
};

pub fn view(app: &App) -> View<'_> {
    let content = match app.screen {
        Screen::ModelSelect => picker(app),
        _ => iced::widget::responsive(move |size| session(app, size.height)).into(),
    };
    let base = container(column![header(app), content])
        .width(Fill)
        .height(Fill)
        .style(|theme| container::Style {
            background: Some(BACKGROUND.get(theme).into()),
            text_color: Some(INK.get(theme)),
            ..Default::default()
        });

    if let Some(prompt) = &app.confirm {
        stack![base, opaque(modal::view(app, prompt))].into()
    } else {
        base.into()
    }
}

fn panel(theme: &Theme) -> container::Style {
    container::Style {
        background: Some(SURFACE.get(theme).into()),
        text_color: Some(INK.get(theme)),
        border: border::rounded(16).color(LINE.get(theme)).width(1),
        ..Default::default()
    }
}

fn header(app: &App) -> View<'static> {
    let current = match app.screen {
        Screen::ModelSelect => 1,
        Screen::Waiting | Screen::Preparing => 2,
        Screen::Main => 3,
    };
    let mut bar = row![
        svg(svg::Handle::from_memory(
            include_bytes!("../../assets/logo.svg").as_slice()
        ))
        .width(34)
        .height(34),
        text("Capsula JB").size(20).font(BOLD),
        text(concat!("v", env!("CARGO_PKG_VERSION")))
            .size(13)
            .style(MUTED.text()),
        space::horizontal(),
    ]
    .spacing(10)
    .align_y(Center);
    for (number, name) in [(1, "Модель"), (2, "Подключение"), (3, "Управление")]
    {
        let active = number == current;
        let marker = container(text(number.to_string()).size(13))
            .center(24)
            .style(move |theme| container::Style {
                background: Some((if active { BLUE } else { BACKGROUND }).get(theme).into()),
                text_color: Some((if active { ON_ACCENT } else { MUTED }).get(theme)),
                border: border::rounded(12),
                ..Default::default()
            });
        if number > 1 {
            bar = bar.push(
                container(space().width(24).height(1))
                    .style(|theme| container::background(LINE.get(theme))),
            );
        }
        bar = bar.push(marker).push(
            text(name)
                .size(14)
                .style((if active { BLUE } else { MUTED }).text()),
        );
    }
    container(container(bar).max_width(1080))
        .center_x(Fill)
        .padding([17, 30])
        .style(|theme| container::background(SURFACE.get(theme)))
        .into()
}

fn speaker(model: Model, height: u32) -> View<'static> {
    let bytes: &[u8] = match model {
        Model::Capsula => include_bytes!("../../assets/capsula.svg"),
        Model::CapsulaMiniAmlogic => include_bytes!("../../assets/mini.svg"),
    };
    svg(svg::Handle::from_memory(bytes))
        .height(height)
        .width(Fill)
        .into()
}

fn picker(app: &App) -> View<'static> {
    let mut cards = row![].spacing(20);
    for (i, &model) in Model::ALL.iter().enumerate() {
        let focus = Focus::Model(i);
        let selected = app.focus == focus;
        let label = row![
            text(model.label()).font(BOLD).size(19),
            space::horizontal(),
            text("→").size(23).style(BLUE.text()),
        ]
        .align_y(Center)
        .spacing(8);
        let card = button(column![speaker(model, 184), label].spacing(24))
            .width(Fill)
            .padding(24)
            .style(move |theme, status| {
                let hover = matches!(status, button::Status::Hovered | button::Status::Pressed);
                button::Style {
                    background: Some((if hover { TINT } else { SURFACE }).get(theme).into()),
                    text_color: INK.get(theme),
                    border: border::rounded(20)
                        .color((if selected || hover { BLUE } else { LINE }).get(theme))
                        .width(if selected { 2 } else { 1 }),
                    ..Default::default()
                }
            })
            .on_press(Message::Activate(focus));
        cards = cards.push(card);
    }
    let heading = column![
        text("Выберите колонку").font(BOLD).size(34),
        text("Покажем, как подключить её к компьютеру по USB.")
            .style(MUTED.text())
            .size(16),
    ]
    .spacing(8)
    .align_x(Center);
    let shortcuts = row![
        text("←  →   Выбор модели"),
        text("Enter   Продолжить"),
        text("Esc   Выйти"),
    ]
    .spacing(30);
    let body = column![
        heading,
        cards,
        container(shortcuts).style(|theme| container::Style {
            text_color: Some(MUTED.get(theme)),
            ..Default::default()
        })
    ]
    .align_x(Center)
    .spacing(30)
    .max_width(720);
    container(body).center(Fill).padding([16, 32]).into()
}

fn session(app: &App, height: f32) -> View<'_> {
    let content = match app.screen {
        Screen::Main => dashboard::view(app),
        _ => connection(app),
    };
    // Keep progress and the log visible even with long backend notices.
    let mut details = column![].spacing(10);
    if let Some(error) = &app.error {
        details = details.push(text(error).style(DANGER.text()));
    }
    if let Some(notice) = &app.notice {
        details = details.push(
            text(notice).style(
                (if app.busy == Busy::None {
                    SUCCESS
                } else {
                    WARNING
                })
                .text(),
            ),
        );
    }
    let reserve = if app.progress.is_some() { 196.0 } else { 162.0 };
    let mut body = column![
        container(scrollable(details.push(content)).spacing(6)).max_height(height - reserve)
    ]
    .spacing(14);
    if let Some(p) = &app.progress {
        let percent = 100.0 * p.done.min(p.total) as f32 / p.total.max(1) as f32;
        body = body.push(
            row![
                text(&p.label).size(14),
                iced::widget::progress_bar(0.0..=100.0, percent)
                    .length(Fill)
                    .girth(8),
                text(format!("{percent:.0}%")).size(14),
            ]
            .align_y(Center)
            .spacing(12),
        );
    }
    body = body.push(log_pane(app)).max_width(1080);
    container(body)
        .center_x(Fill)
        .height(Fill)
        .padding([20, 32])
        .into()
}

fn connection(app: &App) -> View<'_> {
    let waiting = app.screen == Screen::Waiting;
    let title = if app.session.is_none() {
        "Подключение прервано"
    } else if waiting {
        "Ждём подключения по USB"
    } else {
        "Подготавливаем колонку"
    };
    let mut instructions = column![text(title).font(BOLD).size(23)].spacing(10);
    if waiting {
        for line in app
            .hints
            .iter()
            .flat_map(|hint| hint.lines())
            .filter(|s| !s.is_empty())
        {
            instructions = instructions.push(text(line).size(15));
        }
    } else {
        instructions = instructions.push(
            text("Колонка найдена. Подготовка загрузчика и драйверов может занять до 30 секунд.")
                .size(16),
        );
    }
    let device = column![
        speaker(app.selected_model, 124),
        text(app.selected_model.label()).size(15).font(BOLD),
    ]
    .spacing(8)
    .width(200)
    .align_x(Center);
    container(
        row![device, instructions.width(Fill)]
            .align_y(Center)
            .spacing(24),
    )
    .style(panel)
    .width(Fill)
    .padding(24)
    .into()
}

fn log_pane(app: &App) -> View<'_> {
    let output = if app.logs.is_empty() {
        "Здесь появятся сообщения о подключении и ходе операции."
    } else {
        app.logs.trim_end()
    };
    let lines = scrollable(
        text(output)
            .font(Font::MONOSPACE)
            .size(13)
            .style(LOG_TEXT.text())
            .width(Fill),
    )
    .anchor_bottom()
    .spacing(6)
    .height(Fill);
    container(
        column![
            row![
                text("Журнал").font(BOLD).size(15),
                space::horizontal(),
                text("UTC").size(12)
            ]
            .align_y(Center),
            lines,
        ]
        .spacing(12),
    )
    .width(Fill)
    .height(Fill)
    .padding(18)
    .style(|theme| container::Style {
        background: Some(LOG_BACKGROUND.get(theme).into()),
        text_color: Some(INK.get(theme)),
        border: border::rounded(16),
        ..Default::default()
    })
    .into()
}

fn action(app: &App, focus: Focus, label: &'static str, tone: Tone) -> View<'static> {
    let selected = app.focus == focus;
    button(text(label).size(15).font(BOLD).center().width(Fill))
        .on_press_maybe(app.enabled(focus).then_some(Message::Activate(focus)))
        .padding([11, 12])
        .style(move |theme, state| {
            let color = tone.get(theme);
            let on_accent = ON_ACCENT.get(theme);
            let (background, foreground) = match state {
                button::Status::Disabled => (BACKGROUND.get(theme), MUTED.get(theme)),
                button::Status::Hovered | button::Status::Pressed => {
                    (color.scale_alpha(0.90), on_accent)
                }
                _ if focus == Focus::ModalOk || focus == Focus::Flash => (color, on_accent),
                _ => (color.scale_alpha(0.08), color),
            };
            let border = if selected && state != button::Status::Disabled {
                border::rounded(10).color(INK.get(theme)).width(2)
            } else {
                border::rounded(10)
            };
            button::Style {
                background: Some(background.into()),
                text_color: foreground,
                border,
                ..Default::default()
            }
        })
        .into()
}
