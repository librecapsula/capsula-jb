use super::{BLUE, BOLD, DANGER, INK, MUTED, SUCCESS, View, WARNING, action, panel};
use crate::app::{App, Busy, Focus, Message};
use iced::widget::{checkbox, column, container, row, space, text};
use iced::{Center, Fill, Right};
use jb_core::scenario::BackupState;

pub(super) fn view(app: &App) -> View<'_> {
    let identity = app.identity.as_ref().expect("connected speaker");
    let status = match app.busy {
        Busy::InspectDevice => "Читаем версию прошивки…",
        Busy::InspectBackup => "Проверяем бэкап…",
        Busy::Backup => "Снимаем бэкап…",
        Busy::Jailbreak => "Выполняем прошивку…",
        Busy::RestoreStock => "Восстанавливаем из OTA…",
        Busy::Restore => "Восстанавливаем…",
        Busy::WaitingForAdb => "Ждём стабильного подключения ADB…",
        Busy::None if app.needs_reconnect => "Готово",
        Busy::None if app.session.is_none() => "Сессия завершена",
        Busy::None => "Подключено",
    };
    let firmware = app.session.as_ref().and_then(|s| s.device_firmware());
    let detail = |value| text(value).size(14).style(MUTED.text());
    let mut details = row![detail("S/N"), detail(identity.serial.as_str())]
        .spacing(6)
        .align_y(Center);
    if let Some(info) = firmware {
        let color = if info.check_version().is_ok() {
            INK
        } else {
            WARNING
        };
        details = details
            .push(detail("/"))
            .push(text(info.platform).size(14).style(MUTED.text()))
            .push(detail("/"))
            .push(text(info.fw_version).size(14).style(color.text()))
            .push(
                text(format!("· слот {}", info.active_slot))
                    .size(14)
                    .style(MUTED.text()),
            );
    } else if app.busy != Busy::InspectDevice && !app.needs_reconnect {
        details = details.push(detail("/")).push(detail("Версия неизвестна"));
    }
    let mut device = column![
        row![
            text(identity.model.label()).size(20).font(BOLD),
            details,
            text(status)
                .width(Fill)
                .align_x(Right)
                .style(
                    (if app.busy == Busy::None {
                        SUCCESS
                    } else {
                        BLUE
                    })
                    .text()
                )
                .size(14),
        ]
        .spacing(12)
        .align_y(Center)
    ]
    .spacing(6);
    if app.needs_reconnect {
        device = device.push(
            text("Выберите следующее действие. Если потребуется подключение по USB, появится инструкция.")
                .size(14)
                .style(MUTED.text()),
        );
    }
    if identity.firstgen {
        device =
            device.push(text("Первое поколение. Полный бэкап невозможен.").style(WARNING.text()));
    }
    for caveat in &identity.caveats {
        device = device.push(text(caveat).size(14).style(WARNING.text()));
    }
    if let Some(offer) = &app.recovery {
        device = device.push(text(offer.to_string()).style(WARNING.text()))
            .push(text("Оба варианта вернут штатную разметку и заменят текущую систему и данные на колонке.").size(14));
    }
    let actions = if app.recovery.is_some() {
        recovery(app)
    } else {
        row![backups(app), settings(app)].spacing(16).into()
    };
    column![device, actions].spacing(14).width(Fill).into()
}

fn recovery(app: &App) -> View<'_> {
    let details = match (&app.backup, &app.recovery_backup_version) {
        (Some(BackupState::Complete { .. }), Some(version)) => {
            format!(
                "Версия прошивки в бэкапе — {version}. Вернутся оба слота и данные на момент захвата."
            )
        }
        (Some(BackupState::Complete { .. }), None) if app.busy == Busy::InspectBackup => {
            "Проверяем образы, разметку и контрольные суммы…".into()
        }
        (Some(BackupState::Complete { .. }), None) => {
            "Бэкап не прошёл проверку для восстановления обоих слотов.".into()
        }
        _ => "Полного бэкапа этой колонки нет.".into(),
    };
    let choice = |title, description: String, focus, label, color| {
        container(
            column![
                text(title).font(BOLD).size(18),
                text(description).size(15),
                action(app, focus, label, color),
            ]
            .spacing(14),
        )
        .width(Fill)
        .padding(20)
        .style(panel)
    };
    row![
        choice("Система и данные из бэкапа", details,
            Focus::Restore, "Восстановить из бэкапа…", BLUE),
        choice("Чистая система из OTA",
            format!("Прошивка {} в обоих слотах. Данные на колонке будут удалены. Локальный бэкап сохранится.", jb_core::firmware::REQUIRED_VERSION),
            Focus::RestoreStock, "Восстановить из OTA…", DANGER),
    ].spacing(16).into()
}

