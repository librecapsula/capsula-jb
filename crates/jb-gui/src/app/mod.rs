//! Screen transitions and the UI side of the session protocol.
mod input;
mod journal;
mod profiles;
mod settings;
#[cfg(test)]
mod tests;

pub use input::{Focus, Message};
pub use settings::AdvancedSettings;

use crate::logger::SESSION;
use jb_core::backend::{Backend, DeviceDisconnected};
use jb_core::firmware::{FirmwareError, RecoveryAvailable};
use jb_core::model::{Model, PlatformKind};
use jb_core::progress::{AdbStatus, DeviceWait, Progress, UserCancelled};
use jb_core::scenario::{BackupState, Params, WriteKind, WriteOutcome, WritePlan};
use jb_core::session::{Command, Event, Identity, Session};
use journal::Journal;
pub use journal::LogCopy;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Sender, TryRecvError};
use std::time::Instant;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Screen {
    ModelSelect,
    Waiting,
    /// A device showed up and the worker is bringing it up (loader
    /// download, driver installs — potentially tens of seconds).
    /// Leaves for [`Screen::Main`]
    /// (connected), the restricted loader prompt or back to
    /// [`Screen::Waiting`] after a declined attention.
    Preparing,
    Main,
}

/// A preview for the settings panel. The worker supplies the final write plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataMode {
    Preserve,
    OptionsRequired,
    Format,
}

/// The operation running on the session worker (buttons are disabled
/// while set — a write must not be interrupted).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Busy {
    None,
    Jailbreak,
    /// Writing is over. We can safely exit during this read-only check.
    WaitingForAdb,
    InspectDevice,
    InspectBackup,
    Backup,
    Restore,
    RestoreStock,
}

/// The active progress line.
#[derive(Debug, Clone)]
pub struct ActiveProgress {
    pub label: String,
    pub done: u64,
    pub total: u64,
}

pub struct BackupInfo {
    pub date: String,
    pub size: u64,
}

pub(crate) fn backup_date(utc: &str) -> String {
    const MONTHS: [&str; 12] = [
        "января",
        "февраля",
        "марта",
        "апреля",
        "мая",
        "июня",
        "июля",
        "августа",
        "сентября",
        "октября",
        "ноября",
        "декабря",
    ];
    let mut parts = utc.split('T').next().unwrap_or_default().split('-');
    let mut number = || parts.next()?.parse::<usize>().ok();
    match (number(), number(), number()) {
        (Some(year @ 1..=9999), Some(month @ 1..=12), Some(day @ 1..=31)) => {
            format!("{day} {} {year} года", MONTHS[month - 1])
        }
        _ => "неизвестной даты".into(),
    }
}

#[derive(Debug, Clone)]
pub enum Confirm {
    /// Local, informational only. Dismissing cannot authorize a write.
    Firmware(FirmwareError),
    /// The scenario asks to allow the write (the worker is BLOCKED
    /// until the reply).
    Write {
        plan: WritePlan,
        reply: Sender<jb_core::session::Decision>,
    },
    /// Consent to connect only. Data and backup choices are independent.
    RestrictedLoader {
        notice: Vec<String>,
        reply: Sender<jb_core::session::Decision>,
    },
    /// The connect failed outright (a wedged loader persona, a refused
    /// reset): the user is asked to re-enter the column (the worker is
    /// BLOCKED until the reply). Continue = wait for the device again
    /// and retry connect; Esc aborts the run.
    Reconnect {
        why: String,
        reply: Sender<jb_core::session::Decision>,
    },
    /// Local: delete the backup directory.
    DeleteBackup {
        entry: jb_core::backup_catalog::BackupEntry,
    },
    /// Local: dismissing this dialog leaves the ADB check running.
    WaitingForAdb { since: Instant },
    /// Local: offer to exit or inspect the journal after flashing.
    FlashSuccess {
        outcome: WriteOutcome,
        copied_at: Option<(Focus, Instant)>,
    },
}

impl Confirm {
    /// Send the decision to the blocked worker. Local confirms (a
    /// delete) carry no reply channel and are simply dropped.
    fn reply(&self, decision: jb_core::session::Decision) {
        match self {
            Confirm::Write { reply, .. }
            | Confirm::RestrictedLoader { reply, .. }
            | Confirm::Reconnect { reply, .. } => {
                let _ = reply.send(decision);
            }
            Confirm::Firmware(_)
            | Confirm::DeleteBackup { .. }
            | Confirm::WaitingForAdb { .. }
            | Confirm::FlashSuccess { .. } => {}
        }
    }
}

