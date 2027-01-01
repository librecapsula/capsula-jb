//! Keyboard focus and Iced controls share action guards. A stale
//! click cannot make a second request or bypass a confirmation.

use super::{AdbStatus, AdvancedSettings, App, Busy, Confirm, Screen};
use iced::keyboard::{Key, Modifiers, key::Named};
use iced::widget::text_editor;
use jb_core::model::{Model, StockRestore};
use jb_core::scenario::BackupState;
use jb_core::session::{Command, Decision, Session};

#[derive(Clone)]
pub enum Message {
    Tick,
    Activate(Focus),
    EditWifi(Focus, String),
    Journal(text_editor::Action),
    Key(Key, Modifiers),
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Model(usize),
    BackToModels,
    Help,
    Details,
    RetryBackup,
    Journal,
    Report,
    CopyReport,
    CopyFull,
    More,
    CopyCommands,
    CheckAdb,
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
    pub fn can_read_journal(&self) -> bool {
        self.log_open
            && self.confirm.is_none()
            && self.advanced.is_none()
            && self.report_preview.is_none()
            && !self.journal.content().is_empty()
    }

    /// The same rules apply to clicks and planned reconnects. Mini layout
    /// recovery has its own screen and cannot be queued across connections.
    pub(crate) fn backup_or_restore(&self, focus: Focus) -> Option<Command> {
        if focus == Focus::RestoreStock {
            let id = self.identity.as_ref()?;
            let available = id.restricted_loader
                && id.model.stock_restore() == Some(StockRestore::FirmwareOnly);
            return available.then_some(Command::RestoreStock);
        }
        if self.restricted_loader() {
            return None;
        }
        match (focus, self.backup.as_ref()?) {
            (Focus::TakeBackup, BackupState::None | BackupState::Incomplete) => {
                Some(Command::Backup)
            }
            (Focus::Restore, state) if !self.incompatible_layout && state.dir().is_some() => {
                Some(Command::Restore)
            }
            _ => None,
        }
    }

    pub fn enabled(&self, focus: Focus) -> bool {
        if let Some(prompt) = &self.confirm {
            let adb = match prompt {
                Confirm::FlashSuccess { outcome, .. } => outcome.adb.as_ref(),
                _ => None,
            };
            let has_ip = matches!(adb, Some(AdbStatus::Connected(_)));
            return match focus {
                Focus::CheckAdb => {
                    self.needs_reconnect
                        && self.busy == Busy::None
                        && self.session.is_some()
                        && adb.is_some()
                        && !has_ip
                }
                Focus::More => has_ip || matches!(prompt, Confirm::Write { .. }),
                Focus::CopyIp => has_ip,
                Focus::CopyCommands => has_ip && self.more,
                Focus::ModalOk => !matches!(prompt, Confirm::WaitingForAdb { .. }),
                Focus::ModalCancel => !matches!(prompt, Confirm::Firmware(_)),
                _ => false,
            };
        }
        if self.report_preview.is_some() {
            return matches!(focus, Focus::CopyReport | Focus::ModalCancel);
        }
        if let Some(draft) = &self.advanced {
            return match focus {
                Focus::SetFormat
                | Focus::SetNoBackup
                | Focus::SetAdbd
                | Focus::SetVoiceAgent
                | Focus::SetWifi
                | Focus::SaveSettings
                | Focus::CancelSettings => true,
                Focus::WifiSsid | Focus::WifiPassword => draft.wifi,
                _ => false,
            };
        }
        match focus {
            Focus::Help => {
                return self.screen == Screen::Waiting
                    && self.session.is_some()
                    && self.reconnect.is_none();
            }
            Focus::Journal => return self.screen != Screen::ModelSelect,
            Focus::CopyFull => return self.can_read_journal(),
            Focus::Report => {
                return self.screen != Screen::ModelSelect || self.journal.has_report();
            }
            _ => {}
        }
        if let Focus::Model(i) = focus {
            return self.screen == Screen::ModelSelect && i < Model::ALL.len();
        }
        if focus == Focus::BackToModels {
            return self.screen == Screen::Waiting
                && !self.writing()
                && (self.busy == Busy::None || self.reconnect.is_some());
        }
        if self.screen != Screen::Main
            || (self.session.is_none() && !self.needs_reconnect)
            || self.pending.is_some()
        {
            return false;
        }
        if self.recovery.is_some() {
            return !self.restricted_loader()
                && self.busy == Busy::None
                && match focus {
                    Focus::RestoreStock => true,
                    Focus::RetryBackup => {
                        self.session.is_some() && self.recovery_backup_version.is_none()
                    }
                    Focus::Restore => {
                        self.recovery_backup_version.is_some() && self.backup_dir().is_some()
                    }
                    _ => false,
                };
        }
        // Device inspection can switch to recovery or request a reconnect.
        // Do not open a draft that could be discarded by either event.
        if self.busy != Busy::None {
            return false;
        }
        match focus {
            Focus::Details => {
                self.details
                    || self.backup_dir().is_some()
                    || self.device_platform().is_some()
                    || self.backup_or_restore(Focus::RestoreStock).is_some()
            }
            Focus::RetryBackup => {
                self.session.is_some()
                    && matches!(
                        self.backup,
                        Some(BackupState::Invalid { .. } | BackupState::Complete { .. })
                    )
                    && (self.details || self.backup_error())
            }
            Focus::Advanced => !self.details,
            Focus::TakeBackup => !self.details && self.backup_or_restore(focus).is_some(),
            Focus::Restore | Focus::RestoreStock => {
                self.details && self.backup_or_restore(focus).is_some()
            }
            Focus::DeleteBackup => self.details && self.backup_dir().is_some(),
            Focus::Flash => !self.details && self.can_prepare_flash(),
            _ => false,
        }
    }

