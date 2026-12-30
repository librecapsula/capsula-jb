//! Iced views. The session, not the widgets, drives screen changes.
mod colors;
mod dashboard;
mod modal;
mod speaker;

use crate::app::{App, Busy, Focus, LogCopy, Message, Screen};
use colors::*;
use iced::widget::{
    button, checkbox, column, container, image, opaque, row, scrollable, space, stack, text,
    text_editor,
};
use iced::{Center, Element, Fill, Font, Theme, border, font, window};
use jb_core::format::humansize;
use jb_core::model::Model;
use speaker::speaker;
use std::sync::LazyLock;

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

const LOGO_SIZE: u32 = 34;
// Downsample once at 2x so the fine strokes survive Tiny Skia's bilinear filtering.
static ICON: LazyLock<::image::RgbaImage> = LazyLock::new(|| {
    ::image::load_from_memory(include_bytes!("../../../../resources/icon/capsula-jb.png"))
        .expect("embedded app icon")
        .thumbnail(LOGO_SIZE * 2, LOGO_SIZE * 2)
        .into_rgba8()
});

pub fn window_icon() -> anyhow::Result<window::Icon> {
    Ok(window::icon::from_rgba(
        ICON.to_vec(),
        ICON.width(),
        ICON.height(),
    )?)
}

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
    } else if let Some(draft) = &app.advanced {
        stack![base, opaque(modal::settings(app, draft))].into()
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
    static LOGO: LazyLock<image::Handle> =
        LazyLock::new(|| image::Handle::from_rgba(ICON.width(), ICON.height(), ICON.to_vec()));
    let current = match app.screen {
        Screen::ModelSelect => 1,
        Screen::Waiting | Screen::Preparing => 2,
        Screen::Main => 3,
    };
    let mut bar = row![
        image(&*LOGO).width(LOGO_SIZE).height(LOGO_SIZE),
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
    let mut body = column![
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
    if app.journal.has_report() {
        body = body.push(copy_button(app, LogCopy::Report, "Отчёт для GitHub"));
    }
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
                text(format!(
                    "{} / {} · {percent:.0}%",
                    humansize(p.done),
                    humansize(p.total)
                ))
                .size(14),
            ]
            .align_y(Center)
            .spacing(12),
        );
    }
    // Keep the journal at a stable index so progress changes don't drop its focus.
    let body = column![body, log_pane(app)].spacing(14).max_width(1080);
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
        if app.waiting_to_reconnect() && app.identity.is_some() {
            let (hint, tone) = if app.writing() {
                (
                    "Запись уже началась. Не закрывайте программу. Подключите ту же колонку для продолжения.",
                    WARNING,
                )
            } else {
                (
                    "После подключения той же колонки операция продолжится. Ожидание можно отменить.",
                    MUTED,
                )
            };
            instructions = instructions.push(text(hint).size(15).style(tone.text()));
        }
    } else {
        instructions = instructions.push(
            text("Колонка найдена. Подготовка загрузчика и драйверов может занять до 30 секунд.")
                .size(16),
        );
    }
    let mut device = column![
        speaker(app.selected_model, 124),
        text(app.selected_model.label()).size(15).font(BOLD),
    ]
    .spacing(8)
    .width(200)
    .align_x(Center);
    if waiting && app.enabled(Focus::BackToModels) {
        let label = if app.waiting_to_reconnect() {
            "Отмена"
        } else {
            "← К выбору модели"
        };
        device = device.push(action(app, Focus::BackToModels, label, BLUE));
    }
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

pub const JOURNAL_ID: &str = "journal";
pub const SSID_ID: &str = "wifi-ssid";
pub const PASSWORD_ID: &str = "wifi-password";

