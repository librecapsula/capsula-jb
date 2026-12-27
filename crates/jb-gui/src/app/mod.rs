//! Screen transitions and the UI side of the session protocol.
mod input;
#[cfg(test)]
mod tests;

pub use input::{Focus, Message};

use jb_core::backend::Backend;
use jb_core::model::Model;
use jb_core::progress::Progress;
use jb_core::scenario::{Params, WritePlan};
use jb_core::session::{Event, Identity, Session};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Sender, TryRecvError};

/// Log lines kept in the pane.
const LOG_CAP: usize = 2000;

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
            Confirm::DeleteBackup { .. } => {}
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

    pub identity: Option<Identity>,
    pub backup: BackupSnapshot,
    pub settings: Params,
    pub busy: Busy,
    /// A jailbreak/restore finished OK — the column is rebooting, no
    /// further operations make sense until a reconnect.
    pub done: bool,
    pub progress: Option<ActiveProgress>,

    pub confirm: Option<Confirm>,
    pub error: Option<String>,
    pub notice: Option<String>,

    pub logs: String,
    log_lengths: VecDeque<usize>,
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
            identity: None,
            backup: BackupSnapshot::Unknown,
            settings: Params::default(),
            busy: Busy::None,
            done: false,
            progress: None,
            confirm: None,
            error: None,
            notice: None,
            logs: String::new(),
            log_lengths: VecDeque::new(),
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
                    self.error.get_or_insert_with(|| {
                        "Сессия завершилась. Перезапустите программу.".into()
                    });
                }
            }
        }
    }

    /// Keep a ready-to-render string. With verbose logging a tick can
    /// contain many records, so trim once and never rejoin on redraw.
    pub fn extend_logs(&mut self, records: impl Iterator<Item = String>) {
        let mut trim = 0;
        for line in records {
            self.logs.push_str(&line);
            self.logs.push('\n');
            self.log_lengths.push_back(line.len() + 1);
            if self.log_lengths.len() > LOG_CAP {
                trim += self.log_lengths.pop_front().unwrap();
            }
        }
        if trim > 0 {
            self.logs.drain(..trim);
        }
    }

    pub fn on_session_event(&mut self, ev: Event) {
        match ev {
            Event::WaitingForDevice { hints } => {
                if self.screen == Screen::Waiting && !hints.is_empty() {
                    self.hints = hints;
                }
            }
            Event::Connecting => {
                // a device is on the bus — the bring-up runs on the
                // worker; keep Main (a reconnect never happens past
                // it) and stay put otherwise
                if self.screen != Screen::Main {
                    self.screen = Screen::Preparing;
                }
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
                self.backup = match state {
                    BackupState::None => BackupSnapshot::None,
                    BackupState::Verified { dir } => BackupSnapshot::Verified { dir },
                    BackupState::Unusable { dir, why } => BackupSnapshot::Unusable { dir, why },
                };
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
                self.progress = None;
                self.notice = None;
                match result {
                    Ok(()) if matches!(finished, Busy::Jailbreak | Busy::Restore) => {
                        // The speaker is rebooting. The session is stale.
                        self.done = true;
                    }
                    Ok(()) => self.notice = Some("Бэкап готов.".into()),
                    Err(e) => self.error = Some(format!("{e:#}")),
                }
            }
        }
    }

    fn on_progress(&mut self, ev: Progress) {
        match ev {
            // A step is a log record like any other: route it through
            // the `log` facade so the bridge formats it with the
            // timestamp/level prefix — the same single path as the
            // domain crates' messages (a raw log entry here would show
            // up in the pane without the prefix).
            Progress::Step(msg) => {
                self.progress = None;
                log::info!("{msg}");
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
