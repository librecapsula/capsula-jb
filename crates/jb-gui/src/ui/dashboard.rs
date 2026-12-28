use super::{BLUE, BOLD, DANGER, INK, MUTED, SUCCESS, View, WARNING, action, panel};
use crate::app::{App, Busy, Focus, Message};
use iced::widget::{checkbox, column, container, row, space, text};
use iced::{Center, Fill, Right};
use jb_core::firmware::BootSlot;
use jb_core::scenario::BackupState;

pub(super) fn view(app: &App) -> View<'_> {
    let identity = app.identity.as_ref().expect("connected speaker");
    let status = match app.busy {
        Busy::InspectBackup => "Проверяем бэкап…",
        Busy::Backup => "Снимаем бэкап…",
        Busy::Jailbreak => "Выполняем прошивку…",
        Busy::Restore => "Восстанавливаем…",
        Busy::WaitingForAdb => "Ждём стабильного подключения ADB…",
        Busy::None if app.done => "Готово",
        Busy::None if app.session.is_none() => "Сессия завершена",
        Busy::None => "Подключено",
    };
    let firmware = app.session.as_ref().and_then(|s| s.firmware());
    let slot = firmware.as_ref().map(|info| info.active_slot);
    let detail = |value| text(value).size(14).style(MUTED.text());
    let mut details = row![detail(identity.key.as_str())]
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
            .push(text(info.fw_version).size(14).style(color.text()));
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
    if slot.is_none()
        && app
            .session
            .as_ref()
            .is_some_and(|s| s.check_firmware().is_err())
    {
        device = device.push(text("Версия прошивки в бэкапе неизвестна.").style(WARNING.text()));
    }
    if identity.firstgen {
        device =
            device.push(text("Первое поколение. Полный бэкап невозможен.").style(WARNING.text()));
    }
    for caveat in &identity.caveats {
        device = device.push(text(caveat).size(14).style(WARNING.text()));
    }
    column![device, row![backups(app, slot), settings(app)].spacing(16),]
        .spacing(14)
        .width(Fill)
        .into()
}

fn backups(app: &App, slot: Option<BootSlot>) -> View<'_> {
    let mut heading = row![text("Бэкап колонки").font(BOLD).size(18)].align_y(Center);
    if let Some(slot) = slot {
        heading = heading
            .push(space::horizontal())
            .push(text(format!("Слот {slot}")).size(14).style(MUTED.text()));
    }
    let mut info = column![heading].spacing(6);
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
            info = info.push(text("Полный бэкап").style(SUCCESS.text()))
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
