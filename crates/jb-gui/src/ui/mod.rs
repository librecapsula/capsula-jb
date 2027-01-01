//! Iced views. The session, not the widgets, drives screen changes.
mod colors;
mod connection;
mod dashboard;
mod icons;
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
    let content = iced::widget::responsive(move |size| match app.screen {
        Screen::ModelSelect => connection::picker(app, size.width),
        _ => session(app, size.height),
    });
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
    } else if let Some(report) = &app.report_preview {
        stack![base, opaque(report_dialog(app, report))].into()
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
        image(&*LOGO).width(32).height(32),
        text("Capsula JB").size(19).font(BOLD),
        space::horizontal(),
    ]
    .spacing(11)
    .align_y(Center);
    for (number, name) in [(1, "Модель"), (2, "Подключение"), (3, "Управление")]
    {
        if number > 1 {
            bar = bar.push(text("›").size(18).style(MUTED.text()));
        }
        let label = text(name).size(14);
        bar = bar.push(if number == current {
            label.font(BOLD).style(BLUE.text())
        } else {
            label.style(MUTED.text())
        });
    }
    column![
        container(container(bar).max_width(1080))
            .center_x(Fill)
            .padding([15, 32])
            .style(|theme| container::background(SURFACE.get(theme))),
        divider(),
    ]
    .into()
}

fn divider() -> View<'static> {
    container(space().height(1).width(Fill))
        .style(|theme| container::background(LINE.get(theme)))
        .into()
}

fn session(app: &App, height: f32) -> View<'_> {
    let compact = height < 560.0;
    let mut content = column![].spacing(10);
    if let Some(error) = &app.error
        && !matches!(&app.backup, Some(jb_core::scenario::BackupState::Invalid { reason, .. })
            if reason == error && app.backup_error() && !app.details && app.screen == Screen::Main && app.recovery.is_none())
    {
        content = content.push(text(error).size(15).style(DANGER.text()));
    }
    if let Some(notice) = &app.notice {
        content = content.push(
            text(notice)
                .size(15)
                .style((if app.busy == Busy::None { INK } else { WARNING }).text()),
        );
    }
    content = content.push(match app.screen {
        Screen::Main => dashboard::view(app, compact),
        _ => connection::connection(app),
    });

    // The device / backup card can scroll independently of the current
    // transfer, warnings and diagnostics on shorter displays.
    let mut footer = column![].spacing(6);
    let mut reserved = 0.0;
    if app.writing() && app.busy != Busy::WaitingForAdb && app.screen != Screen::Waiting {
        footer = footer.push(
            text(match app.selected_model {
                Model::Capsula => "Не отключайте питание и USB-кабель",
                Model::CapsulaMiniAmlogic | Model::PrestigioSmartvoice => {
                    "Не отключайте USB-кабель"
                }
            })
            .font(BOLD)
            .size(14)
            .style(WARNING.text()),
        );
        reserved += 25.0;
    }
    if let Some(p) = &app.progress {
        let percent = 100.0 * p.done.min(p.total) as f32 / p.total.max(1) as f32;
        footer = footer.push(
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
        reserved += 25.0;
    }
    let mut tools = row![
        link(
            app,
            Focus::Journal,
            if app.log_open {
                "▾  Журнал"
            } else {
                "▸  Журнал"
            },
            MUTED
        ),
        space::horizontal()
    ]
    .spacing(8)
    .align_y(Center);
    if app.log_open {
        tools = tools.push(copy_button(app, LogCopy::Full, "Копировать всё"));
    }
    footer = footer.push(tools.push(copy_button(app, LogCopy::Report, "Отчёт для GitHub")));
    if app.log_open {
        let log_height = (height * 0.33).clamp(125.0, 360.0);
        footer = footer.push(log_pane(app, log_height));
        reserved += log_height + 6.0;
    }
    let top = if compact { 16.0 } else { 28.0 };
    let available = (height - top - 58.0 - reserved).max(130.0);
    let body = column![
        container(scrollable(content).spacing(5)).max_height(available),
        footer,
    ]
    .spacing(8)
    .width(Fill)
    .max_width(708);
    container(body)
        .center_x(Fill)
        .height(Fill)
        .padding(iced::Padding::from([0, 24]).top(top))
        .into()
}

