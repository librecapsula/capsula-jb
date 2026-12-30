use super::{
    BACKGROUND, BLUE, BOLD, DANGER, INK, LINE, MUTED, SUCCESS, TINT, View, WARNING, action, option,
    panel,
};
use crate::app::{AdvancedSettings, App, Confirm, DataMode, Focus, Message};
use iced::widget::{column, container, row, scrollable, text, text_input};
use iced::{Center, Fill, Font, Theme, border};
use jb_core::format::humansize;
use jb_core::progress::AdbStatus;
use jb_core::scenario::{DataAction, WriteKind};
use std::net::Ipv4Addr;

fn wifi_access(app: &App, ip: Ipv4Addr, copied: bool) -> View<'static> {
    let (label, tone) = if copied {
        ("Скопировано", SUCCESS)
    } else {
        ("Копировать IP", BLUE)
    };
    let address = row![
        text(format!("IP-адрес Wi-Fi: {ip}")).width(Fill),
        container(action(app, Focus::CopyIp, label, tone)).width(152),
    ]
    .align_y(Center)
    .spacing(10);
    let commands = AdbStatus::wifi_commands(ip).join("\n");
    let example = container(text(commands).font(Font::MONOSPACE).size(14))
        .padding([10, 12])
        .width(Fill)
        .style(|theme| container::Style {
            background: Some(TINT.get(theme).into()),
            border: border::rounded(8),
            ..Default::default()
        });
    column![address, text(AdbStatus::WIFI_HINT).size(15), example]
        .spacing(10)
        .into()
}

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
        Confirm::WaitingForAdb { since } => {
            let secs = since.elapsed().as_secs();
            let timer = row![
                text(format!("{:02}:{:02}", secs / 60, secs % 60))
                    .font(Font::MONOSPACE)
                    .size(20)
                    .style(BLUE.text()),
                text("Проверка может занять чуть больше минуты.")
                    .size(15)
                    .style(MUTED.text()),
            ]
            .align_y(Center)
            .spacing(12);
            let body = column![
                text("Прошивка завершена. Пока колонка перезагружается, оставьте питание и USB-кабель подключёнными."),
                timer,
            ]
            .spacing(16);
            return dialog(
                "Ждём появления колонки по ADB",
                body.into(),
                action(app, Focus::ModalCancel, "К журналу", BLUE),
            );
        }
        Confirm::FlashSuccess {
            message,
            adb,
            copied_at,
        } => {
            let mut body = column![text(message)].spacing(10);
            match adb {
                None | Some(AdbStatus::Unavailable(_)) => {}
                Some(status) => {
                    body = body.push(text("ADB по USB работает."));
                    if let AdbStatus::Connected(ip) = status {
                        let copied = copied_at.is_some_and(|at| at.elapsed().as_secs() < 2);
                        body = body.push(wifi_access(app, *ip, copied));
                    } else if status.warning().is_none() {
                        body =
                            body.push(text("IP-адрес Wi-Fi пока неизвестен.").style(MUTED.text()));
                    }
                }
            }
            if let Some(warning) = adb.as_ref().and_then(AdbStatus::warning) {
                body = body.push(text(format!("Предупреждение. {warning}")).style(WARNING.text()));
            }
            ("Результат прошивки", body, "Закрыть программу", SUCCESS)
        }
        Confirm::Write { plan, .. } => {
            let mut body = column![].spacing(12);
            if let Some(update) = &plan.update {
                body = body.push(text(update.description())).push(text(
                    "Затем без перезагрузки будет записан образ с оверлеем.",
                ));
            }
            body = body
                .push(text(format!("{} · {}", plan.partition, humansize(plan.size))).font(BOLD))
                .push(
                    if plan.data == DataAction::Format && plan.kind == WriteKind::Jailbreak {
                        text(&plan.mode).style(DANGER.text())
                    } else {
                        text(&plan.mode)
                    },
                );
            if plan.kind == WriteKind::RestoreStock && plan.no_backup {
                body = body.push(text("Новый бэкап не создаётся.").style(DANGER.text()));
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
        Confirm::DeleteBackup { entry } => (
            "Удалить бэкап колонки?",
            column![
                text(format!("Копия от {}", entry.manifest.created_utc)),
                text(entry.dir.display().to_string()),
                text("Все файлы из этой папки будут удалены.").style(DANGER.text()),
            ]
            .spacing(12),
            "Удалить",
            DANGER,
        ),
        Confirm::RestrictedLoader { notice, .. } => (
            "Подключить с ограниченным загрузчиком?",
            column![text(notice.join("\n"))],
            "Подключить",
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
            "Оставьте пустым, чтобы использовать сохранённый ключ"
        } else {
            "От 8 до 63 байт"
        };
        body = body.push(
            column![
                text(match app.data_mode() {
                    DataMode::Preserve =>
                        "Эта сеть получит приоритет. Остальные сети на колонке сохранятся.",
                    DataMode::OptionsRequired | DataMode::Format =>
                        "После форматирования останется только эта сеть.",
                })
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
    body = body.push(
        text(if draft.wifi {
            "Настройки и ключ Wi-Fi сохранятся на компьютере для этой колонки."
        } else if app.settings.wifi.is_some() {
            "При сохранении ключ Wi-Fi этой колонки удалится из локальных настроек."
        } else {
            "Настройки сохранятся на компьютере для этой колонки."
        })
        .size(14)
        .style(MUTED.text()),
    );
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
