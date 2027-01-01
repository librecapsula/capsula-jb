use super::{
    BACKGROUND, BLUE, BOLD, DANGER, INK, LINE, MUTED, SUCCESS, TINT, View, WARNING, action,
    divider, firmware_update, link, option, panel, settings_summary,
};
use crate::app::{AdvancedSettings, App, Confirm, Focus, Message, backup_date};
use iced::widget::{Column, column, container, row, scrollable, text, text_input};
use iced::{Center, Fill, Font, Theme, border};
use jb_core::format::humansize;
use jb_core::model::Model;
use jb_core::progress::AdbStatus;
use jb_core::scenario::{DataAction, MISC_REPAIR_NOTICE, WriteKind, WritePlan};
use std::net::Ipv4Addr;

fn wifi_access(app: &App, ip: Ipv4Addr, copied: Option<Focus>) -> View<'static> {
    let copy = |focus, label: &'static str| {
        if copied == Some(focus) {
            link(app, focus, "Скопировано", SUCCESS)
        } else {
            link(app, focus, label, BLUE)
        }
    };
    let address = row![
        text(format!("Wi-Fi · {ip}")).font(BOLD).width(Fill),
        copy(Focus::CopyIp, "Копировать IP"),
    ]
    .align_y(Center);
    let more = if app.more {
        "Скрыть команды"
    } else {
        "Как подключиться по Wi-Fi?"
    };
    let mut body = column![address, link(app, Focus::More, more, BLUE)].spacing(8);
    if app.more {
        let commands = AdbStatus::wifi_commands(ip).join("\n");
        let example = container(text(commands).font(Font::MONOSPACE).size(14))
            .padding([10, 12])
            .width(Fill)
            .style(|theme| container::Style {
                background: Some(TINT.get(theme).into()),
                border: border::rounded(8),
                ..Default::default()
            });
        body = body
            .push(text("Подключите компьютер к той же сети Wi-Fi. Выполните в терминале обе команды ADB.").size(14).style(MUTED.text()))
            .push(example)
            .push(copy(Focus::CopyCommands, "Копировать команды"));
    }
    body.into()
}