/// Only the event loop talks to a worker after handling a session event.
enum Next {
    None,
    Run(Command),
    Reconnect,
}

pub struct App {
    /// The backend factory of the binary (jb-cli's platform dispatch).
    pub for_model: fn(Model) -> Box<dyn Backend>,
    /// The session worker, spawned at the model commit — `None`
    /// while the model menu is up.
    pub session: Option<Session>,
    pub screen: Screen,
    pub quit: bool,

    pub selected_model: Model,

    pub hints: Vec<String>,
    pub help_open: bool,
    /// Manual re-entry during identification or an ongoing operation.
    reconnect: Option<DeviceWait>,
    /// The plan was accepted. This alone does not mean a write has started.
    pub approved: bool,
    pub write_stage: Option<String>,
    /// Keep the read-back result even if the user opens the log during a retry.
    retrying_adb: Option<WriteOutcome>,

    pub identity: Option<Identity>,
    /// Pending until the first catalog lookup finishes.
    pub backup: Option<BackupState>,
    pub details: bool,
    pub(crate) incompatible_layout: bool,
    pub recovery: Option<RecoveryAvailable>,
    /// Populated by the worker only for a verified five-partition recovery.
    pub recovery_backup_version: Option<String>,
    pub settings: Params,
    pub profile_warning: bool,
    settings_dir: Option<PathBuf>,
    pub advanced: Option<AdvancedSettings>,
    pub busy: Busy,
    /// After reset the old session can still describe the local backup.
    /// A new device operation must first open a new USB session.
    pub needs_reconnect: bool,
    /// A new user action, never an operation that has already started.
    pending: Option<(Identity, Focus)>,
    pub progress: Option<ActiveProgress>,

    pub confirm: Option<Confirm>,
    pub more: bool,
    /// A one-shot clipboard request from either mouse or keyboard activation.
    pub clipboard: Option<String>,
    pub error: Option<String>,
    pub notice: Option<String>,

    pub journal: Journal,
    pub log_open: bool,
    /// Copy exactly the preview, even if new events arrive in the meantime.
    pub report_preview: Option<String>,
    pub focus: Focus,
}

impl App {
    pub fn new(for_model: fn(Model) -> Box<dyn Backend>, settings_dir: Option<PathBuf>) -> Self {
        App {
            for_model,
            session: None,
            screen: Screen::ModelSelect,
            quit: false,
            selected_model: Model::Capsula,
            hints: Vec::new(),
            help_open: false,
            reconnect: None,
            approved: false,
            write_stage: None,
            retrying_adb: None,
            identity: None,
            backup: None,
            details: false,
            incompatible_layout: false,
            recovery: None,
            recovery_backup_version: None,
            settings: Params::default(),
            profile_warning: false,
            settings_dir,
            advanced: None,
            busy: Busy::None,
            needs_reconnect: false,
            pending: None,
            progress: None,
            confirm: None,
            more: false,
            clipboard: None,
            error: None,
            notice: None,
            journal: Journal::default(),
            log_open: false,
            report_preview: None,
            focus: Focus::Model(0),
        }
    }

    /// The live session; commands are only reachable past the model
    /// menu, where the worker already exists.
    pub(crate) fn session(&self) -> &Session {
        self.session
            .as_ref()
            .expect("команда без запущенной сессии")
    }

    pub fn backup_dir(&self) -> Option<&Path> {
        self.backup.as_ref().and_then(BackupState::dir)
    }

    pub fn device_platform(&self) -> Option<String> {
        if self.identity.as_ref()?.model.platform() != PlatformKind::Rockchip {
            return None;
        }
        Some(self.session.as_ref()?.device_firmware()?.platform)
    }

    pub fn verified_backup(&self) -> Option<BackupInfo> {
        self.backup_dir()?;
        let (utc, size) = self.session.as_ref()?.verified_backup()?;
        Some(BackupInfo {
            date: backup_date(&utc),
            size,
        })
    }

    pub fn backup_error(&self) -> bool {
        matches!(self.backup, Some(BackupState::Invalid { .. }))
            && !self.settings.no_backup
            && !self.restricted_loader()
    }

    pub fn primary_focus(&self) -> Focus {
        if self.details || self.backup_error() {
            Focus::Details
        } else if self.enabled(Focus::Flash) {
            Focus::Flash
        } else {
            Focus::Advanced
        }
    }