fn journal_binding(key: text_editor::KeyPress) -> Option<text_editor::Binding<Message>> {
    use iced::keyboard::{Key, key::Named};
    use text_editor::{Binding, Status};

    // Select all also works before the first click in the journal.
    if key.modifiers.command() || key.modifiers.control() {
        match key.key.to_latin(key.physical_key) {
            Some('a') => return Some(Binding::SelectAll),
            Some('c') if matches!(key.status, Status::Focused { .. }) => {
                return Some(Binding::Copy);
            }
            _ => {}
        }
    }
    match key.key {
        Key::Named(Named::Tab) => return Some(Binding::Unfocus),
        // The scrollable gives its editor an unbounded page height.
        Key::Named(Named::PageUp | Named::PageDown) => return None,
        _ => {}
    }
    match Binding::from_key_press(key)? {
        binding @ (Binding::Move(_) | Binding::Select(_) | Binding::Unfocus) => Some(binding),
        // Consume edits without reading the clipboard or triggering a dashboard action.
        _ => Some(Binding::Sequence(Vec::new())),
    }
}

fn copy_button(app: &App, kind: LogCopy, label: &'static str) -> View<'static> {
    let copied = app.journal.recently_copied() == Some(kind);
    button(
        text(if copied {
            "Скопировано"
        } else {
            label
        })
        .size(13)
        .font(BOLD),
    )
    .padding([4, 10])
    .style(move |theme, state| {
        let tone = if copied { SUCCESS } else { BLUE };
        let (background, foreground) = match state {
            button::Status::Disabled => (BACKGROUND, MUTED),
            button::Status::Hovered | button::Status::Pressed => (tone, ON_ACCENT),
            button::Status::Active => (SURFACE, tone),
        };
        button::Style {
            background: Some(background.get(theme).into()),
            text_color: foreground.get(theme),
            border: border::rounded(8),
            ..Default::default()
        }
    })
    .on_press_maybe(app.can_copy(kind).then_some(Message::CopyLog(kind)))
    .into()
}

fn log_pane(app: &App) -> View<'_> {
    let lines: View<'_> = if app.journal.content().is_empty() {
        text("Здесь появятся сообщения о подключении и ходе операции.")
            .font(Font::MONOSPACE)
            .size(13)
            .style(LOG_TEXT.text())
            .into()
    } else {
        let mut editor = text_editor(app.journal.content())
            .id(JOURNAL_ID)
            .font(Font::MONOSPACE)
            .size(13)
            .padding(0)
            .key_binding(journal_binding)
            .style(|theme, _| text_editor::Style {
                background: LOG_BACKGROUND.get(theme).into(),
                border: Default::default(),
                placeholder: MUTED.get(theme),
                value: LOG_TEXT.get(theme),
                selection: BLUE.get(theme).scale_alpha(0.3),
            });
        if app.can_copy(LogCopy::Full) {
            editor = editor.on_action(Message::Journal);
        }
        scrollable(editor)
            .anchor_bottom()
            .spacing(6)
            .height(Fill)
            .into()
    };
    container(
        column![
            row![
                text("Журнал").font(BOLD).size(15),
                text("UTC").size(12).style(MUTED.text()),
                space::horizontal(),
                copy_button(app, LogCopy::Full, "Копировать всё"),
                copy_button(app, LogCopy::Report, "Отчёт для GitHub"),
            ]
            .spacing(10)
            .align_y(Center),
            lines,
        ]
        .spacing(8),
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

fn option(app: &App, focus: Focus, label: &'static str, checked: bool) -> View<'static> {
    let enabled = app.enabled(focus);
    let selected = enabled && app.focus == focus;
    checkbox(checked)
        .label(label)
        .size(19)
        .spacing(10)
        .text_size(15)
        .on_toggle_maybe(enabled.then_some(move |_| Message::Activate(focus)))
        .style(move |theme, state| {
            let mut style = checkbox::primary(theme, state);
            if selected {
                style.border = style.border.color(INK.get(theme)).width(2);
            }
            style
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
                _ if matches!(focus, Focus::ModalOk | Focus::Flash | Focus::SaveSettings) => {
                    (color, on_accent)
                }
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
