use super::{
    BACKGROUND, BLUE, BOLD, DANGER, INK, LINE, MUTED, SUCCESS, View, action, option, panel,
};
use crate::app::{AdvancedSettings, App, Confirm, Focus, Message};
use iced::widget::{column, container, row, scrollable, text, text_input};
use iced::{Fill, Theme, border};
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
    dialog(
        title,
        body.into(),
        actions
            .push(action(app, Focus::ModalOk, accept, accent))
            .into(),
    )
}

pub(super) fn settings<'a>(app: &App, draft: &'a AdvancedSettings) -> View<'a> {
    let mut body = column![
        column![
            option(app, Focus::SetAdbd, "Включить ADB", draft.adbd),
            text("Root-доступ по USB и Wi-Fi без пароля. Только для доверенной сети.")
                .style(MUTED.text())
                .size(14),
        ]
        .spacing(6),
        option(
            app,
            Focus::SetVoiceAgent,
            "Отключить стоковый voice-agent",
            draft.disable_voice_agent
        ),
        option(app, Focus::SetWifi, "Прописать Wi-Fi-сеть", draft.wifi),
    ]
    .spacing(16);
    if draft.wifi {
        let password_hint = if draft.has_saved_key(&app.settings) {
            "Оставьте пустым, чтобы сохранить пароль"
        } else {
            "От 8 до 63 байт"
        };
        body = body.push(
            column![
                text(
                    if app.settings.format_userdata
                        || app.settings.no_backup
                        || app.identity.as_ref().is_some_and(|id| id.firstgen)
                    {
                        "В чистом разделе будет только эта сеть."
                    } else {
                        "У этой сети будет приоритет над сетями из бэкапа."
                    }
                )
                .size(14)
                .style(MUTED.text()),
                text("Имя сети (SSID)").font(BOLD).size(14),
                text_input("До 32 байт", &draft.ssid)
                    .id(super::SSID_ID)
                    .on_input(|s| Message::EditWifi(Focus::WifiSsid, s))
                    .on_submit(Message::Activate(Focus::WifiPassword))
                    .padding(10)
                    .style(input_style)
                    .size(15),
                text("Пароль WPA/WPA2-Personal").font(BOLD).size(14),
                text_input(password_hint, &draft.password)
                    .id(super::PASSWORD_ID)
                    .secure(true)
                    .on_input(|s| Message::EditWifi(Focus::WifiPassword, s))
                    .on_submit(Message::Activate(Focus::SaveSettings))
                    .padding(10)
                    .style(input_style)
                    .size(15),
            ]
            .spacing(8),
        );
        if let Some(error) = draft.error {
            body = body.push(text(error.to_string()).size(14).style(DANGER.text()));
        }
    }
    let actions = row![
        action(app, Focus::CancelSettings, "Отмена", MUTED),
        action(app, Focus::SaveSettings, "Сохранить", BLUE),
    ]
    .spacing(12);
    dialog("Расширенные настройки", body.into(), actions.into())
}

fn input_style(theme: &Theme, status: text_input::Status) -> text_input::Style {
    let (tone, width) = match status {
        text_input::Status::Focused { .. } => (BLUE, 2),
        text_input::Status::Hovered => (MUTED, 1),
        _ => (LINE, 1),
    };
    text_input::Style {
        background: BACKGROUND.get(theme).into(),
        border: border::rounded(9).color(tone.get(theme)).width(width),
        placeholder: MUTED.get(theme),
        value: INK.get(theme),
        ..text_input::default(theme, status)
    }
}

fn dialog<'a>(title: &'static str, body: View<'a>, actions: View<'a>) -> View<'a> {
    let dialog = column![
        text(title).font(BOLD).size(23),
        container(scrollable(body).spacing(6)).max_height(355),
        actions,
    ]
    .spacing(20);
    container(container(dialog).padding(26).max_width(530).style(panel))
        .center(Fill)
        .style(|_| container::background(iced::color!(0x090f21).scale_alpha(0.56)))
        .into()
}
