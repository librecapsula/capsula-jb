//! Progress events for the CLI/GUI. The domain emits them; the UI
//! renders them (jb-cli renders step lines through the unified logger
//! and partitions/transfers as indicatif bars).

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// A declined prompt or cancelled wait. A timeout is a separate failure.
#[derive(Debug, thiserror::Error)]
#[error("прервано пользователем")]
pub struct UserCancelled;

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
        anyhow::ensure!(self.0.load(Ordering::SeqCst), UserCancelled);
        Ok(())
    }

    pub fn finish(self, progress: ProgressFn) -> anyhow::Result<()> {
        anyhow::ensure!(self.0.swap(false, Ordering::SeqCst), UserCancelled);
        progress(Progress::DeviceFound);
        Ok(())
    }
}

/// Diagnostics after a successful write. A saved network can supply an
/// address even if the user did not provide a new profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdbStatus {
    Connected(Ipv4Addr),
    NoIp { wifi_requested: bool },
    Unavailable(String),
}

impl AdbStatus {
    pub const WIFI_HINT: &str = "Для подключения к adb по WiFi на компьютере в той же сети откройте терминал и выполните обе команды. Нужен adb из Android SDK Platform-Tools.";

    /// Select the network transport explicitly. USB can still be connected.
    pub fn wifi_commands(ip: Ipv4Addr) -> [String; 2] {
        let address = format!("{ip}:5555");
        [
            format!("adb connect {address}"),
            format!("adb -s {address} shell"),
        ]
    }

    pub fn warning(&self) -> Option<&str> {
        match self {
            Self::Unavailable(reason) => Some(reason),
            Self::NoIp {
                wifi_requested: true,
            } => Some("Не удалось получить IP-адрес Wi-Fi. Проверьте подключение колонки к сети."),
            _ => None,
        }
    }

    pub fn log(&self) {
        match self {
            Self::Connected(ip) => {
                log::info!("ADB по USB работает. IP-адрес Wi-Fi: {ip}");
                log::info!("{}", Self::WIFI_HINT);
                for command in Self::wifi_commands(*ip) {
                    log::info!("{command}");
                }
            }
            Self::NoIp {
                wifi_requested: true,
            } => log::info!("ADB по USB работает."),
            Self::NoIp {
                wifi_requested: false,
            } => log::info!("ADB по USB работает. IP-адрес Wi-Fi пока неизвестен."),
            Self::Unavailable(_) => {}
        }
        if let Some(message) = self.warning() {
            log::warn!("{message}");
        }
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
    /// All writes and the reboot command are complete. It is safe to quit.
    WaitingForAdb,
    AdbChecked(AdbStatus),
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
