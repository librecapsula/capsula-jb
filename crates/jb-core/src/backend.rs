//! The platform contract. The session worker (jb-core `session`, used
//! by both the CLI and the GUI) connects the backend of the model the
//! user chose up front (the CLI `--model` flag, the GUI menu) and runs
//! the scenario through the [`Platform`] hooks of the same object.
//! A new platform = a new `jb-<name>` crate implementing both traits
//! plus an arm in the binary's platform dispatch (`for_model`).

use crate::progress::ProgressFn;
use crate::scenario::{BackupState, Platform};
use crate::session::Identity;
use anyhow::Result;
use std::time::Duration;

/// Stock Loader metadata can be visible even when the OS image is not.
#[derive(Debug, Clone)]
pub struct LoaderInfo {
    pub partitions: usize,
    pub data_bytes: u64,
    pub active_slot: crate::firmware::BootSlot,
    pub firmware: Option<crate::firmware::FirmwareInfo>,
}

/// An operation ended without a usable device. The GUI can start a new
/// connection, but must not replay a command that might have written data.
#[derive(Debug, thiserror::Error)]
#[error("устройство не подключено. Подключите колонку и повторите операцию")]
pub struct DeviceDisconnected;

/// The typed failure of a [`Backend::connect`]. [`ConnectError::Attention`]
/// is not an error: the platform needs the user's explicit consent for a
/// degraded flow (rockchip: the full backup is impossible — the first
/// generation, or a batch whose BootROM refuses our loader) and a device
/// re-entry. The worker shows the notice, waits for the device to appear
/// again and retries connect; the backend itself narrows what it accepts
/// after the attention. A [`ConnectError::Fatal`] is reported to the user
/// with an offer to re-enter the device and retry; a refusal ends the
/// run (nothing has been touched — the connect is identity-only).
#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    /// The user cancelled a device wait or its deadline expired. Do not
    /// turn this into another prompt or restart the wait under --yes.
    #[error(transparent)]
    WaitEnded(anyhow::Error),
    /// Show the notice, ask the user to continue; on `Proceed` wait for
    /// the device again and call connect once more.
    #[error("connect: требуется подтверждение пользователя")]
    Attention { notice: Vec<String> },
    /// Report the error and offer a device re-entry; on `Proceed` wait
    /// for the device again and call connect once more, on `Abort` end
    /// the run.
    #[error(transparent)]
    Fatal(#[from] anyhow::Error),
}

/// One supported speaker platform. `Send` because the session worker
/// owns the chosen backend on its own thread.
pub trait Backend: Platform + Send {
    fn inspect_loader(&mut self, _progress: ProgressFn) -> Result<LoaderInfo> {
        anyhow::bail!("Диагностика штатного загрузчика недоступна для этой модели.")
    }

    /// Short platform name (for the dispatch log line).
    fn name(&self) -> &'static str;

    /// Offline only. Does not use the live USB connection.
    fn firmware_reader(&self) -> crate::firmware::Reader;

    /// Offline view shared by the connected speaker and the CLI catalog.
    /// `parent` is the backup root for this model.
    fn backup_state_at(&self, parent: &std::path::Path, serial: &str) -> BackupState {
        self.backup_format().state(parent, serial)
    }

    /// Check an existing catalog entry without starting or resuming a dump.
    fn verify_backup(&self, entry: &crate::backup_catalog::BackupEntry) -> Result<()> {
        (self.backup_format().verify)(entry)
    }

    /// Prepare the selected platform once, before the first bus poll.
    /// Offline catalog operations never enter this hook.
    fn prepare_connection(&mut self) -> Result<()> {
        Ok(())
    }

    /// Is a device of this platform on the bus right now. The session
    /// worker waits for the selected model; the bus enumeration is
    /// the platform's business.
    fn present(&self) -> Result<bool>;

    /// The hint printed while the bus is empty (how to enter the
    /// download mode), if the platform has one.
    fn wait_hint(&self) -> Option<&str> {
        None
    }

    /// Bring the device into a working session and identify it: the
    /// speaker model, serial number, the first-gen
    /// flag. Identity-only — no dump, no writes; the backup is settled
    /// later by [`crate::scenario::Platform::ensure_backup`]. May take
    /// long (driver installs, a loader download into RAM); the worker
    /// announces it with [`crate::session::Event::Connecting`]. A
    /// [`ConnectError::Attention`] return asks the user to accept a
    /// degraded flow and re-enter the device.
    fn connect(
        &mut self,
        wait: Option<Duration>,
        progress: ProgressFn,
    ) -> Result<Identity, ConnectError>;
}