fn backups(app: &App) -> View<'_> {
    let mut info = column![text("Бэкап колонки").font(BOLD).size(18)].spacing(6);
    match &app.backup {
        None => info = info.push(text("Проверяем каталог…").style(MUTED.text())),
        Some(BackupState::None) => {
            info = info.push(text("Бэкап пока не создан.").style(MUTED.text()));
            if !app.settings.no_backup {
                info = info.push(
                    text("При прошивке он создастся автоматически.")
                        .size(14)
                        .style(MUTED.text()),
                );
            }
        }
        Some(BackupState::Incomplete { resumable }) => {
            let hint = if *resumable {
                "При следующей попытке чтение продолжится с места остановки."
            } else {
                "Снимите бэкап заново. Файлы неудачной попытки сохранятся отдельно."
            };
            info = info
                .push(text("Бэкап не создан.").style(WARNING.text()))
                .push(text(hint).size(14).style(MUTED.text()));
        }
        Some(BackupState::Complete { .. }) => {
            let version = match app.session.as_ref().and_then(|s| s.backup_firmware()) {
                Some(saved) => format!("Версия {} · слот {}", saved.fw_version, saved.active_slot),
                None if matches!(app.busy, Busy::InspectDevice | Busy::InspectBackup) => {
                    "Проверка…".into()
                }
                None => "Версия неизвестна".into(),
            };
            info = info.push(
                row![
                    text("Полный бэкап").style(SUCCESS.text()),
                    space::horizontal(),
                    text(version).size(14).style(MUTED.text())
                ]
                .align_y(Center),
            )
        }
        Some(BackupState::Partial { why, .. }) => {
            info = info.push(text("Бэкап с ограничениями").style(WARNING.text()));
            for reason in why {
                info = info.push(text(reason).size(14).style(WARNING.text()));
            }
        }
    }
    if let Some(dir) = app.backup_dir() {
        info = info.push(text(dir.display().to_string()).size(14).style(MUTED.text()));
    }
    let actions = column![
        action(app, Focus::TakeBackup, "Снять бэкап", BLUE),
        row![
            action(app, Focus::Restore, "Восстановить", BLUE),
            action(app, Focus::DeleteBackup, "Удалить", DANGER),
        ]
        .spacing(8),
    ]
    .spacing(8);
    container(column![info, actions].spacing(18))
        .width(Fill)
        .padding(20)
        .style(panel)
        .into()
}

fn settings(app: &App) -> View<'_> {
    let option = |focus, label: &'static str, checked| {
        checkbox(checked)
            .label(label)
            .size(19)
            .spacing(10)
            .text_size(15)
            .on_toggle_maybe(
                app.enabled(focus)
                    .then_some(move |_| Message::Activate(focus)),
            )
            .style(move |theme, state| {
                let mut style = checkbox::primary(theme, state);
                if app.focus == focus && app.enabled(focus) {
                    style.border = style.border.color(INK.get(theme)).width(2);
                }
                style
            })
    };
    let mut settings = column![
        text("Настройки прошивки").font(BOLD).size(18),
        option(
            Focus::SetAdbd,
            "Включить ADB по USB и Wi-Fi",
            app.settings.adbd
        ),
        option(
            Focus::SetFormat,
            "Форматировать раздел данных",
            app.settings.format_userdata
        ),
        option(
            Focus::SetNoBackup,
            "Пропустить бэкап",
            app.settings.no_backup
        ),
    ]
    .spacing(13);
    if app.settings.format_userdata || app.settings.no_backup {
        settings = settings.push(
            text("Данные на колонке будут удалены.")
                .style(DANGER.text())
                .size(14),
        );
    }
    settings = settings.push(action(app, Focus::Flash, "Прошить", BLUE));
    container(settings)
        .width(Fill)
        .padding(20)
        .style(panel)
        .into()
}
