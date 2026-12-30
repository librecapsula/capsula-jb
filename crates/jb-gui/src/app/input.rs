//! Keyboard focus and Iced controls share action guards. A stale
//! click cannot make a second request or bypass a confirmation.

use super::{AdbStatus, AdvancedSettings, App, Busy, Confirm, Screen};
use iced::keyboard::{Key, Modifiers, key::Named};
use iced::widget::text_editor;
use jb_core::model::Model;
use jb_core::scenario::BackupState;
use jb_core::session::{Command, Decision, Session};

#[derive(Clone)]
pub enum Message {
    Tick,
    Activate(Focus),
    EditWifi(Focus, String),
    Journal(text_editor::Action),
    CopyLog,
    Key(Key, Modifiers),
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Model(usize),
    BackToModels,
    TakeBackup,
    Restore,
    RestoreStock,
    DeleteBackup,
    SetFormat,
    SetNoBackup,
    Advanced,
    SetAdbd,
    SetVoiceAgent,
    SetWifi,
    WifiSsid,
    WifiPassword,
    SaveSettings,
    CancelSettings,
    Flash,
    CopyIp,
    ModalOk,
    ModalCancel,
}

impl App {
    pub fn can_copy_log(&self) -> bool {
        self.confirm.is_none() && self.advanced.is_none() && !self.journal.content().is_empty()
    }

    pub fn enabled(&self, focus: Focus) -> bool {
        if focus == Focus::CopyIp {
            return matches!(
                self.confirm,
                Some(Confirm::FlashSuccess {
                    adb: Some(AdbStatus::Connected(_)),
                    ..
                })
            );
        }
        if matches!(self.confirm, Some(Confirm::Firmware(_))) {
            return focus == Focus::ModalOk;
        }
        if matches!(self.confirm, Some(Confirm::WaitingForAdb { .. })) {
            return focus == Focus::ModalCancel;
        }
        if self.confirm.is_some() {
            return matches!(focus, Focus::ModalOk | Focus::ModalCancel);
        }
        if let Some(draft) = &self.advanced {
            return match focus {
                Focus::SetAdbd
                | Focus::SetVoiceAgent
                | Focus::SetWifi
                | Focus::SaveSettings
                | Focus::CancelSettings => true,
                Focus::WifiSsid | Focus::WifiPassword => draft.wifi,
                _ => false,
            };
        }
        if let Focus::Model(i) = focus {
            return self.screen == Screen::ModelSelect && i < Model::ALL.len();
        }
        if focus == Focus::BackToModels {
            return self.screen == Screen::Waiting
                && !self.write_confirmed
                && (self.busy == Busy::None || self.reconnect.is_some());
        }
        if self.screen != Screen::Main
            || (self.session.is_none() && !self.needs_reconnect)
            || self.pending.is_some()
        {
            return false;
        }
        if self.recovery.is_some() {
            return self.busy == Busy::None
                && (focus == Focus::RestoreStock
                    || (focus == Focus::Restore
                        && self.recovery_backup_version.is_some()
                        && matches!(self.backup, Some(BackupState::Complete { .. }))));
        }
        // Settings are local. Only device and backup actions have to
        // wait for the initial read and checksum verification.
        if matches!(
            focus,
            Focus::Advanced | Focus::SetFormat | Focus::SetNoBackup
        ) {
            return matches!(
                self.busy,
                Busy::None | Busy::InspectDevice | Busy::InspectBackup
            );
        }
        if self.busy != Busy::None {
            return false;
        }
        match focus {
            Focus::TakeBackup => matches!(
                self.backup,
                Some(BackupState::None | BackupState::Incomplete { .. })
            ),
            // Only published backups can be restored or deleted.
            Focus::Restore | Focus::DeleteBackup => self.backup_dir().is_some(),
            Focus::Flash => true,
            _ => false,
        }
    }

