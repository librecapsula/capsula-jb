//! Issue reports contain a structured summary and the masked session log.
mod mask;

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
    serial_prefix: Option<String>,
    mask: mask::LogMask,
    stage: Option<&'static str>,
    writing: bool,
    planned_write: bool,
    transfer: Option<(String, u64, u64)>,
    lines: VecDeque<String>,
    last_backup: Option<&'static str>,
    adb: Option<&'static str>,
}

impl Report {
    pub fn begin(&mut self, command: &Command) {
        self.stage = Some(match command {
            Command::Jailbreak(_) => "Прошивка",
            Command::CheckAdb => "Повторная проверка ADB",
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
            Event::DeviceConnected { identity } => {
                self.serial_prefix = mask::serial_prefix(&identity.serial).map(str::to_owned);
                self.mask.remember_serial(&identity.serial);
                if identity.restricted_loader {
                    "Подключено с ограниченным загрузчиком".into()
                } else {
                    "Колонка подключена".into()
                }
            }
            Event::AttentionRequested { .. } => "Обнаружен ограниченный загрузчик".into(),
            Event::ConnectFailed { .. } => "Ошибка подключения".into(),
            Event::BackupState(state) => {
                if let BackupState::Complete { dir } | BackupState::Invalid { dir, .. } = state {
                    self.mask.hide(&dir.to_string_lossy());
                }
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
            Event::Progress(Progress::AdbChecked(status)) => {
                self.adb = Some(adb_result(status));
                return;
            }
            Event::Finished(Ok(Some(outcome))) => format!(
                "Выполнено — {}, ADB={}",
                outcome.kind.label(),
                outcome.adb.as_ref().map_or("пропущен", adb_result)
            ),
            Event::Finished(Ok(None)) => format!("{stage} — {}", self.adb.unwrap_or("готово")),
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
            self.adb = None;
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

    pub fn text_with_log(&self, model: Model, client: &'static str, log: &str) -> String {
        let mut text = self.text(model, client);
        if !log.is_empty() {
            text.push_str("\n\nЖурнал сеанса\n");
            text.push_str(&self.mask.apply(log));
        }
        text
    }

    pub fn text(&self, model: Model, client: &'static str) -> String {
        let mut text = format!(
            "Capsula JB {} · {client} · {} · {} · {} · UTC\n{}",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
            crate::format::utc_now_iso(),
            model.name()
        );
        if let Some(prefix) = &self.serial_prefix {
            text.push_str(&format!(" · S/N {prefix}…"));
        }
        for line in &self.lines {
            text.push('\n');
            text.push_str(line);
        }
        text
    }
}

#[test]
fn report_keeps_only_a_safe_prefix_of_the_last_connected_speaker() {
    use crate::session::Identity;
    let mut report = Report::default();
    let model = Model::Capsula;
    for (serial, expected) in [
        ("01139EB3613ABD80", Some("01139E")),
        ("e5fe5a07c23ce39a", Some("e5fe5a")),
        ("ABC123", None),
        ("12345", None),
        ("", None),
        ("01234я567", None),
        ("ABC123\nsecret", None),
    ] {
        report.record(&Event::DeviceConnected {
            identity: Identity {
                serial: serial.into(),
                model,
                firstgen: false,
                restricted_loader: true,
            },
        });
        for _ in 0..101 {
            report.record(&Event::Progress(Progress::Verified {
                name: "boot_a".into(),
            }));
        }
        let text = report.text(model, "CLI");
        let device = text.lines().nth(1).unwrap();
        match expected {
            Some(prefix) => assert_eq!(device, format!("capsula · S/N {prefix}…")),
            None => assert_eq!(device, "capsula"),
        }
    }
}

fn adb_result(status: &AdbStatus) -> &'static str {
    match status {
        AdbStatus::Connected(_) => "есть IP",
        AdbStatus::NoIp { .. } => "нет IP",
        AdbStatus::Unavailable(_) => "недоступен",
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
