//! Screen between "a device is on the bus" and "connected": the worker
//! is bringing the column up (a loader download into RAM, driver
//! installs — potentially tens of seconds). No controls: the live
//! bring-up log is the content; Esc leaves the tool (nothing is being
//! written yet).

use super::{log_pane, panel_title};
use crate::app::App;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};

pub(super) fn render(f: &mut Frame, app: &mut App) {
    let [head, log] = Layout::vertical([Constraint::Length(5), Constraint::Min(3)]).areas(f.area());

    let title = panel_title(&format!(
        "Подготавливаем колонку: {}",
        app.selected_model.label()
    ));
    let text = vec![
        Line::from(vec![
            Span::styled(
                "Колонка найдена",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" — поднимаю рабочий режим"),
        ]),
        Line::from("загрузчик, драйверы — это может занять до полминуты"),
    ];
    f.render_widget(
        Paragraph::new(text)
            .block(Block::default().borders(Borders::ALL).title(title))
            .wrap(Wrap { trim: false }),
        head,
    );
    log_pane(f, app, log);
}
