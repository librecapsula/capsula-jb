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
use jb_core::model::Model;
use jb_core::progress::{AdbStatus, DeviceWait, Progress, UserCancelled};
use jb_core::scenario::{BackupState, Params, WritePlan};
use jb_core::session::{Event, Identity, Session};
use journal::Journal;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Sender, TryRecvError};
use std::time::Instant;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Screen {
    ModelSelect,
    Waiting,
    /// A device showed up and the worker is bringing it up (loader
    /// download, driver installs — potentially tens of seconds); the
    /// live bring-up log is the content. Leaves for [`Screen::Main`]
    /// (connected), the first-gen modal (degraded flow) or back to
    /// [`Screen::Waiting`] after a declined attention.
    Preparing,
    Main,
}

/// The operation running on the session worker (buttons are disabled
/// while set — a write must not be interrupted).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Busy {
    None,
    Jailbreak,
    /// Writing is over. We can safely exit during this read-only check.
    WaitingForAdb(Option<AdbStatus>),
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
    /// The connect hit the degraded flow (rockchip first generation /
    /// an incompatible batch): the user must consent to "no full
    /// backup" (the worker is BLOCKED until the reply). Continue =
    /// wait for the stock loader persona only; Esc aborts the run.
    Firstgen {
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
    DeleteBackup { dir: PathBuf },
    /// Local: dismissing this dialog leaves the ADB check running.
    WaitingForAdb { since: Instant },
    /// Local: offer to exit or inspect the journal after flashing.
    FlashSuccess {
        adb: Option<AdbStatus>,
        copied_at: Option<Instant>,
    },
}

