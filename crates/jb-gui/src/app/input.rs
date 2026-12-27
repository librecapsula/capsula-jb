//! Keyboard focus and Iced controls share action guards. A stale
//! click cannot make a second request or bypass a confirmation.

use super::{App, BackupSnapshot, Busy, Confirm, Screen};
use iced::keyboard::{Key, Modifiers, key::Named};
use jb_core::model::Model;
use jb_core::session::{Command, Decision, Session};

#[derive(Debug, Clone)]
pub enum Message {
    Tick,
    Activate(Focus),
    Key(Key, Modifiers),
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Model(usize),
    TakeBackup,
    Restore,
    DeleteBackup,
    SetAdbd,
    SetFormat,
    SetNoBackup,
    Flash,
    ModalOk,
    ModalCancel,
}

impl App {
    pub fn enabled(&self, focus: Focus) -> bool {
        if self.confirm.is_some() {
            return matches!(focus, Focus::ModalOk | Focus::ModalCancel);
        }
        if let Focus::Model(i) = focus {
            return self.screen == Screen::ModelSelect && i < Model::ALL.len();
        }
        if self.screen != Screen::Main
            || self.session.is_none()
            || self.busy != Busy::None
            || self.done
        {
            return false;
        }
        match focus {
            Focus::TakeBackup => matches!(self.backup, BackupSnapshot::None),
            // Even a partial capture may contain intact partitions.
            Focus::Restore | Focus::DeleteBackup => self.backup.dir().is_some(),
            Focus::SetAdbd | Focus::SetFormat | Focus::SetNoBackup | Focus::Flash => true,
            _ => false,
        }
    }

    fn move_focus(&mut self, backwards: bool) {
        let mut ring: Vec<_> = if self.confirm.is_some() {
            vec![Focus::ModalCancel, Focus::ModalOk]
        } else if self.screen == Screen::ModelSelect {
            (0..Model::ALL.len()).map(Focus::Model).collect()
        } else {
            vec![
                Focus::TakeBackup,
                Focus::Restore,
                Focus::DeleteBackup,
                Focus::SetAdbd,
                Focus::SetFormat,
                Focus::SetNoBackup,
                Focus::Flash,
            ]
        };
        ring.retain(|f| self.enabled(*f));
        if backwards {
            ring.reverse();
        }
        if let Some(first) = ring.first() {
            self.focus = ring
                .iter()
                .position(|f| *f == self.focus)
                .and_then(|i| ring.get(i + 1))
                .copied()
                .unwrap_or(*first);
        }
    }

    pub fn on_key(&mut self, key: Key, modifiers: Modifiers) {
        match key.as_ref() {
            Key::Named(Named::Tab) => self.move_focus(modifiers.shift()),
            Key::Named(Named::ArrowUp | Named::ArrowLeft) => self.move_focus(true),
            Key::Named(Named::ArrowDown | Named::ArrowRight) => self.move_focus(false),
            Key::Named(Named::Enter | Named::Space) => self.activate(self.focus),
            Key::Named(Named::Escape) | Key::Character("n") if self.confirm.is_some() => {
                self.activate(Focus::ModalCancel)
            }
            Key::Character("y") if self.confirm.is_some() => self.activate(Focus::ModalOk),
            Key::Named(Named::Escape) | Key::Character("q" | "Q") => self.request_quit(),
            Key::Character("c") if modifiers.control() => self.request_quit(),
            _ => {}
        }
    }

    pub fn request_quit(&mut self) {
        if self.busy != Busy::None {
            self.notice = Some("Идёт операция. Дождитесь завершения перед выходом.".into());
            return;
        }
        if let Some(confirm) = self.confirm.take() {
            confirm.reply(Decision::Abort);
        }
        self.quit = true;
    }

    pub fn activate(&mut self, focus: Focus) {
        if !self.enabled(focus) {
            return;
        }
        self.focus = focus;
        match focus {
            Focus::Model(i) => {
                self.selected_model = Model::ALL[i];
                self.session = Some(Session::spawn(
                    vec![(self.for_model)(self.selected_model)],
                    None,
                ));
                self.screen = Screen::Waiting;
                self.hints = vec![crate::hint_text(self.selected_model)];
            }
            Focus::SetAdbd => self.settings.adbd = !self.settings.adbd,
            Focus::SetFormat => self.settings.format_userdata = !self.settings.format_userdata,
            Focus::SetNoBackup => self.settings.no_backup = !self.settings.no_backup,
            Focus::TakeBackup => self.start(Busy::Backup, Command::Backup),
            Focus::Restore => self.start(Busy::Restore, Command::Restore),
            Focus::Flash => self.start(Busy::Jailbreak, Command::Jailbreak(self.settings)),
            Focus::DeleteBackup => {
                if let Some(dir) = self.backup.dir() {
                    self.confirm = Some(Confirm::DeleteBackup {
                        dir: dir.to_owned(),
                    });
                    self.focus = Focus::ModalCancel;
                }
            }
            Focus::ModalCancel => self.answer(Decision::Abort),
            Focus::ModalOk => self.answer(Decision::Proceed),
        }
    }

    fn answer(&mut self, decision: Decision) {
        let Some(prompt) = self.confirm.take() else {
            return;
        };
        let Confirm::DeleteBackup { dir } = prompt else {
            prompt.reply(decision);
            return;
        };
        self.focus = Focus::DeleteBackup;
        if decision == Decision::Abort {
            return;
        }
        self.error = None;
        self.notice = None;
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => {
                self.backup = BackupSnapshot::None;
                self.notice = Some(format!("Бэкап удалён. {}", dir.display()));
                self.focus = Focus::TakeBackup;
            }
            Err(e) => self.error = Some(format!("Не удалось удалить бэкап. {e}")),
        }
    }

    fn start(&mut self, busy: Busy, command: Command) {
        self.busy = busy;
        self.notice = None;
        self.error = None;
        self.session().command(command);
    }
}
