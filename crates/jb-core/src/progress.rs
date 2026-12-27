//! Progress events for the CLI/GUI. The domain emits them; the UI
//! renders them (jb-cli renders step lines through the unified logger
//! and partitions/transfers as indicatif bars).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// A separate cancellation gate for each wait inside an operation.
/// A late click cannot cancel a later wait or an already resumed transfer.
#[derive(Debug, Clone)]
pub struct DeviceWait(Arc<AtomicBool>);

impl DeviceWait {
    pub fn begin(hint: &str, progress: ProgressFn) -> Self {
        let wait = Self(Arc::new(AtomicBool::new(true)));
        progress(Progress::WaitingForDevice {
            hint: hint.to_owned(),
            wait: wait.clone(),
        });
        wait
    }

    pub fn cancel(&self) -> bool {
        self.0.swap(false, Ordering::SeqCst)
    }

    pub fn check(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.0.load(Ordering::SeqCst), "прервано пользователем");
        Ok(())
    }

    pub fn finish(self, progress: ProgressFn) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.0.swap(false, Ordering::SeqCst),
            "прервано пользователем"
        );
        progress(Progress::DeviceFound);
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub enum Progress {
    /// The current operation is waiting for manual device re-entry.
    WaitingForDevice {
        hint: String,
        wait: DeviceWait,
    },
    DeviceFound,
    /// All writes and the reboot command are complete. Only USB polling remains.
    WaitingForAdb,
    /// A human-readable progress line.
    Step(String),
    PartitionStart {
        name: String,
        sectors: u64,
    },
    PartitionProgress {
        name: String,
        done: u64,
        total: u64,
    },
    PartitionDone {
        name: String,
    },
    /// A byte-oriented transfer (amlogic streams: partition capture,
    /// full NAND dump, partition write) — the same shape as the
    /// Partition* events, in bytes instead of sectors.
    TransferStart {
        name: String,
        bytes: u64,
    },
    TransferProgress {
        name: String,
        done: u64,
        total: u64,
    },
    TransferDone {
        name: String,
    },
}

pub type ProgressFn<'a> = &'a dyn Fn(Progress);