impl Confirm {
    /// Send the decision to the blocked worker. Local confirms (a
    /// delete) carry no reply channel and are simply dropped.
    fn reply(&self, decision: jb_core::session::Decision) {
        match self {
            Confirm::Write { reply, .. }
            | Confirm::Firstgen { reply, .. }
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
    /// Manual re-entry during identification or an ongoing operation.
    reconnect: Option<DeviceWait>,
    write_confirmed: bool,

    pub identity: Option<Identity>,
    /// Pending until the first catalog lookup finishes.
    pub backup: Option<BackupState>,
    pub recovery: Option<RecoveryAvailable>,
    /// Populated by the worker only for a verified five-partition recovery.
    pub recovery_backup_version: Option<String>,
    pub settings: Params,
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
    /// A one-shot clipboard request from either mouse or keyboard activation.
    pub copy_ip: Option<Ipv4Addr>,
    pub error: Option<String>,
    pub notice: Option<String>,

    pub journal: Journal,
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
            reconnect: None,
            write_confirmed: false,
            identity: None,
            backup: None,
            recovery: None,
            recovery_backup_version: None,
            settings: Params::default(),
            settings_dir,
            advanced: None,
            busy: Busy::None,
            needs_reconnect: false,
            pending: None,
            progress: None,
            confirm: None,
            copy_ip: None,
            error: None,
            notice: None,
            journal: Journal::default(),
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

    pub fn waiting_for_identity(&self) -> bool {
        self.identity.is_none() && self.reconnect.is_some()
    }

    /// Drain the pending worker events of this tick into the state
    /// machine.
    pub fn poll_events(&mut self) {
        while let Some(session) = &self.session {
            match session.events().try_recv() {
                Ok(ev) => self.on_session_event(ev),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.session = None;
                    self.busy = Busy::None;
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

    pub fn on_session_event(&mut self, ev: Event) {
        match ev {
            Event::WaitingForDevice { hints } => {
                if self.screen == Screen::Waiting && !hints.is_empty() {
                    self.hints = hints;
                }
            }
            Event::Connecting => {
                self.screen = Screen::Preparing;
            }
            Event::DeviceConnected { identity } => {
                if let Some((expected, _)) = &self.pending {
                    self.notice = None;
                    if expected.model != identity.model || expected.serial != identity.serial {
                        self.pending = None;
                        self.report_error(
                            "Подключена другая колонка. Выбранная операция отменена.".into(),
                        );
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
                self.screen = Screen::Main;
                self.busy = Busy::InspectDevice;
                self.focus = Focus::TakeBackup;
                self.needs_reconnect = false;
                self.progress = None;
            }
            Event::RecoveryBackupReady { version } => {
                if self.recovery.is_some()
                    && self.busy == Busy::InspectBackup
                    && matches!(self.backup, Some(BackupState::Complete { .. }))
                {
                    self.recovery_backup_version = Some(version);
                }
            }
            Event::BackupState(state) => {
                if !matches!(state, BackupState::Complete { .. }) {
                    self.recovery_backup_version = None;
                }
                self.backup = Some(state);
                if !self.enabled(self.focus) {
                    self.focus =
                        if self.recovery.is_some() && self.recovery_backup_version.is_none() {
                            Focus::RestoreStock
                        } else if self.backup_dir().is_some() {
                            Focus::Restore
                        } else {
                            Focus::TakeBackup
                        };
                }
            }
            Event::Progress(ev) => self.on_progress(ev),
            Event::ConfirmRequested { plan, reply } => {
                self.show_prompt(Confirm::Write { plan, reply });
            }
            Event::AttentionRequested { notice, reply } => {
                // Degraded flow (first generation): the worker blocks
                // on the answer. Behind the modal the waiting screen
                // shows the loader-mode hints — after "continue" the
                // column has to re-enter 330d.
                self.screen = Screen::Waiting;
                self.show_prompt(Confirm::Firstgen { notice, reply });
            }
            Event::ConnectFailed { why, reply } => {
                self.reconnect = None;
                // The connect died on a device-state problem; the same
                // settlement as the first-gen modal: behind it the
                // waiting screen shows the hints — after "continue"
                // the worker waits for the column again.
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
                self.write_confirmed = false;
                if self.reconnect.take().is_some() && self.identity.is_some() {
                    self.screen = Screen::Main;
                }
                self.progress = None;
                self.notice = None;
                // Consume even on failure. A later connection must never
                // inherit an action from a cancelled or failed inspection.
                let pending = self.pending.take();
                if finished == Busy::InspectDevice
                    && result.is_ok()
                    && let Some((_, focus)) = pending
                {
                    // This command handles its own backup checks. Recheck
                    // eligibility because the catalog may have changed.
                    if self.enabled(focus) {
                        self.activate(focus);
                        return;
                    }
                    self.report_error(
                        "Состояние бэкапа изменилось. Выберите действие заново.".into(),
                    );
                }
                match result {
                    Ok(()) if matches!(finished, Busy::Jailbreak | Busy::WaitingForAdb(_)) => {
                        self.needs_reconnect = true;
                        let adb = match finished {
                            Busy::WaitingForAdb(status) => status,
                            _ => None,
                        };
                        self.show_prompt(Confirm::FlashSuccess {
                            adb,
                            copied_at: None,
                        });
                    }
                    Ok(()) if matches!(finished, Busy::Restore | Busy::RestoreStock) => {
                        self.needs_reconnect = true;
                        if self.recovery.is_some() {
                            let source = if finished == Busy::Restore {
                                "бэкапа"
                            } else {
                                "OTA"
                            };
                            self.notice = Some(format!(
                                "Оба слота восстановлены из {source}. Колонка перезагружается."
                            ));
                        }
                        self.recovery = None;
                        self.recovery_backup_version = None;
                        self.focus = Focus::Flash;
                    }
                    Ok(())
                        if finished == Busy::InspectBackup
                            && self.recovery_backup_version.is_some() =>
                    {
                        self.focus = Focus::Restore;
                    }
                    Err(e) if e.is::<RecoveryAvailable>() => {
                        self.advanced = None;
                        log::warn!(target: SESSION, "{e:#}");
                        self.recovery = e.downcast::<RecoveryAvailable>().ok();
                        self.recovery_backup_version = None;
                        self.focus = Focus::RestoreStock;
                    }
                    // The following BackupState reports whether the capture is complete.
                    Ok(()) => {}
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
                    Err(e) if finished == Busy::InspectDevice && !e.is::<DeviceDisconnected>() => {
                        // Backup and restore remain available. Flashing will retry the read.
                        if pending.is_some() {
                            self.report_error(format!("Операция отменена. {e:#}"));
                        } else {
                            log::warn!(target: SESSION, "{e:#}");
                        }
                    }
                    Err(e) if e.is::<FirmwareError>() && self.recovery.is_none() => {
                        self.show_prompt(Confirm::Firmware(e.downcast::<FirmwareError>().unwrap()));
                    }
                    Err(e) if e.is::<DeviceDisconnected>() => {
                        log::warn!(target: SESSION, "{e:#}");
                        self.error = None;
                        self.wait_for_device();
                    }
                    Err(e) => self.report_error(format!("{e:#}")),
                }
                if inspect_backup && matches!(self.backup, Some(BackupState::Complete { .. })) {
                    self.busy = Busy::InspectBackup;
                    self.session()
                        .command(jb_core::session::Command::InspectBackup);
                }
            }
        }
    }

    fn show_prompt(&mut self, prompt: Confirm) {
        self.advanced = None;
        // A second Enter must never approve a destructive action.
        self.focus = match prompt {
            Confirm::Write { .. }
            | Confirm::DeleteBackup { .. }
            | Confirm::WaitingForAdb { .. } => Focus::ModalCancel,
            Confirm::Firstgen { .. }
            | Confirm::Reconnect { .. }
            | Confirm::Firmware(_)
            | Confirm::FlashSuccess { .. } => Focus::ModalOk,
        };
        self.confirm = Some(prompt);
    }

    fn on_progress(&mut self, ev: Progress) {
        match ev {
            Progress::WaitingForAdb => {
                self.busy = Busy::WaitingForAdb(None);
                self.notice = None;
                self.progress = None;
                self.show_prompt(Confirm::WaitingForAdb {
                    since: Instant::now(),
                });
            }
            Progress::AdbChecked(status) => {
                status.log();
                self.busy = Busy::WaitingForAdb(Some(status));
            }
            Progress::WaitingForDevice { hint, wait } => {
                self.advanced = None;
                log::info!(target: SESSION, "{hint}");
                self.progress = None;
                self.notice = None;
                self.screen = Screen::Waiting;
                self.hints = vec![hint];
                self.reconnect = Some(wait);
                self.focus = Focus::BackToModels;
            }
            Progress::DeviceFound => {
                self.reconnect = None;
                self.screen = if self.identity.is_some() {
                    Screen::Main
                } else {
                    self.hints = vec![crate::hint_text(self.selected_model)];
                    Screen::Preparing
                };
                self.focus = match self.busy {
                    Busy::Restore => Focus::Restore,
                    Busy::RestoreStock => Focus::RestoreStock,
                    Busy::Jailbreak => Focus::Flash,
                    _ => Focus::TakeBackup,
                };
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
            Progress::PartitionStart {
                name,
                sectors: total,
            }
            | Progress::TransferStart { name, bytes: total } => {
                self.progress = Some(ActiveProgress {
                    label: name,
                    done: 0,
                    total,
                });
            }
            Progress::PartitionProgress { name, done, total }
            | Progress::TransferProgress { name, done, total } => {
                self.progress = Some(ActiveProgress {
                    label: name,
                    done,
                    total,
                });
            }
            Progress::PartitionDone { .. } | Progress::TransferDone { .. } => self.progress = None,
        }
    }
}