    pub fn can_prepare_flash(&self) -> bool {
        if self.data_mode() == DataMode::OptionsRequired {
            return false;
        }
        if !self.settings.no_backup && (self.incompatible_layout || self.backup_error()) {
            return false;
        }
        let Some(info) = self.session.as_ref().and_then(Session::device_firmware) else {
            return true;
        };
        match info.check_version(self.selected_model) {
            Ok(()) => true,
            Err(FirmwareError::Incompatible { .. }) => !self.settings.no_backup,
            Err(_) => false,
        }
    }

    pub fn restricted_loader(&self) -> bool {
        self.identity
            .as_ref()
            .is_some_and(|id| id.restricted_loader)
    }

    pub fn data_mode(&self) -> DataMode {
        if self.restricted_loader() && !self.settings.allows_restricted_flash() {
            DataMode::OptionsRequired
        } else if self.settings.format_userdata {
            DataMode::Format
        } else {
            DataMode::Preserve
        }
    }

    fn pending_action_unavailable(&mut self) {
        let reason = if self.restricted_loader() {
            "Операция отменена из-за ограничений загрузчика."
        } else {
            "Копия изменилась. Выберите действие заново."
        };
        self.report_error(reason.into());
    }

    pub fn waiting_to_reconnect(&self) -> bool {
        self.reconnect.is_some()
    }

    pub fn writing(&self) -> bool {
        self.write_stage.is_some()
    }

