//! A read-only editor. Only incoming records may change its text.
use iced::widget::text_editor::{Action, Content, Cursor, Edit, Motion, Position};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const LOG_CAP: usize = 2000;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LogCopy {
    Full,
    Report,
}

#[derive(Default)]
pub struct Journal {
    content: Content,
    /// Only the editor rolls over. Keep the session in memory until the next model choice.
    history: String,
    /// One record may span several editor lines.
    record_lines: VecDeque<usize>,
    /// Iced's cursor alone doesn't distinguish double and triple clicks.
    selection_mode: Option<Action>,
    pub(super) report: jb_core::report::Report,
    copied_at: Option<(LogCopy, Instant)>,
}

impl Journal {
    pub(super) fn full_log(&self) -> &str {
        &self.history
    }

    pub fn has_report(&self) -> bool {
        !self.report.is_empty()
    }

    pub fn content(&self) -> &Content {
        &self.content
    }

    pub fn copied(&mut self, kind: LogCopy) {
        self.copied_at = Some((kind, Instant::now()));
    }

    pub fn recently_copied(&self) -> Option<LogCopy> {
        self.copied_at
            .filter(|(_, t)| t.elapsed() < Duration::from_secs(2))
            .map(|(kind, _)| kind)
    }

    pub fn interact(&mut self, action: Action) {
        match action {
            Action::Edit(_) => return,
            Action::SelectWord | Action::SelectLine => self.selection_mode = Some(action.clone()),
            Action::Scroll { .. } => {}
            _ => self.selection_mode = None,
        }
        self.content.perform(action);
    }

    pub fn extend(&mut self, records: impl Iterator<Item = String>) {
        let mut batch = String::new();
        let mut trim = 0;
        for record in records {
            if !self.record_lines.is_empty() {
                batch.push('\n');
            }
            batch.push_str(&record);
            self.record_lines.push_back(record.split('\n').count());
            if self.record_lines.len() > LOG_CAP {
                trim += self.record_lines.pop_front().unwrap();
            }
        }
        if batch.is_empty() {
            return;
        }
        self.history.push_str(&batch);

        // Append once per tick, without replacing the user's selection.
        let mut cursor = self.content.cursor();
        self.content.perform(Action::Move(Motion::DocumentEnd));
        self.content
            .perform(Action::Edit(Edit::Paste(batch.into())));
        if trim > 0 {
            self.content.move_to(Cursor {
                position: Position { line: 0, column: 0 },
                selection: Some(Position {
                    line: trim,
                    column: 0,
                }),
            });
            self.content.perform(Action::Edit(Edit::Delete));
            if cursor.position.line < trim || cursor.selection.is_some_and(|p| p.line < trim) {
                self.selection_mode = None;
                return;
            }
            cursor.position.line -= trim;
            if let Some(anchor) = &mut cursor.selection {
                anchor.line -= trim;
            }
        }
        self.content.move_to(cursor);
        if let Some(action) = &self.selection_mode {
            self.content.perform(action.clone());
        }
    }
}

#[test]
fn journal_trims_whole_records_even_when_a_message_spans_multiple_lines() {
    let mut log = Journal::default();
    log.extend((0..=LOG_CAP).map(|id| format!("строка {id}\nпродолжение")));
    let text = log.content().text();
    assert!(text.starts_with("строка 1\n"));
    assert!(text.ends_with(&format!("строка {LOG_CAP}\nпродолжение")));
    let report = log
        .report
        .text_with_log(jb_core::model::Model::Capsula, "GUI", log.full_log());
    let (_, history) = report.split_once("\n\nЖурнал сеанса\n").unwrap();
    assert!(history.starts_with("строка 0\nпродолжение\nстрока 1\n"));
    assert_eq!(history.lines().count(), 2 * (LOG_CAP + 1));
    assert_eq!(history, log.full_log());
}
