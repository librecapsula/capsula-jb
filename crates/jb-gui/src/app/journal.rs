//! A read-only editor. Only incoming records may change its text.
use iced::widget::text_editor::{Action, Content, Cursor, Edit, Motion, Position};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

const LOG_CAP: usize = 2000;

#[derive(Default)]
pub struct Journal {
    content: Content,
    /// One record may span several editor lines.
    record_lines: VecDeque<usize>,
    /// Iced's cursor alone doesn't distinguish double and triple clicks.
    selection_mode: Option<Action>,
    copied_at: Option<Instant>,
}

impl Journal {
    pub fn content(&self) -> &Content {
        &self.content
    }

    pub fn copy_all(&mut self) -> iced::Task<super::Message> {
        self.copied_at = Some(Instant::now());
        iced::clipboard::write(self.content.text())
    }

    pub fn recently_copied(&self) -> bool {
        self.copied_at
            .is_some_and(|t| t.elapsed() < Duration::from_secs(2))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_keeps_the_last_records_including_multiline_messages() {
        let mut log = Journal::default();
        log.extend((0..LOG_CAP).map(|id| format!("строка {id}\nпродолжение")));
        log.interact(Action::Move(Motion::DocumentEnd));
        log.interact(Action::SelectLine);
        log.extend(std::iter::once(format!("строка {LOG_CAP}\nпоследняя")));
        let text = log.content().text();
        assert!(text.starts_with("строка 1\n"));
        assert!(text.ends_with(&format!("строка {LOG_CAP}\nпоследняя")));
        assert_eq!(log.content().selection().unwrap(), "продолжение");
    }

    #[test]
    fn updates_preserve_selection_and_ignore_edits() {
        let mut log = Journal::default();
        log.extend(["подключено".into(), "проверка".into()].into_iter());
        log.interact(Action::SelectAll);
        log.interact(Action::Edit(Edit::Delete));
        log.interact(Action::Edit(Edit::Paste("вставка".to_owned().into())));
        log.extend(std::iter::once("готово".into()));
        assert_eq!(log.content().selection().unwrap(), "подключено\nпроверка");
        assert_eq!(log.content().text(), "подключено\nпроверка\nготово");
    }
}
