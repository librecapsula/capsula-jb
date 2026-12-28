//! Screen transitions and the UI side of the session protocol.
mod input;
mod journal;
#[cfg(test)]
mod tests;

pub use input::{Focus, Message};

use crate::logger::SESSION;
use jb_core::backend::{Backend, DeviceDisconnected};
use jb_core::firmware::FirmwareError;
use jb_core::model::Model;
use jb_core::progress::{DeviceWait, Progress};
use jb_core::scenario::{Params, WritePlan};
use jb_core::session::{Event, Identity, Session};
use journal::Journal;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Sender, TryRecvError};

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
    WaitingForAdb,
    InspectBackup,
    Backup,
    Restore,
}

/// The connected column's backup situation (mirrored from
/// [`jb_core::scenario::BackupState`] with the directory kept for
/// delete).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackupSnapshot {
    Unknown,
    None,
    Incomplete { resumable: bool },
    Verified { dir: PathBuf },
    Unusable { dir: PathBuf, why: Vec<String> },
}

impl BackupSnapshot {
    pub fn dir(&self) -> Option<&Path> {
        match self {
            BackupSnapshot::Verified { dir } | BackupSnapshot::Unusable { dir, .. } => Some(dir),
            _ => None,
        }
    }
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
    /// Local: offer to exit or inspect the journal after flashing.
    FlashSuccess { adb_confirmed: bool },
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
            Confirm::Firmware(_) | Confirm::DeleteBackup { .. } | Confirm::FlashSuccess { .. } => {}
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
    pub backup: BackupSnapshot,
    pub settings: Params,
    pub busy: Busy,
    /// A successful flash or restore consumed the device session.
    pub done: bool,
    pub progress: Option<ActiveProgress>,

    pub confirm: Option<Confirm>,
    pub error: Option<String>,
    pub notice: Option<String>,

    pub journal: Journal,
    pub focus: Focus,
}

impl App {
    pub fn new(for_model: fn(Model) -> Box<dyn Backend>) -> Self {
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
            backup: BackupSnapshot::Unknown,
            settings: Params::default(),
            busy: Busy::None,
            done: false,
            progress: None,
            confirm: None,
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
                // The worker polls only the chosen model's backend, so
                // the identity is that model by construction — no
                // switching.
                self.identity = Some(identity);
                self.screen = Screen::Main;
                self.focus = Focus::TakeBackup;
                self.done = false;
                self.progress = None;
            }
            Event::BackupState(state) => {
                use jb_core::scenario::BackupState;
                let inspect = self.backup == BackupSnapshot::Unknown
                    && matches!(state, BackupState::Verified { .. })
                    && self.busy == Busy::None;
                self.backup = match state {
                    BackupState::None => BackupSnapshot::None,
                    BackupState::Incomplete { resumable } => {
                        BackupSnapshot::Incomplete { resumable }
                    }
                    BackupState::Verified { dir } => BackupSnapshot::Verified { dir },
                    BackupState::Unusable { dir, why } => BackupSnapshot::Unusable { dir, why },
                };
                if inspect {
                    // The initial catalog lookup only read the manifest.
                    // Check the existing backup without starting a capture.
                    self.busy = Busy::InspectBackup;
                    self.session()
                        .command(jb_core::session::Command::InspectBackup);
                }
                if !self.enabled(self.focus) && !self.done {
                    self.focus = if self.backup.dir().is_some() {
                        Focus::Restore
                    } else {
                        Focus::TakeBackup
                    };
                }
            }
            Event::Progress(ev) => self.on_progress(ev),
            Event::ConfirmRequested { plan, reply } => {
                self.confirm = Some(Confirm::Write { plan, reply });
                // Enter must not approve a write by accident.
                self.focus = Focus::ModalCancel;
            }
            Event::AttentionRequested { notice, reply } => {
                // Degraded flow (first generation): the worker blocks
                // on the answer. Behind the modal the waiting screen
                // shows the loader-mode hints — after "continue" the
                // column has to re-enter 330d.
                self.screen = Screen::Waiting;
                self.confirm = Some(Confirm::Firstgen { notice, reply });
                self.focus = Focus::ModalOk;
            }
            Event::ConnectFailed { why, reply } => {
                self.reconnect = None;
                // The connect died on a device-state problem; the same
                // settlement as the first-gen modal: behind it the
                // waiting screen shows the hints — after "continue"
                // the worker waits for the column again.
                self.screen = Screen::Waiting;
                self.confirm = Some(Confirm::Reconnect { why, reply });
                self.focus = Focus::ModalOk;
            }
            Event::Finished(result) => {
                let finished = std::mem::replace(&mut self.busy, Busy::None);
                self.write_confirmed = false;
                if self.reconnect.take().is_some() && self.identity.is_some() {
                    self.screen = Screen::Main;
                }
                self.progress = None;
                self.notice = None;
                match result {
                    Ok(()) if matches!(finished, Busy::Jailbreak | Busy::WaitingForAdb) => {
                        self.done = true;
                        self.confirm = Some(Confirm::FlashSuccess {
                            adb_confirmed: finished == Busy::WaitingForAdb,
                        });
                        self.focus = Focus::ModalOk;
                    }
                    Ok(()) if finished == Busy::Restore => self.done = true,
                    // The following BackupState reports whether the capture is complete.
                    Ok(()) => {}
                    Err(e) if e.is::<FirmwareError>() => {
                        self.show_firmware_alert(e.downcast::<FirmwareError>().unwrap());
                    }
                    Err(e) if finished == Busy::WaitingForAdb => {
                        // The write already happened. Never retry it on the stale session.
                        self.session = None;
                        self.report_error(format!("{e:#}"));
                    }
                    Err(e) if e.is::<DeviceDisconnected>() => {
                        log::warn!(target: SESSION, "{e:#}");
                        self.error = None;
                        self.wait_for_device();
                    }
                    Err(e) => self.report_error(format!("{e:#}")),
                }
            }
        }
    }

    fn show_firmware_alert(&mut self, reason: FirmwareError) {
        self.confirm = Some(Confirm::Firmware(reason));
        self.focus = Focus::ModalOk;
    }

    fn on_progress(&mut self, ev: Progress) {
        match ev {
            Progress::WaitingForAdb => {
                self.busy = Busy::WaitingForAdb;
                self.notice = None;
                self.progress = None;
            }
            Progress::WaitingForDevice { hint, wait } => {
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