    /// Drain the pending worker events of this tick into the state
    /// machine.
    pub fn poll_events(&mut self) {
        while let Some(session) = &self.session {
            match session.events().try_recv() {
                Ok(ev) => match self.on_session_event(ev) {
                    Next::None => {}
                    Next::Run(command) => self.run(command),
                    Next::Reconnect => self.wait_for_device(),
                },
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.session = None;
                    self.busy = Busy::None;
                    self.approved = false;
                    self.write_stage = None;
                    self.retrying_adb = None;
                    self.progress = None;
                    self.confirm = None;
                    self.advanced = None;
                    if self.error.is_none() {
                        self.report_error("Сессия завершилась. Перезапустите программу.".into());
                    }
                }
            }
        }
    }

    fn report_error(&mut self, message: String) {
        log::error!(target: SESSION, "{message}");
        self.error = Some(message);
    }

    fn on_session_event(&mut self, ev: Event) -> Next {
        self.journal.report.record(&ev);
        match ev {
            Event::WaitingForDevice { hints } => {
                if self.screen == Screen::Waiting && !hints.is_empty() {
                    self.hints = hints;
                }
            }
            Event::Connecting => {
                self.help_open = false;
                self.screen = Screen::Preparing;
            }
            Event::DeviceConnected { identity } => {
                if let Some((expected, _)) = &self.pending {
                    self.notice = None;
                    if expected.model != identity.model || expected.serial != identity.serial {
                        self.pending = None;
                        self.report_error("Подключена другая колонка. Операция отменена.".into());
                    }
                }
                // A planned reconnect keeps the exact choices made for the
                // pending operation, even if the config changed on disk.
                if self.pending.is_none() {
                    self.load_settings(&identity);
                }
                self.recovery = None;
                self.recovery_backup_version = None;
                self.identity = Some(identity);
                self.backup = None;
                self.details = false;
                self.incompatible_layout = false;
                self.screen = Screen::Main;
                self.busy = Busy::InspectDevice;
                if self.report_preview.is_none() {
                    self.focus = Focus::Flash;
                }
                self.needs_reconnect = false;
                self.progress = None;
            }
            Event::RecoveryBackupReady { version } => {
                // This precedes the refreshed catalog state. The previous
                // attempt may have seen a missing or damaged capture.
                if self.recovery.is_some() && self.busy == Busy::InspectBackup {
                    self.recovery_backup_version = Some(version);
                }
            }
            Event::BackupState(state) => {
                if state.dir().is_none() {
                    self.incompatible_layout = false;
                    self.recovery_backup_version = None;
                }
                let initial = self.backup.is_none();
                self.backup = Some(state);
                // Only the first lookup follows DeviceConnected. A pending
                // backup/restore has its own checks and needs no marker read.
                if initial && self.busy == Busy::InspectDevice {
                    if let Some((
                        _,
                        focus @ (Focus::TakeBackup | Focus::Restore | Focus::RestoreStock),
                    )) = self.pending
                    {
                        self.pending = None;
                        if let Some(command) = self.backup_or_restore(focus) {
                            self.focus = focus;
                            return Next::Run(command);
                        }
                        self.pending_action_unavailable();
                    }
                    if self.restricted_loader() && self.pending.is_none() {
                        self.busy = Busy::None;
                        if self.report_preview.is_none() {
                            self.focus = self.primary_focus();
                        }
                        return Next::None;
                    }
                    return Next::Run(Command::InspectDevice);
                }
            }
            Event::Progress(ev) => self.on_progress(ev),
            Event::ConfirmRequested { plan, reply } => {
                self.show_prompt(Confirm::Write { plan, reply });
            }
            Event::AttentionRequested { notice, reply } => {
                self.screen = Screen::Waiting;
                self.show_prompt(Confirm::RestrictedLoader { notice, reply });
            }
            Event::ConnectFailed { why, reply } => {
                self.reconnect = None;
                self.screen = Screen::Waiting;
                self.show_prompt(Confirm::Reconnect { why, reply });
            }
            Event::Finished(result) => {
                let finished = std::mem::replace(&mut self.busy, Busy::None);
                if matches!(self.confirm, Some(Confirm::WaitingForAdb { .. })) {
                    self.confirm = None;
                }
                let inspect_backup = finished == Busy::InspectDevice
                    || result.as_ref().is_err_and(|e| e.is::<RecoveryAvailable>());
                self.approved = false;
                let wrote = self.write_stage.take().is_some();
                let retry = self.retrying_adb.take();
                if self.reconnect.take().is_some() && self.identity.is_some() {
                    self.screen = Screen::Main;
                }
                self.progress = None;
                self.notice = None;
                // Consume even on failure. A later connection must never
                // inherit an action from a cancelled or failed inspection.
                let pending = self.pending.take();
                match result {
                    Ok(Some(outcome)) => {
                        self.needs_reconnect = true;
                        self.details = false;
                        self.incompatible_layout = false;
                        self.settings.format_userdata = false;
                        self.settings.no_backup = false;
                        self.recovery = None;
                        self.recovery_backup_version = None;
                        if outcome.kind == WriteKind::Jailbreak {
                            self.show_prompt(Confirm::FlashSuccess {
                                outcome,
                                copied_at: None,
                            });
                        } else {
                            self.notice = Some(outcome.message);
                            self.focus = self.primary_focus();
                        }
                    }
                    Ok(None)
                        if finished == Busy::InspectDevice
                            && matches!(pending, Some((_, Focus::Flash))) =>
                    {
                        if self.enabled(Focus::Flash) {
                            return Next::Run(Command::Jailbreak(self.settings.clone()));
                        }
                        self.pending_action_unavailable();
                    }
                    Ok(None) if finished == Busy::Backup => {
                        self.notice = Some("Копия проверена и сохранена.".into());
                    }
                    Ok(None) if finished == Busy::InspectBackup => {
                        // A replacement may be in the same folder. The actual
                        // write plan always checks its layout against the target.
                        self.incompatible_layout = false;
                    }
                    Ok(None) => {
                        if let Some(outcome) = retry {
                            self.show_prompt(Confirm::FlashSuccess {
                                outcome,
                                copied_at: None,
                            });
                        }
                    }
                    Err(e) if wrote || e.is::<DeviceDisconnected>() => {
                        // Never replay a command or reuse the writing session.
                        // Keep the worker's exact stage and cause on the search screen.
                        self.report_error(format!("{e:#}"));
                        return Next::Reconnect;
                    }
                    Err(e) if e.is::<RecoveryAvailable>() => {
                        self.advanced = None;
                        self.details = false;
                        log::warn!(target: SESSION, "{e:#}");
                        self.recovery = e.downcast::<RecoveryAvailable>().ok();
                        self.recovery_backup_version = None;
                        self.focus = Focus::RestoreStock;
                    }
                    Err(e) if e.is::<UserCancelled>() => {
                        log::info!(target: SESSION, "{e:#}");
                        if self.identity.is_none() {
                            // Declining a connection prompt ends the worker normally.
                            // Do not report the subsequent channel close as a crash.
                            self.session = None;
                            self.screen = Screen::Waiting;
                            self.focus = Focus::BackToModels;
                        }
                    }
                    Err(e) if finished == Busy::InspectDevice => {
                        // Backup and restore remain available. Flashing will retry the read.
                        if pending.is_some() {
                            self.report_error(format!("Операция отменена. {e:#}"));
                        } else {
                            log::warn!(target: SESSION, "{e:#}");
                        }
                    }
                    Err(e) if e.is::<FirmwareError>() && self.recovery.is_none() => {
                        log::error!(target: SESSION, "{e:#}");
                        self.show_prompt(Confirm::Firmware(e.downcast::<FirmwareError>().unwrap()));
                    }
                    Err(e) => {
                        if e.is::<jb_core::backup::IncompatibleLayout>() {
                            self.incompatible_layout = true;
                        }
                        if self.backup_error() {
                            self.details = false;
                        }
                        if matches!(finished, Busy::Restore | Busy::InspectBackup) {
                            self.recovery_backup_version = None;
                        }
                        self.report_error(format!("{e:#}"));
                    }
                }
                if inspect_backup && !self.restricted_loader() && self.backup_dir().is_some() {
                    return Next::Run(Command::InspectBackup);
                }
                // Restore keyboard focus only after the operation is over.
                // A catalog event must never move focus inside a dialog.
                if self.screen == Screen::Main
                    && self.confirm.is_none()
                    && self.advanced.is_none()
                    && self.report_preview.is_none()
                {
                    if self.recovery.is_some() {
                        self.focus = if self.recovery_backup_version.is_some() {
                            Focus::Restore
                        } else if self.enabled(Focus::RetryBackup) {
                            Focus::RetryBackup
                        } else {
                            Focus::RestoreStock
                        };
                    } else if !self.enabled(self.focus) {
                        self.focus = self.primary_focus();
                    }
                }
            }
        }
        Next::None
    }

    fn show_prompt(&mut self, prompt: Confirm) {
        self.advanced = None;
        self.report_preview = None;
        self.more = false;
        // A second Enter must never approve a destructive action.
        self.focus = match prompt {
            Confirm::Write { .. }
            | Confirm::DeleteBackup { .. }
            | Confirm::WaitingForAdb { .. }
            | Confirm::RestrictedLoader { .. }
            | Confirm::Reconnect { .. } => Focus::ModalCancel,
            Confirm::Firmware(_) | Confirm::FlashSuccess { .. } => Focus::ModalOk,
        };
        self.confirm = Some(prompt);
    }

    fn on_progress(&mut self, ev: Progress) {
        match ev {
            Progress::WaitingForAdb => {
                self.busy = Busy::WaitingForAdb;
                self.notice = None;
                self.progress = None;
                self.show_prompt(Confirm::WaitingForAdb {
                    since: Instant::now(),
                });
            }
            Progress::AdbChecked(status) => {
                status.log();
                if let Some(outcome) = &mut self.retrying_adb {
                    outcome.adb = Some(status);
                }
            }
            Progress::WriteStarted { name } => self.write_stage = Some(format!("Записываю {name}")),
            Progress::VerifyStarted { name } if self.writing() => {
                self.write_stage = Some(format!("Проверяю {name}"))
            }
            Progress::Verified { name } if self.writing() => {
                self.write_stage = Some(format!("Раздел {name} проверен"))
            }
            Progress::Unverified { name } if self.writing() => {
                self.write_stage = Some(format!("Проверка {name} недоступна"))
            }
            Progress::VerifyStarted { .. }
            | Progress::Verified { .. }
            | Progress::Unverified { .. } => {}
            Progress::WaitingForDevice { hint, wait } => {
                self.advanced = None;
                self.help_open = false;
                log::info!(target: SESSION, "{hint}");
                self.notice = None;
                self.screen = Screen::Waiting;
                self.hints = vec![hint];
                self.reconnect = Some(wait);
                if self.report_preview.is_none() {
                    self.focus = Focus::BackToModels;
                }
            }
            Progress::DeviceFound => {
                self.reconnect = None;
                self.screen = if self.identity.is_some() {
                    Screen::Main
                } else {
                    self.hints = vec![crate::hint_text(self.selected_model)];
                    Screen::Preparing
                };
                if self.report_preview.is_none() {
                    self.focus = match self.busy {
                        Busy::Restore => Focus::Restore,
                        Busy::RestoreStock => Focus::RestoreStock,
                        Busy::Backup => Focus::TakeBackup,
                        _ => Focus::Flash,
                    };
                }
            }
            // A step is a log record like any other: route it through
            // the `log` facade so the bridge formats it with the
            // timestamp/level prefix — the same single path as the
            // domain crates' messages (a raw log entry here would show
            // up in the pane without the prefix).
            Progress::Step(msg) => {
                self.progress = None;
                log::info!(target: SESSION, "{msg}");
            }
            Progress::TransferStart { name, bytes: total } => {
                self.progress = Some(ActiveProgress {
                    label: name,
                    done: 0,
                    total,
                });
            }
            Progress::TransferProgress { name, done, total } => {
                self.progress = Some(ActiveProgress {
                    label: name,
                    done,
                    total,
                });
            }
            Progress::TransferDone { .. } => self.progress = None,
        }
    }
}