    fn move_focus(&mut self, backwards: bool) {
        use Focus::*;
        let mut ring = if self.confirm.is_some() {
            vec![CopyIp, More, CopyCommands, CheckAdb, ModalCancel, ModalOk]
        } else if self.report_preview.is_some() {
            vec![ModalCancel, CopyReport]
        } else if self.advanced.is_some() {
            vec![
                SetAdbd,
                SetVoiceAgent,
                SetWifi,
                WifiSsid,
                WifiPassword,
                SetFormat,
                SetNoBackup,
                CancelSettings,
                SaveSettings,
            ]
        } else {
            let mut items = match self.screen {
                Screen::ModelSelect => (0..jb_core::model::Model::ALL.len()).map(Model).collect(),
                Screen::Waiting => vec![BackToModels, Help],
                Screen::Preparing => vec![],
                Screen::Main if self.recovery.is_some() => vec![Restore, RetryBackup, RestoreStock],
                Screen::Main if self.details => {
                    vec![Details, Restore, RestoreStock, RetryBackup, DeleteBackup]
                }
                Screen::Main if self.backup_error() => vec![Details, RetryBackup, Advanced],
                Screen::Main => vec![Flash, TakeBackup, Details, Advanced],
            };
            items.extend([Journal, CopyFull, Report]);
            items
        };
        ring.retain(|f| self.enabled(*f));
        if backwards {
            ring.reverse();
        }
        if let Some(first) = ring.first() {
            let leaving_log = matches!(self.focus, Journal | CopyFull | Report);
            self.focus = ring
                .iter()
                .position(|f| *f == self.focus)
                .and_then(|i| ring.get(i + 1))
                .copied()
                .unwrap_or(*first);
            if leaving_log && !matches!(self.focus, Journal | CopyFull | Report) {
                self.log_open = false;
            }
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
            Key::Named(Named::Enter | Named::Space) if modifiers.is_empty() => {
                self.activate(self.focus)
            }
            Key::Named(Named::Escape) | Key::Character("n")
                if matches!(self.confirm, Some(Confirm::Firmware(_))) =>
            {
                self.activate(Focus::ModalOk)
            }
            Key::Named(Named::Escape) | Key::Character("n") if self.confirm.is_some() => {
                self.activate(Focus::ModalCancel)
            }
            Key::Named(Named::Escape) if self.report_preview.is_some() => {
                self.activate(Focus::ModalCancel)
            }
            Key::Named(Named::Escape) if self.help_open => self.activate(Focus::Help),
            Key::Named(Named::Escape) if self.details => self.activate(Focus::Details),
            Key::Named(Named::Escape) if self.screen == Screen::Waiting => {
                self.activate(Focus::BackToModels)
            }
            Key::Named(Named::Escape) | Key::Character("q" | "Q") => self.request_quit(),
            _ => {}
        }
    }

