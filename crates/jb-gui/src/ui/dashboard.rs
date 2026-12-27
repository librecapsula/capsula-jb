use super::{BLUE, BOLD, DANGER, INK, MUTED, SUCCESS, View, WARNING, action, panel};
use crate::app::{App, BackupSnapshot, Busy, Focus, Message};
use iced::widget::{checkbox, column, container, row, space, text};
use iced::{Center, Fill};

pub(super) fn view(app: &App) -> View<'_> {
    let identity = app.identity.as_ref().expect("connected speaker");
    let status = match app.busy {
        Busy::Backup => "Снимаем бэкап…",
        Busy::Jailbreak => "Выполняем прошивку…",
        Busy::Restore => "Восстанавливаем…",
        Busy::WaitingForAdb => "Ждём стабильного подключения ADB…",
        Busy::None if app.done => "Готово",
        Busy::None if app.session.is_none() => "Сессия завершена",
        Busy::None => "Подключено",
    };
    let mut device = column![
        row![
            text(identity.model.label()).size(22).font(BOLD),
            text(&identity.key).style(MUTED.text()).size(15),
            space::horizontal(),
            text(status)
                .style(
                    (if app.busy == Busy::None {
                        SUCCESS
                    } else {
                        BLUE
                    })
                    .text()
                )
                .size(15),
        ]
        .spacing(12)
        .align_y(Center)
    ]
    .spacing(6);
    if identity.firstgen {
        device =
            device.push(text("Первое поколение. Полный бэкап невозможен.").style(WARNING.text()));
    }
    for caveat in &identity.caveats {
        device = device.push(text(caveat).size(14).style(WARNING.text()));
    }
    column![device, row![backups(app), settings(app)].spacing(16),]
        .spacing(14)
        .width(Fill)
        .into()
}

fn backups(app: &App) -> View<'_> {
    let mut info = column![text("Бэкап колонки").font(BOLD).size(18)].spacing(6);
    match &app.backup {
        BackupSnapshot::Unknown => info = info.push(text("Проверяем каталог…").style(MUTED.text())),
        BackupSnapshot::None => {
            info = info.push(text("Бэкап пока не создан.").style(MUTED.text()));
            if !app.settings.no_backup {
                info = info.push(
                    text("При прошивке он создастся автоматически.")
                        .size(14)
                        .style(MUTED.text()),
                );
            }
        }
        BackupSnapshot::Incomplete { resumable } => {
            let hint = if *resumable {
                "При следующей попытке чтение продолжится с места остановки."
            } else {
                "Снимите бэкап заново. Файлы неудачной попытки сохранятся отдельно."
            };
            info = info
                .push(text("Бэкап не создан.").style(WARNING.text()))
                .push(text(hint).size(14).style(MUTED.text()));
        }
        BackupSnapshot::Verified { .. } => {
            info = info.push(text("Полный бэкап").style(SUCCESS.text()))
        }
        BackupSnapshot::Unusable { why, .. } => {
            info = info.push(text("Бэкап с ограничениями").style(WARNING.text()));
            for reason in why {
                info = info.push(text(reason).size(14).style(WARNING.text()));
            }
        }
    }
    if let Some(dir) = app.backup.dir() {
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
