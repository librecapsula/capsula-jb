use super::{BLUE, BOLD, DANGER, INK, MUTED, SUCCESS, View, WARNING, action, option, panel};
use crate::app::{App, Busy, DataMode, Focus};
use iced::widget::{column, container, row, space, text};
use iced::{Center, Fill, Right};
use jb_core::overlay::JailbreakStatus;
use jb_core::scenario::BackupState;

pub(super) fn view(app: &App) -> View<'_> {
    let identity = app.identity.as_ref().expect("connected speaker");
    let firmware = app.session.as_ref().and_then(|s| s.device_firmware());
    let status = match app.busy {
        Busy::InspectDevice if identity.restricted_loader => "Проверяем колонку…",
        Busy::InspectDevice if firmware.is_some() => "Проверяем джейлбрейк…",
        Busy::InspectDevice => "Читаем версию прошивки…",
        Busy::InspectBackup => "Проверяем бэкап…",
        Busy::Backup => "Снимаем бэкап…",
        Busy::Jailbreak => "Выполняем прошивку…",
        Busy::RestoreStock => "Восстанавливаем из OTA…",
        Busy::Restore => "Восстанавливаем…",
        Busy::WaitingForAdb => "Проверяем ADB и IP-адрес Wi-Fi…",
        Busy::None if app.needs_reconnect => "Готово",
        Busy::None if app.session.is_none() => "Сессия завершена",
        Busy::None => "Подключено",
    };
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
    } else if !identity.restricted_loader && app.busy != Busy::InspectDevice && !app.needs_reconnect
    {
        details = details.push(detail("/")).push(detail("Версия неизвестна"));
    }
    if identity.firstgen {
        details = details.push(detail("/")).push(detail("Первое поколение"));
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
    if let Some(jailbreak) = app.session.as_ref().and_then(|s| s.device_jailbreak())
        && !(identity.restricted_loader && jailbreak == JailbreakStatus::Unknown)
    {
        let color = match jailbreak {
            JailbreakStatus::Current => SUCCESS,
            JailbreakStatus::Different(_) | JailbreakStatus::Legacy => WARNING,
            JailbreakStatus::NotFound | JailbreakStatus::Unknown => MUTED,
        };
        device = device.push(text(jailbreak.to_string()).size(14).style(color.text()));
    }
    if app.needs_reconnect {
        device = device.push(
            text("Выберите следующее действие. Если потребуется подключение по USB, появится инструкция.")
                .size(14)
                .style(MUTED.text()),
        );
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
        (_, None) if app.incompatible_layout => {
            "Бэкап не подходит к штатной разметке этой Мини.".into()
        }
        (Some(BackupState::Complete { .. } | BackupState::Invalid { .. }), None) => {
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
    let restricted = app.restricted_loader();
    let mut info = column![text("Бэкап и восстановление").font(BOLD).size(18)].spacing(8);
    if restricted {
        info = info.push(
            text("Ограниченный загрузчик не позволяет снять бэкап или восстановить колонку.")
                .style(WARNING.text()),
        );
    }
    match &app.backup {
        None => info = info.push(text("Проверяем каталог…").style(MUTED.text())),
        Some(BackupState::None) if restricted => {}
        Some(BackupState::None) => {
            info = info.push(text("Бэкап пока не создан.").style(MUTED.text()));
            if !app.settings.no_backup {
                info = info.push(
                    text("При прошивке он создастся автоматически.")
                        .size(14)
                        .style(MUTED.text()),
                );
            }
            info = info.push(action(app, Focus::TakeBackup, "Снять бэкап", BLUE));
        }
        Some(BackupState::Incomplete) => {
            info = info.push(text("Бэкап не завершён.").style(WARNING.text()));
            if !restricted {
                info = info
                    .push(
                        text("При следующей попытке создадим новый с нуля.")
                            .size(14)
                            .style(MUTED.text()),
                    )
                    .push(action(app, Focus::TakeBackup, "Снять бэкап заново", BLUE));
            }
        }
        Some(BackupState::Invalid { dir, reason }) => {
            info = info.push(text("Бэкап не прошёл проверку.").style(DANGER.text()));
            if app.error.as_deref() != Some(reason.as_str()) {
                info = info.push(text(reason).size(14));
            }
            info = info.push(text(dir.display().to_string()).size(14).style(MUTED.text()));
            if !restricted {
                info = info.push(
                    text("Переместите папку в другое место, перезапустите программу и переподключите колонку.").size(14),
                );
            }
        }
        Some(BackupState::Complete { dir }) => {
            if matches!(app.busy, Busy::InspectDevice | Busy::InspectBackup) {
                info = info.push(text("Бэкап найден.").style(MUTED.text()));
            } else if app.incompatible_layout {
                info =
                    info.push(text("Бэкап не подходит к разметке колонки.").style(WARNING.text()));
            } else {
                let version = match app.session.as_ref().and_then(|s| s.backup_firmware()) {
                    Some(saved) => {
                        format!("Версия {} · слот {}", saved.fw_version, saved.active_slot)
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
                );
            }
            info = info.push(text(dir.display().to_string()).size(14).style(MUTED.text()));
            if restricted {
                info = info
                    .push(
                        text("Прошивка не изменит копию на компьютере.")
                            .size(14)
                            .style(MUTED.text()),
                    )
                    .push(action(
                        app,
                        Focus::DeleteBackup,
                        "Удалить локальную копию",
                        DANGER,
                    ));
            } else {
                info = info.push(
                    row![
                        action(app, Focus::Restore, "Восстановить", BLUE),
                        action(app, Focus::DeleteBackup, "Удалить", DANGER)
                    ]
                    .spacing(8),
                );
            }
        }
    }
    container(info).width(Fill).padding(20).style(panel).into()
}

fn settings(app: &App) -> View<'_> {
    let mut settings = column![
        text("Настройки прошивки").font(BOLD).size(18),
        option(
            app,
            Focus::SetFormat,
            "Форматировать раздел данных",
            app.settings.format_userdata
        ),
        option(
            app,
            Focus::SetNoBackup,
            "Не делать бэкап",
            app.settings.no_backup
        ),
    ]
    .spacing(10);
    let (effect, tone) = match app.data_mode() {
        DataMode::Preserve => ("Текущие данные на колонке сохранятся.", MUTED),
        DataMode::OptionsRequired => (
            "Для прошивки отметьте оба пункта. Все данные на колонке будут удалены.",
            WARNING,
        ),
        DataMode::Format => ("Данные на колонке будут удалены.", DANGER),
    };
    settings = settings.push(text(effect).style(tone.text()).size(14));
    settings = settings.push(
        column![
            action(app, Focus::Advanced, "Расширенные настройки", BLUE),
            action(app, Focus::Flash, "Прошить", BLUE),
        ]
        .spacing(8),
    );
    container(settings)
        .width(Fill)
        .padding(20)
        .style(panel)
        .into()
}