    pub fn request_quit(&mut self) {
        if !matches!(self.busy, Busy::None | Busy::WaitingForAdb) {
            self.notice = Some("Дождитесь завершения операции.".into());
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
            && matches!(
                focus,
                Focus::TakeBackup | Focus::Restore | Focus::RestoreStock | Focus::Flash
            )
        {
            let Some(identity) = self.identity.take() else {
                return;
            };
            self.notice = Some(format!(
                "Подключите ту же колонку (S/N {}). После проверки продолжу.",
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
                self.journal = Default::default();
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
                self.journal
                    .report
                    .record(&jb_core::session::Event::Finished(Err(
                        jb_core::progress::UserCancelled.into(),
                    )));
                *self = Self {
                    selected_model: self.selected_model,
                    focus: Focus::Model(selected),
                    journal: std::mem::take(&mut self.journal),
                    ..Self::new(self.for_model, self.settings_dir.clone())
                };
            }
            Focus::Help => self.help_open = !self.help_open,
            Focus::Journal => self.log_open = !self.log_open,
            Focus::Report => {
                self.report_preview = Some(self.journal.report.text_with_log(
                    self.selected_model,
                    "GUI",
                    self.journal.full_log(),
                ));
                self.focus = Focus::ModalCancel;
            }
            Focus::CopyReport => {
                self.clipboard = self.report_preview.clone();
                self.journal.copied(super::LogCopy::Report);
            }
            Focus::CopyFull => {
                self.clipboard = Some(self.journal.full_log().to_owned());
                self.journal.copied(super::LogCopy::Full);
            }
            Focus::Details => {
                self.details = !self.details;
                if !self.details {
                    self.focus = self.primary_focus();
                }
            }
            Focus::RetryBackup => {
                self.details = false;
                self.notice = None;
                self.error = None;
                self.recovery_backup_version = None;
                self.run(Command::InspectBackup);
            }
            Focus::Advanced => {
                self.advanced = Some(AdvancedSettings::from_settings(&self.settings));
                self.focus = Focus::SetAdbd;
            }
            Focus::SetFormat
            | Focus::SetNoBackup
            | Focus::SetAdbd
            | Focus::SetVoiceAgent
            | Focus::SetWifi
            | Focus::SaveSettings
            | Focus::CancelSettings => self.edit_settings(focus),
            Focus::WifiSsid | Focus::WifiPassword => {}
            Focus::TakeBackup | Focus::Restore | Focus::RestoreStock | Focus::Flash => {
                self.notice = None;
                self.error = None;
                self.run(match focus {
                    Focus::Flash => Command::Jailbreak(self.settings.clone()),
                    Focus::RestoreStock if self.recovery.is_some() => Command::RestoreStock,
                    _ => self
                        .backup_or_restore(focus)
                        .expect("enabled backup or restore"),
                });
            }
            Focus::DeleteBackup => {
                if let (Some(dir), Some(id)) = (self.backup_dir(), &self.identity) {
                    match jb_core::backup_catalog::read_for(dir, id.model, &id.serial) {
                        Ok(entry) => self.show_prompt(Confirm::DeleteBackup { entry }),
                        Err(e) => self.report_error(format!("Не удалось открыть копию. {e:#}")),
                    }
                }
            }
            Focus::More => self.more = !self.more,
            Focus::CheckAdb => {
                if let Some(Confirm::FlashSuccess { outcome, .. }) = self.confirm.take() {
                    self.retrying_adb = Some(outcome);
                    self.run(Command::CheckAdb);
                }
            }
            Focus::CopyCommands | Focus::CopyIp => {
                if let Some(Confirm::FlashSuccess { outcome, copied_at }) = &mut self.confirm
                    && let Some(AdbStatus::Connected(ip)) = &outcome.adb
                {
                    self.clipboard = Some(if focus == Focus::CopyCommands {
                        AdbStatus::wifi_commands(*ip).join("\n")
                    } else {
                        ip.to_string()
                    });
                    *copied_at = Some((focus, std::time::Instant::now()));
                }
            }
            Focus::ModalCancel if self.report_preview.is_some() => {
                self.report_preview = None;
                self.focus = Focus::Report;
            }
            Focus::ModalCancel => self.answer(Decision::Abort),
            Focus::ModalOk => self.answer(Decision::Proceed),
        }
    }

    pub(super) fn wait_for_device(&mut self) {
        self.advanced = None;
        self.help_open = false;
        self.details = false;
        if self.pending.is_none() {
            // Unplanned reconnects can attach a different speaker.
            self.settings = Default::default();
        }
        // Release the previous worker's USB handle before starting discovery.
        self.session = None;
        self.needs_reconnect = false;
        self.recovery = None;
        self.recovery_backup_version = None;
        // The first command is chosen only after checking identity and catalog.
        self.session = Some(Session::spawn((self.for_model)(self.selected_model), None));
        self.identity = None;
        self.backup = None;
        self.screen = Screen::Waiting;
        self.focus = Focus::BackToModels;
        // Show the actual connection steps once the worker has staged WinUSB.
        self.hints = if cfg!(windows) {
            vec!["Подготавливаю драйверы WinUSB. Дождитесь инструкции по подключению.".into()]
        } else {
            vec![crate::hint_text(self.selected_model)]
        };
    }

    fn answer(&mut self, decision: Decision) {
        let Some(prompt) = self.confirm.take() else {
            return;
        };
        if matches!(prompt, Confirm::WaitingForAdb { .. }) {
            self.log_open = true;
            self.focus = Focus::Journal;
            return;
        }
        if matches!(prompt, Confirm::Firmware(_)) {
            self.focus = Focus::Flash;
            return;
        }
        if let Confirm::FlashSuccess { outcome, .. } = prompt {
            if decision == Decision::Proceed {
                self.request_quit();
            } else {
                self.notice = Some(outcome.summary());
                self.focus = self.primary_focus();
            }
            return;
        }
        let Confirm::DeleteBackup { entry } = prompt else {
            self.approved =
                matches!(prompt, Confirm::Write { .. }) && decision == Decision::Proceed;
            prompt.reply(decision);
            if self.screen == Screen::Waiting {
                self.focus = Focus::BackToModels;
            }
            return;
        };
        self.focus = Focus::Details;
        if decision == Decision::Abort {
            log::info!(target: super::SESSION, "Удаление бэкапа отменено пользователем.");
            return;
        }
        self.error = None;
        self.notice = None;
        let Some(identity) = &self.identity else {
            return;
        };
        match jb_core::backup_catalog::delete(&entry, identity.model, &identity.serial) {
            Ok(()) => {
                if let Some(session) = &self.session {
                    session.forget_backup();
                }
                self.backup = Some(BackupState::None);
                self.details = false;
                self.incompatible_layout = false;
                self.notice = Some("Копия удалена с компьютера.".into());
                self.focus = self.primary_focus();
            }
            Err(e) => self.report_error(format!("Не удалось удалить копию. {e}")),
        }
    }

    pub(super) fn run(&mut self, command: Command) {
        self.journal.report.begin(&command);
        self.busy = match command {
            Command::InspectDevice => Busy::InspectDevice,
            Command::CheckAdb => Busy::WaitingForAdb,
            Command::InspectBackup => Busy::InspectBackup,
            Command::Backup => Busy::Backup,
            Command::Restore => Busy::Restore,
            Command::RestoreStock => Busy::RestoreStock,
            Command::Jailbreak(_) => Busy::Jailbreak,
        };
        self.session().command(command);
    }
}
