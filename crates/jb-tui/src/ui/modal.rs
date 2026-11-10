//! The modal overlay: a write confirmation (with the plan), a
//! first-generation notice (a single Continue button), a connect-error
//! notice (Continue = re-wait for the column) or a delete confirmation.
//! The rest of the screen is dimmed behind a dark veil so the modal is
//! the single focal point.

use super::{button, centered_rect};
use crate::app::{App, Confirm, Focus};
use jb_core::format::humansize;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};

/// What the modal shows: its title, accent color, body, the OK button
/// label, and whether the cancel button exists (the first-gen and
/// connect-error notices are Continue-only — Esc aborts the run
/// instead). Owned: the renderer mutates `app` (the button hit-rects)
/// while drawing the body.
type Modal = (&'static str, Color, Text<'static>, &'static str, bool);

/// The accent of a modal — its border and title chip: red for an error
/// or a dangerous write, yellow for a consent/warning.
fn accent(confirm: &Confirm) -> Color {
    match confirm {
        Confirm::Write { .. } | Confirm::Reconnect { .. } => Color::Red,
        Confirm::Firstgen { .. } | Confirm::DeleteBackup { .. } => Color::Yellow,
    }
}

fn modal(app: &App) -> Option<Modal> {
    let accent = accent(app.confirm.as_ref()?);
    match app.confirm.as_ref() {
        Some(Confirm::Write { plan, .. }) => {
            let verb = if plan.restore {
                "восстановление"
            } else {
                "запись"
            };
            Some((
                " Подтверждение ",
                accent,
                Text::from(vec![
                    Line::from(vec![
                        Span::styled(format!("{verb} "), Style::default().fg(Color::Red)),
                        Span::styled(
                            plan.partition.to_string(),
                            Style::default().add_modifier(Modifier::BOLD),
                        ),
                        Span::raw(format!(" ({})", humansize(plan.size))),
                    ]),
                    Line::from(format!("{}.", plan.mode)),
                    String::new().into(),
                    Line::from("Ничего не записано — отказ безопасен."),
                ]),
                if plan.restore {
                    "Восстановить"
                } else {
                    "Записать"
                },
                false,
            ))
        }
        Some(Confirm::Firstgen { notice, .. }) => Some((
            " Первое поколение ",
            accent,
            Text::from(
                notice
                    .iter()
                    .map(|l| Line::from(l.clone()))
                    .collect::<Vec<_>>(),
            ),
            "Продолжить",
            true,
        )),
        Some(Confirm::Reconnect { why, .. }) => Some((
            " Ошибка подключения ",
            accent,
            Text::from(vec![
                Line::from("Не удалось подключиться:"),
                Line::styled(why.clone(), Style::default().fg(Color::Red)),
                String::new().into(),
                Line::from(
                    "Переподключите колонку (выключите и включите, при необходимости \
                     войдите в режим загрузки) и нажмите «Продолжить».",
                ),
            ]),
            "Продолжить",
            true,
        )),
        Some(Confirm::DeleteBackup { dir }) => Some((
            " Подтверждение ",
            accent,
            Text::from(vec![
                Line::from("Удалить бэкап этой колонки?"),
                Line::from(dir.display().to_string()),
                String::new().into(),
                Line::from("Его можно будет снять заново."),
            ]),
            "Удалить",
            false,
        )),
        None => None,
    }
}

pub(super) fn render(f: &mut Frame, app: &mut App) {
    let Some((title, accent, text, ok_label, single_button)) = modal(app) else {
        return;
    };
    // The veil: fill the whole screen with a dark background, dimming
    // the page behind; the modal's own rect is then Clear-ed back to
    // the terminal default, so it pops out of the dimmed content.
    f.render_widget(
        Block::default().style(Style::default().bg(Color::Black)),
        f.area(),
    );
    let area = centered_rect(f.area(), 64, 14);
    f.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Thick)
        .border_style(Style::default().fg(accent))
        .title(Span::styled(
            title,
            Style::default()
                .fg(Color::Black)
                .bg(accent)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let [text_area, buttons] =
        Layout::vertical([Constraint::Min(3), Constraint::Length(1)]).areas(inner);
    f.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }), text_area);

    if single_button {
        button(f, app, buttons, Focus::ModalOk, ok_label, true);
    } else {
        let [ok_area, cancel_area] =
            Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
                .areas(buttons);
        button(f, app, ok_area, Focus::ModalOk, ok_label, true);
        button(
            f,
            app,
            cancel_area,
            Focus::ModalCancel,
            "Отмена (Esc)",
            true,
        );
    }
}