fn firmware_update<'a>(current: &str, target: &str) -> iced::widget::Text<'a> {
    text(format!("Прошивка будет обновлена с {current} до {target}")).font(BOLD)
}

fn limited_update<'a>(platform: &str, target: &str) -> iced::widget::Text<'a> {
    text(format!(
        "Установлю прошивку {target} для {platform} в оба слота. Текущая версия неизвестна."
    ))
    .font(BOLD)
}

fn settings_summary(settings: &jb_core::scenario::Params) -> String {
    let adb = if settings.adbd {
        "ADB по USB и Wi-Fi без пароля"
    } else {
        "Без установки ADB"
    };
    let voice = if settings.disable_voice_agent {
        "Помощник и самопроверка после обновления отключены"
    } else {
        "Помощник включён"
    };
    let wifi = if settings.wifi.is_some() {
        " · Сеть Wi-Fi выбрана"
    } else {
        ""
    };
    format!("{adb} · {voice}{wifi}")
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
    match kind {
        LogCopy::Report => link(app, Focus::Report, label, MUTED),
        LogCopy::Full if app.journal.recently_copied() == Some(kind) => {
            link(app, Focus::CopyFull, "Скопировано", SUCCESS)
        }
        LogCopy::Full => link(app, Focus::CopyFull, label, BLUE),
    }
}

fn report_dialog<'a>(app: &App, preview: &'a str) -> View<'a> {
    let label = if app.journal.recently_copied() == Some(LogCopy::Report) {
        "Скопировано"
    } else {
        "Скопировать отчёт"
    };
    let card = column![
        text("Отчёт для GitHub").size(23).font(BOLD),
        text("В отчёт входит весь журнал сеанса. Перед публикацией проверьте, не остались ли в нём личные данные. Программа ничего не отправляет.")
            .size(14)
            .style(MUTED.text()),
        container(scrollable(text(preview).font(Font::MONOSPACE).size(13)).spacing(8))
            .height(Fill)
            .width(Fill)
            .padding(14)
            .style(|theme| container::Style {
                background: Some(LOG_BACKGROUND.get(theme).into()),
                border: border::rounded(10),
                ..Default::default()
            }),
        row![
            action(app, Focus::ModalCancel, "Назад", MUTED),
            action(app, Focus::CopyReport, label, BLUE),
        ]
        .spacing(12)
    ]
    .spacing(14);
    container(
        container(card)
            .padding(24)
            .max_width(700)
            .max_height(500)
            .style(panel),
    )
    .center(Fill)
    .padding(24)
    .style(|_| container::background(iced::Color::BLACK.scale_alpha(0.4)))
    .into()
}

fn log_pane(app: &App, height: f32) -> View<'_> {
    let lines: View<'_> = if app.journal.content().is_empty() {
        text("В журнале пока нет записей.")
            .size(14)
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
        if app.can_read_journal() {
            editor = editor.on_action(Message::Journal);
        }
        scrollable(editor)
            .anchor_bottom()
            .spacing(6)
            .height(Fill)
            .into()
    };
    container(lines)
        .width(Fill)
        .height(height)
        .padding(14)
        .style(|theme| container::Style {
            background: Some(LOG_BACKGROUND.get(theme).into()),
            text_color: Some(INK.get(theme)),
            border: border::rounded(12),
            ..Default::default()
        })
        .into()
}

fn link(app: &App, focus: Focus, label: &'static str, tone: Tone) -> View<'static> {
    let selected = app.focus == focus;
    button(text(label).size(14).font(BOLD))
        .on_press_maybe(app.enabled(focus).then_some(Message::Activate(focus)))
        .padding([7, 9])
        .style(move |theme, state| {
            let color = tone.get(theme);
            let active = matches!(state, button::Status::Hovered | button::Status::Pressed);
            button::Style {
                text_color: if state == button::Status::Disabled {
                    MUTED.get(theme)
                } else {
                    color
                },
                background: active.then(|| color.scale_alpha(0.08).into()),
                border: border::rounded(8).color(color).width(
                    if selected && state != button::Status::Disabled {
                        1.5
                    } else {
                        0.0
                    },
                ),
                ..Default::default()
            }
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
                _ if matches!(
                    focus,
                    Focus::ModalOk
                        | Focus::Flash
                        | Focus::SaveSettings
                        | Focus::CopyReport
                        | Focus::Details
                ) =>
                {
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