fn write_body<'a>(app: &App, plan: &'a WritePlan) -> Column<'a, Message> {
    let mut caption = plan.model.label().to_owned();
    if plan.kind == WriteKind::Jailbreak
        && plan.update.is_none()
        && let Some(info) = app.session.as_ref().and_then(|s| s.device_firmware())
    {
        caption.push_str(&format!("  ·  Прошивка {}", info.fw_version));
    }
    if let Some(identity) = &app.identity {
        caption.push_str(&format!("\nS/N {}", identity.serial));
        if identity.restricted_loader && plan.kind == WriteKind::Jailbreak {
            caption.push_str("  ·  Сверьте модель и серийный номер.");
        }
    }
    let mut body = column![text(caption).size(15).style(MUTED.text()), divider()].spacing(12);
    if let Some(update) = &plan.update {
        body = body.push(match update.source_version() {
            Some(version) => firmware_update(version, update.target_version()),
            None => super::limited_update(update.platform(), update.target_version()),
        });
        if plan.kind == WriteKind::Jailbreak && update.repairs_misc() {
            body = body.push(text(MISC_REPAIR_NOTICE).style(WARNING.text()));
        }
    }
    if plan.kind == WriteKind::Jailbreak {
        let (effect, tone) = match (plan.data, app.settings.wifi.is_some()) {
            (DataAction::Format, _) => ("Все данные и сети Wi-Fi будут удалены", DANGER),
            (_, true) => ("Текущие данные сохранятся", INK),
            (_, false) => ("Текущие данные и сети Wi-Fi сохранятся", INK),
        };
        let mut data = column![text(effect).font(BOLD).style(tone.text())].spacing(4);
        if app.settings.wifi.is_some() {
            data = data.push(
                text(if plan.data == DataAction::Format {
                    "Останется только выбранная сеть Wi-Fi."
                } else {
                    "Обновлю выбранную сеть Wi-Fi. Остальные сети сохранятся."
                })
                .size(14)
                .style(MUTED.text()),
            );
        }
        if plan.backup.is_none() {
            data = data.push(
                text("Копию не создам и не проверю.")
                    .size(14)
                    .style(WARNING.text()),
            );
        }
        if app.restricted_loader() {
            data = data.push(
                text("Загрузчик не позволяет полностью проверить запись чтением.")
                    .size(14)
                    .style(WARNING.text()),
            );
        }
        body = body.push(data).push(divider()).push(
            column![
                text("Настройки прошивки").font(BOLD),
                text(settings_summary(&app.settings))
                    .size(14)
                    .style(MUTED.text()),
            ]
            .spacing(4),
        );
    } else if plan.data == DataAction::Preserve {
        body = body.push(text(&plan.mode).style(WARNING.text()));
    } else if let Some(backup) = &plan.backup {
        body = body.push(text(format!("Копия от {}", backup_date(&backup.created_utc))).font(BOLD));
        if let Some(version) = &backup.recovery_version {
            body = body.push(text(format!(
                "Верну штатную разметку и прошивку {version} из копии."
            )));
        }
        body = body.push(text("Копия заменит систему, данные и сети Wi-Fi. Все изменения после этой даты будут потеряны.").style(DANGER.text()));
    } else {
        let version = plan.model.firmware_version();
        body = body
            .push(text(format!("Скачаю и установлю штатную прошивку {version}.")).font(BOLD))
            .push(
                text("Все данные и сети Wi-Fi будут удалены. Новую копию не создам.")
                    .style(DANGER.text()),
            )
            .push(
                text("Копии на компьютере сохранятся.")
                    .size(14)
                    .style(MUTED.text()),
            );
    }
    let label = if app.more {
        "Скрыть подробности"
    } else {
        "Технические подробности"
    };
    body = body.push(link(app, Focus::More, label, BLUE));
    if app.more {
        if plan.kind != WriteKind::Jailbreak && plan.data != DataAction::Preserve {
            body = body.push(text(&plan.mode).size(14).style(MUTED.text()));
        }
        if let Some(update) = &plan.update {
            body = body.push(text(update.description()).size(14).style(MUTED.text()));
        }
        body = body.push(
            text(format!("{} · {}", plan.partition, humansize(plan.size)))
                .size(14)
                .style(MUTED.text()),
        );
    }
    body
}

