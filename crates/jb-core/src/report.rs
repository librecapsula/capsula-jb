//! Public issue summary. Never copy free-form log lines, USB responses,
//! paths, network values, or nested error messages into this output.
use crate::backend::DeviceDisconnected;
use crate::backup::InvalidBackup;
use crate::firmware::{FirmwareError, RecoveryAvailable};
use crate::format::ts_ms;
use crate::model::Model;
use crate::progress::{AdbStatus, Progress, UserCancelled, WaitTimeout};
use crate::scenario::BackupState;
use crate::session::{Command, Event};
use std::collections::VecDeque;

#[derive(Default)]
pub struct Report {
    stage: Option<&'static str>,
    writing: bool,
    planned_write: bool,
    transfer: Option<(String, u64, u64)>,
    lines: VecDeque<String>,
    last_backup: Option<&'static str>,
}

impl Report {
    pub fn begin(&mut self, command: &Command) {
        self.stage = Some(match command {
            Command::Jailbreak(_) => "Прошивка",
            Command::InspectDevice => "Проверка колонки",
            Command::InspectBackup => "Проверка бэкапа",
            Command::Backup => "Снятие бэкапа",
            Command::Restore => "Восстановление из бэкапа",
            Command::RestoreStock => "Восстановление из OTA",
        });
        self.planned_write = matches!(
            command,
            Command::Jailbreak(_) | Command::Restore | Command::RestoreStock
        );
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    pub fn record(&mut self, event: &Event) {
        let stage = self.stage.unwrap_or("Подключение");
        let line = match event {
            Event::WaitingForDevice { .. } => "Ожидание USB".into(),
            Event::Connecting => {
                self.last_backup = None;
                "Подключение".into()
            }
            Event::DeviceConnected { identity } => format!(
                "Подключено, ограниченный загрузчик={}",
                identity.restricted_loader
            ),
            Event::AttentionRequested { .. } => "Обнаружен ограниченный загрузчик".into(),
            Event::ConnectFailed { .. } => "Ошибка подключения".into(),
            Event::BackupState(state) => {
                let kind = match state {
                    BackupState::None => "нет",
                    BackupState::Incomplete => "не завершён",
                    BackupState::Invalid { .. } => "ошибка проверки",
                    BackupState::Complete { .. } => "полный",
                };
                if self.last_backup.replace(kind) == Some(kind) {
                    return;
                }
                format!("Бэкап — {kind}")
            }
            Event::ConfirmRequested { plan, .. } => format!("План — {}", plan.summary()),
            Event::Progress(Progress::TransferStart { name, bytes }) => {
                self.transfer = Some((transfer_label(name), 0, *bytes));
                return;
            }
            Event::Progress(Progress::TransferProgress { name, done, total }) => {
                let transfer = self
                    .transfer
                    .get_or_insert_with(|| (transfer_label(name), 0, *total));
                transfer.1 = *done;
                transfer.2 = *total;
                return;
            }
            Event::Progress(Progress::TransferDone { .. }) => {
                self.transfer = None;
                return;
            }
            Event::Progress(Progress::WriteStarted { name }) => {
                self.writing = true;
                format!("Запись {}", partition(name))
            }
            Event::Progress(Progress::VerifyStarted { name }) => {
                format!("Проверка {}", partition(name))
            }
            Event::Progress(Progress::Verified { name }) => format!("Проверен {}", partition(name)),
            Event::Progress(Progress::Unverified { name }) => {
                format!("Недоступна проверка {}", partition(name))
            }
            Event::Progress(Progress::WaitingForDevice { .. }) => {
                format!("{stage} — переподключение")
            }
            Event::Finished(Ok(Some(outcome))) => format!(
                "Выполнено — {}, ADB={}",
                outcome.kind.label(),
                match outcome.adb {
                    Some(AdbStatus::Connected(_)) => "есть IP",
                    Some(AdbStatus::NoIp { .. }) => "нет IP",
                    Some(AdbStatus::Unavailable(_)) => "недоступен",
                    None => "пропущен",
                }
            ),
            Event::Finished(Ok(None)) => format!("{stage} — готово"),
            Event::Finished(Err(error)) => {
                let reason = if error.is::<DeviceDisconnected>() {
                    "потеря USB"
                } else if error.is::<WaitTimeout>() {
                    "истёк срок ожидания USB"
                } else if error.is::<UserCancelled>() {
                    "отмена"
                } else if !self.writing && error.is::<RecoveryAvailable>() {
                    "доступно восстановление разметки"
                } else if error.is::<crate::backup::IncompatibleLayout>() {
                    "несовместимая разметка"
                } else if error.is::<InvalidBackup>() {
                    "ошибка проверки бэкапа"
                } else if error.is::<FirmwareError>() {
                    "ошибка проверки прошивки"
                } else {
                    "ошибка"
                };
                let mut line = format!("{stage} — {reason}");
                if self.writing {
                    line.push_str(", возможна частичная запись");
                } else if self.planned_write {
                    line.push_str(", запись не началась");
                }
                if let Some(io) = error.downcast_ref::<std::io::Error>() {
                    line.push_str(&format!(", {:?}", io.kind()));
                    if let Some(code) = io.raw_os_error() {
                        line.push_str(&format!(", код ОС {code}"));
                    }
                }
                line
            }
            _ => return,
        };
        let mut line = format!("{} {line}", ts_ms());
        if let Some((label, done, total)) = &self.transfer
            && matches!(
                event,
                Event::Progress(Progress::WaitingForDevice { .. }) | Event::Finished(Err(_))
            )
        {
            if !self.writing {
                line.push_str(&format!(", {label}"));
            }
            line.push_str(&format!(", {done}/{total} байт"));
        }
        if matches!(event, Event::Finished(_)) {
            self.transfer = None;
            self.stage = None;
            self.writing = false;
            self.planned_write = false;
        }
        self.lines.push_back(line);
        if self.lines.len() > 100 {
            self.lines.pop_front();
        }
    }

    pub fn text(&self, model: Model, client: &'static str) -> String {
        let mut text = format!(
            "Capsula JB {} · {client} · {} · {} · {} · {} · UTC",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
            model.name(),
            crate::format::utc_now_iso()
        );
        for line in &self.lines {
            text.push('\n');
            text.push_str(line);
        }
        text
    }
}

fn transfer_label(label: &str) -> String {
    if label == format!("Загрузка {}", crate::firmware::REQUIRED_VERSION) {
        "загрузка OTA".into()
    } else {
        format!(
            "чтение {}",
            partition(label.strip_prefix("чтение ").unwrap_or(label))
        )
    }
}

// The name may originate in a backup or on a device.
fn partition(name: &str) -> &str {
    match name {
        "data" | "userdata" | "system_a" | "system_b" | "boot_a" | "boot_b" | "vbmeta_a"
        | "vbmeta_b" | "misc" | "gpt" | "idblock" | "tpl" | "bootloader" | "uboot" | "trust"
        | "U-Boot env" => name,
        _ => "другого раздела",
    }
}