    fn move_focus(&mut self, backwards: bool) {
        let mut ring: Vec<_> = if self.confirm.is_some() {
            vec![Focus::CopyIp, Focus::ModalCancel, Focus::ModalOk]
        } else if self.advanced.is_some() {
            vec![
                Focus::SetAdbd,
                Focus::SetVoiceAgent,
                Focus::SetWifi,
                Focus::WifiSsid,
                Focus::WifiPassword,
                Focus::CancelSettings,
                Focus::SaveSettings,
            ]
        } else if self.screen == Screen::ModelSelect {
            (0..Model::ALL.len()).map(Focus::Model).collect()
        } else if self.screen == Screen::Waiting {
            vec![Focus::BackToModels]
        } else {
            vec![
                Focus::TakeBackup,
                Focus::Restore,
                Focus::RestoreStock,
                Focus::DeleteBackup,
                Focus::SetFormat,
                Focus::SetNoBackup,
                Focus::Advanced,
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
            Key::Named(Named::Escape) if self.advanced.is_some() => {
                self.activate(Focus::CancelSettings)
            }
            // Text entered in the dialog must never trigger shortcuts.
            Key::Character(_) if self.advanced.is_some() => {}
            Key::Named(Named::Tab) => self.move_focus(modifiers.shift()),
            Key::Named(Named::ArrowUp | Named::ArrowLeft) => self.move_focus(true),
            Key::Named(Named::ArrowDown | Named::ArrowRight) => self.move_focus(false),
            Key::Named(Named::Enter | Named::Space) => self.activate(self.focus),
            Key::Named(Named::Escape) | Key::Character("n")
                if matches!(self.confirm, Some(Confirm::Firmware(_))) =>
            {
                self.activate(Focus::ModalOk)
            }
            Key::Named(Named::Escape) | Key::Character("n") if self.confirm.is_some() => {
                self.activate(Focus::ModalCancel)
            }
            Key::Character("y") if self.confirm.is_some() => self.activate(Focus::ModalOk),
            Key::Named(Named::Escape) if self.screen == Screen::Waiting => {
                self.activate(Focus::BackToModels)
            }
            Key::Named(Named::Escape) | Key::Character("q" | "Q") => self.request_quit(),
            _ => {}
        }
    }

    pub fn request_quit(&mut self) {
        if !matches!(self.busy, Busy::None | Busy::WaitingForAdb(_)) {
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
        if self.needs_reconnect
            && matches!(focus, Focus::TakeBackup | Focus::Restore | Focus::Flash)
        {
            let Some(identity) = self.identity.take() else {
                return;
            };
            self.notice = Some(format!(
                "Подключите колонку с серийным номером {}. После проверки операция продолжится автоматически.",
                identity.serial
            ));
            self.error = None;
            self.pending = Some((identity, focus));
            self.wait_for_device();
            return;
        }
        match focus {
            Focus::Model(i) => {
                self.selected_model = Model::ALL[i];
                self.wait_for_device();
            }
            Focus::BackToModels => {
                let cancelled = match &self.reconnect {
                    Some(wait) => wait.cancel(),
                    None => self.session.as_ref().is_none_or(Session::cancel_wait),
                };
                if !cancelled {
                    // Connecting may be queued between the last tick and this click.
                    self.poll_events();
                    return;
                }
                if self.session.is_some() {
                    // Dropping the session below also drops its final event.
                    log::info!(target: super::SESSION, "Ожидание подключения отменено пользователем.");
                }
                let selected = Model::ALL
                    .iter()
                    .position(|&m| m == self.selected_model)
                    .unwrap();
                *self = Self {
                    selected_model: self.selected_model,
                    focus: Focus::Model(selected),
                    ..Self::new(self.for_model, self.settings_dir.clone())
                };
            }
            Focus::Advanced => {
                self.advanced = Some(AdvancedSettings::from_settings(&self.settings));
                self.focus = Focus::SetAdbd;
            }
            Focus::SetAdbd
            | Focus::SetVoiceAgent
            | Focus::SetWifi
            | Focus::SaveSettings
            | Focus::CancelSettings => self.edit_settings(focus),
            Focus::WifiSsid | Focus::WifiPassword => {}
            Focus::SetFormat => self.settings.format_userdata = !self.settings.format_userdata,
            Focus::SetNoBackup => self.settings.no_backup = !self.settings.no_backup,
            Focus::TakeBackup => self.start(Busy::Backup, Command::Backup),
            Focus::Restore => self.start(Busy::Restore, Command::Restore),
            Focus::RestoreStock => self.start(Busy::RestoreStock, Command::RestoreStock),
            Focus::Flash => self.start(Busy::Jailbreak, Command::Jailbreak(self.settings.clone())),
            Focus::DeleteBackup => {
                if let Some(dir) = self.backup_dir() {
                    self.show_prompt(Confirm::DeleteBackup {
                        dir: dir.to_owned(),
                    });
                }
            }
            Focus::CopyIp => {
                if let Some(Confirm::FlashSuccess {
                    adb: Some(AdbStatus::Connected(ip)),
                    copied_at,
                }) = &mut self.confirm
                {
                    self.copy_ip = Some(*ip);
                    *copied_at = Some(std::time::Instant::now());
                }
            }
            Focus::ModalCancel => self.answer(Decision::Abort),
            Focus::ModalOk => self.answer(Decision::Proceed),
        }
    }

    pub(super) fn wait_for_device(&mut self) {
        self.advanced = None;
        if self.pending.is_none() {
            // Unplanned reconnects can attach a different speaker.
            self.settings = Default::default();
        }
        // Release the previous worker's USB handle before starting discovery.
        self.session = None;
        self.needs_reconnect = false;
        self.recovery = None;
        self.recovery_backup_version = None;
        let session = Session::spawn((self.for_model)(self.selected_model), None);
        // Runs immediately after DeviceConnected, before any backup verification.
        session.command(Command::InspectDevice);
        self.session = Some(session);
        self.identity = None;
        self.backup = None;
        self.screen = Screen::Waiting;
        self.focus = Focus::BackToModels;
        self.hints = vec![crate::hint_text(self.selected_model)];
    }

    fn answer(&mut self, decision: Decision) {
        let Some(prompt) = self.confirm.take() else {
            return;
        };
        if matches!(prompt, Confirm::Firmware(_) | Confirm::WaitingForAdb { .. }) {
            self.focus = Focus::Flash;
            return;
        }
        if matches!(prompt, Confirm::FlashSuccess { .. }) {
            if decision == Decision::Proceed {
                self.request_quit();
            }
            return;
        }
        let Confirm::DeleteBackup { dir } = prompt else {
            if matches!(prompt, Confirm::Write { .. }) && decision == Decision::Proceed {
                self.write_confirmed = true;
            }
            prompt.reply(decision);
            if self.screen == Screen::Waiting {
                self.focus = Focus::BackToModels;
            }
            return;
        };
        self.focus = Focus::DeleteBackup;
        if decision == Decision::Abort {
            log::info!(target: super::SESSION, "Удаление бэкапа отменено пользователем.");
            return;
        }
        self.error = None;
        self.notice = None;
        let Some(identity) = &self.identity else {
            return;
        };
        match jb_core::backup_catalog::delete(&dir, identity.model, &identity.serial) {
            Ok(()) => {
                if let Some(session) = &self.session {
                    session.forget_backup();
                }
                self.backup = Some(BackupState::None);
                self.notice = Some(format!("Бэкап удалён. {}", dir.display()));
                self.focus = Focus::TakeBackup;
            }
            Err(e) => self.report_error(format!("Не удалось удалить бэкап. {e}")),
        }
    }

    fn start(&mut self, busy: Busy, command: Command) {
        self.busy = busy;
        self.notice = None;
        self.error = None;
        self.session().command(command);
    }
}