pub(super) fn view<'a>(app: &App, prompt: &'a Confirm) -> View<'a> {
    let (title, body, accept, accent) = match prompt {
        Confirm::Firmware(reason) => (
            match reason {
                jb_core::firmware::FirmwareError::Incompatible { .. } => {
                    "Для смены версии нужна копия"
                }
                jb_core::firmware::FirmwareError::UnsupportedPlatform(_) => {
                    "Проверьте модель колонки"
                }
                jb_core::firmware::FirmwareError::Unknown => "Версия прошивки неизвестна",
            },
            column![
                text(reason.to_string()),
                text("Запись не началась.").style(MUTED.text()),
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
                text("Это может занять больше минуты.")
                    .size(15)
                    .style(MUTED.text()),
            ]
            .align_y(Center)
            .spacing(12);
            let body = column![
                text(if app.needs_reconnect {
                    "Повторная проверка без записи. Не отключайте USB-кабель."
                } else {
                    "Колонка перезагружается. Не отключайте питание и USB-кабель."
                }),
                timer,
            ]
            .spacing(16);
            return dialog(
                "Проверяю запуск по ADB",
                body.into(),
                action(app, Focus::ModalCancel, "К журналу", BLUE),
            );
        }
        Confirm::FlashSuccess { outcome, copied_at } => {
            let adb = &outcome.adb;
            let mut body = column![text(outcome.summary())].spacing(10);
            match adb {
                Some(AdbStatus::Connected(ip)) => {
                    let copied = copied_at
                        .filter(|(_, at)| at.elapsed().as_secs() < 2)
                        .map(|(focus, _)| focus);
                    body = body
                        .push(text("ADB по USB работает."))
                        .push(wifi_access(app, *ip, copied));
                }
                Some(AdbStatus::NoIp { wifi_requested }) => {
                    body = body.push(text("ADB по USB работает."));
                    if !wifi_requested {
                        body =
                            body.push(text("IP-адрес Wi-Fi пока неизвестен.").style(MUTED.text()));
                    }
                }
                None | Some(AdbStatus::Unavailable(_)) => {}
            }
            if let Some(warning) = adb.as_ref().and_then(AdbStatus::warning) {
                body = body.push(text(warning).style(WARNING.text()));
            }
            if app.enabled(Focus::CheckAdb) {
                body = body.push(
                    row![
                        link(app, Focus::CheckAdb, "Повторить проверку", BLUE),
                        text("Без записи на колонку").size(14).style(MUTED.text())
                    ]
                    .align_y(Center)
                    .spacing(8),
                );
            }
            ("Результат прошивки", body, "Закрыть программу", SUCCESS)
        }
        Confirm::Write { plan, .. } => {
            let (title, accept, accent) = match plan.kind {
                WriteKind::Jailbreak => {
                    let accept = match (&plan.update, plan.data == DataAction::Format) {
                        (Some(update), true) if update.is_limited() => "Стереть и установить",
                        (Some(_), true) => "Стереть и сменить версию",
                        (Some(_), false) => "Сменить версию и записать",
                        (None, true) => "Стереть данные и записать",
                        (None, false) => "Записать на колонку",
                    };
                    let tone = if plan.backup.is_none() || plan.data == DataAction::Format {
                        DANGER
                    } else {
                        BLUE
                    };
                    ("Что изменится на колонке", accept, tone)
                }
                WriteKind::RestoreStock if plan.data == DataAction::Preserve => (
                    "Установить штатную прошивку?",
                    "Установить без бэкапа",
                    DANGER,
                ),
                WriteKind::RestoreStock => (
                    "Вернуть штатную прошивку?",
                    "Стереть и восстановить",
                    DANGER,
                ),
                WriteKind::RecoverBackup => (
                    "Вернуть систему и данные из копии?",
                    "Стереть и восстановить",
                    DANGER,
                ),
                WriteKind::RestoreBackup => ("Восстановить из копии?", "Восстановить", DANGER),
            };
            (title, write_body(app, plan), accept, accent)
        }
        Confirm::DeleteBackup { entry } => (
            "Удалить копию с компьютера?",
            column![
                text(format!(
                    "Копия от {} · {}",
                    backup_date(&entry.manifest.created_utc),
                    humansize(entry.total_bytes()),
                )),
                text(entry.dir.display().to_string()),
                text("Папка и все файлы в ней будут удалены.").style(DANGER.text()),
            ]
            .spacing(12),
            "Удалить",
            DANGER,
        ),
        Confirm::RestrictedLoader { notice, .. } => (
            "Подключить колонку с ограничениями?",
            column![text(notice.join("\n"))],
            "Подключить",
            BLUE,
        ),
        Confirm::Reconnect { why, .. } => (
            "Ошибка подключения",
            column![
                text(why).style(DANGER.text()),
                text(match app.selected_model {
                    Model::Capsula => "Переподключите колонку и нажмите «Продолжить».",
                    Model::PrestigioSmartvoice =>
                        "Нажмите «Продолжить». Зажмите «Плей/пауза» и переподключите micro-USB.",
                    Model::CapsulaMiniAmlogic =>
                        "Нажмите «Продолжить», затем переподключите Мини по USB.",
                }),
            ]
            .spacing(12),
            "Продолжить",
            BLUE,
        ),
    };
    let cancel = if matches!(prompt, Confirm::FlashSuccess { .. }) {
        "К управлению"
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
            text("Root-доступ по USB и Wi-Fi без пароля. Используйте доверенную сеть.")
                .style(MUTED.text())
                .size(14),
        ]
        .spacing(5),
        option(
            app,
            Focus::SetVoiceAgent,
            "Запускать голосового помощника",
            !draft.disable_voice_agent
        ),
        option(app, Focus::SetWifi, "Настроить Wi-Fi", draft.wifi),
    ]
    .spacing(12);
    if draft.wifi {
        let password_hint = if draft.has_saved_key(&app.settings) {
            "Пусто — оставить прежний ключ"
        } else {
            "От 8 до 63 символов"
        };
        let ssid = column![
            text("Имя сети (SSID)").font(BOLD).size(14),
            text_input("До 32 байт", &draft.ssid)
                .id(super::SSID_ID)
                .on_input(|s| Message::EditWifi(Focus::WifiSsid, s))
                .on_submit(Message::Activate(Focus::WifiPassword))
                .padding(9)
                .style(input_style)
                .size(15),
        ]
        .width(Fill)
        .spacing(5);
        let password = column![
            text("Пароль WPA/WPA2-Personal").font(BOLD).size(14),
            text_input(password_hint, &draft.password)
                .id(super::PASSWORD_ID)
                .secure(true)
                .on_input(|s| Message::EditWifi(Focus::WifiPassword, s))
                .on_submit(Message::Activate(Focus::SaveSettings))
                .padding(9)
                .style(input_style)
                .size(15),
        ]
        .width(Fill)
        .spacing(5);
        let mut wifi = column![row![ssid, password].spacing(12)].spacing(5);
        if draft.format_userdata || app.restricted_loader() {
            wifi = wifi.push(
                text("После очистки останется только эта сеть.")
                    .size(14)
                    .style(MUTED.text()),
            );
        }
        body = body.push(wifi);
    }
    let mut once = column![
        text("Только для этой прошивки").font(BOLD),
        row![
            option(
                app,
                Focus::SetFormat,
                "Стереть все данные",
                draft.format_userdata
            ),
            option(app, Focus::SetNoBackup, "Пропустить копию", draft.no_backup),
        ]
        .spacing(24),
    ]
    .spacing(8);
    let warning = match (draft.format_userdata, draft.no_backup) {
        (true, true) => Some("Все данные будут удалены. Копию не создам и не проверю."),
        _ if app.restricted_loader() => {
            Some("Для прошивки нужны обе галочки. Все данные будут удалены.")
        }
        (true, false) => Some("Все данные и сохранённые сети Wi-Fi будут удалены."),
        (false, true) => Some("Копию не создам и не проверю. Сменить версию прошивки нельзя."),
        (false, false) => None,
    };
    if let Some(warning) = warning {
        once = once.push(
            text(warning).size(14).style(
                if draft.format_userdata {
                    DANGER
                } else {
                    WARNING
                }
                .text(),
            ),
        );
    }
    body = body.push(divider()).push(once);

    // Keep storage and validation messages visible even in the smallest window.
    let mut footer = column![].spacing(8);
    if let Some(error) = draft.error {
        footer = footer.push(text(error.to_string()).size(14).style(DANGER.text()));
    }
    if !draft.wifi && app.settings.wifi.is_some() {
        footer = footer.push(
            text("Ключ Wi-Fi будет удалён из настроек этой колонки на компьютере.")
                .size(14)
                .style(MUTED.text()),
        );
    }
    let actions = row![
        action(app, Focus::CancelSettings, "Отмена", MUTED),
        action(app, Focus::SaveSettings, "Сохранить", BLUE),
    ]
    .spacing(12);
    footer = footer.push(actions);
    dialog("Настройки прошивки", body.into(), footer.into())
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
        container(scrollable(body).spacing(6)).max_height(332),
        actions,
    ]
    .spacing(16);
    container(container(dialog).padding(24).max_width(600).style(panel))
        .center(Fill)
        .style(|_| container::background(iced::color!(0x090f21).scale_alpha(0.56)))
        .into()
}
