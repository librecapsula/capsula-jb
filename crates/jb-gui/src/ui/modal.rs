use super::{BLUE, BOLD, DANGER, MUTED, SUCCESS, View, action, panel};
use crate::app::{App, Confirm, Focus};
use iced::Fill;
use iced::widget::{column, container, row, scrollable, text};
use jb_core::format::humansize;
use jb_core::scenario::WriteKind;

pub(super) fn view<'a>(app: &App, prompt: &'a Confirm) -> View<'a> {
    let (title, body, accept, accent) = match prompt {
        Confirm::Firmware(reason) => (
            match reason {
                jb_core::firmware::FirmwareError::Incompatible(_) => {
                    "Для обновления включите бэкап"
                }
                jb_core::firmware::FirmwareError::Unknown => "Версия прошивки неизвестна",
            },
            column![
                text(reason.to_string()),
                text("Запись на колонку не началась.").style(MUTED.text()),
            ]
            .spacing(12),
            "Понятно",
            BLUE,
        ),
        Confirm::FlashSuccess { adb_confirmed } => (
            "Прошивка успешно завершена",
            column![text(if *adb_confirmed {
                "Колонка перезагрузилась. Подключение ADB по USB стабильно."
            } else {
                "Колонка перезагружается. Проверка ADB отключена."
            })],
            "Закрыть программу",
            SUCCESS,
        ),
        Confirm::Write { plan, .. } => {
            let mut body = column![].spacing(12);
            if let Some(update) = &plan.update {
                body = body.push(text(update.description())).push(text(
                    "Затем без перезагрузки будет записан образ с оверлеем.",
                ));
            }
            body = body
                .push(text(format!("{} · {}", plan.partition, humansize(plan.size))).font(BOLD))
                .push(text(&plan.mode));
            if plan.fresh && plan.kind == WriteKind::Jailbreak {
                body =
                    body.push(text("Текущие данные раздела будут удалены.").style(DANGER.text()));
            }
            if plan.no_backup {
                body = body.push(text("Запись без бэкапа.").style(DANGER.text()));
            }
            body = body
                .push(text("Запись ещё не началась. Можно отменить операцию.").style(MUTED.text()));
            if plan.update.is_some() {
                (
                    "Обновить прошивку и продолжить?",
                    body,
                    "Обновить и записать",
                    DANGER,
                )
            } else if plan.kind == WriteKind::RestoreStock {
                (
                    "Вернуть штатную прошивку?",
                    body,
                    "Стереть и восстановить",
                    DANGER,
                )
            } else if plan.kind == WriteKind::RecoverBackup {
                (
                    "Вернуть разметку и данные из бэкапа?",
                    body,
                    "Стереть и восстановить",
                    DANGER,
                )
            } else if plan.kind == WriteKind::RestoreBackup {
                ("Восстановить из бэкапа?", body, "Восстановить", DANGER)
            } else {
                ("Записать образ на колонку?", body, "Записать", DANGER)
            }
        }
        Confirm::DeleteBackup { dir } => (
            "Удалить бэкап колонки?",
            column![
                text(dir.display().to_string()),
                text("Все файлы из этой папки будут удалены.").style(DANGER.text()),
            ]
            .spacing(12),
            "Удалить",
            DANGER,
        ),
        Confirm::Firstgen { notice, .. } => (
            "Полный бэкап невозможен",
            column![text(notice.join("\n"))],
            "Продолжить",
            BLUE,
        ),
        Confirm::Reconnect { why, .. } => (
            "Ошибка подключения",
            column![
                text(why).style(DANGER.text()),
                text("Переподключите колонку и нажмите «Продолжить», чтобы попробовать снова."),
            ]
            .spacing(12),
            "Продолжить",
            BLUE,
        ),
    };
    let cancel = if matches!(prompt, Confirm::FlashSuccess { .. }) {
        "К журналу"
    } else {
        "Отмена"
    };
    let mut actions = row![].spacing(12);
    if !matches!(prompt, Confirm::Firmware(_)) {
        actions = actions.push(action(app, Focus::ModalCancel, cancel, MUTED));
    }
    let dialog = column![
        text(title).font(BOLD).size(23),
        container(scrollable(body).spacing(6)).max_height(310),
        actions.push(action(app, Focus::ModalOk, accept, accent)),
    ]
    .spacing(20);
    container(container(dialog).padding(26).max_width(530).style(panel))
        .center(Fill)
        .style(|_| container::background(iced::color!(0x090f21).scale_alpha(0.56)))
        .into()
}
