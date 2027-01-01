//! A single next action, with rollback and technical information one step away.
use super::{
    BLUE, BOLD, DANGER, INK, MUTED, SUCCESS, Tone, View, WARNING, action, divider, firmware_update,
    icons, link, panel, settings_summary,
};
use crate::app::{App, Busy, DataMode, Focus};
use iced::widget::{column, container, row, space, text};
use iced::{Center, Fill};
use jb_core::firmware::{BootSlot, FirmwareError, FirmwareInfo};
use jb_core::format::humansize;
use jb_core::model::Model;
use jb_core::ota::Package;
use jb_core::overlay::JailbreakStatus;
use jb_core::scenario::BackupState;

pub(super) fn view(app: &App, compact: bool) -> View<'_> {
    let id = app.identity.as_ref().expect("connected speaker");
    let firmware = app.session.as_ref().and_then(|s| s.device_firmware());
    let (name, variant) = match id.model {
        Model::Capsula if id.firstgen => ("Капсула", "· Большая, первое поколение"),
        Model::Capsula => ("Капсула", "· Большая"),
        Model::CapsulaMiniAmlogic => ("Капсула", "· Мини"),
        Model::PrestigioSmartvoice => (id.model.label(), "· Loader"),
    };
    let version = match firmware.as_ref() {
        Some(info) => format!("Прошивка {}  ·  ", info.fw_version),
        None if id.model.diagnostics_only() => String::new(),
        None if id.restricted_loader => "Ограниченный загрузчик  ·  ".into(),
        None if app.busy == Busy::None && !app.needs_reconnect => "Версия неизвестна  ·  ".into(),
        None => String::new(),
    };
    let device = column![
        row![
            text(name).font(BOLD).size(22),
            text(variant).style(MUTED.text()).size(22)
        ]
        .spacing(7),
        text(format!("{version}S/N {}", id.serial))
            .size(14)
            .style(MUTED.text())
    ]
    .spacing(3)
    .width(Fill);
    let (status, tone) = if app.busy == Busy::WaitingForAdb {
        ("Проверка ADB", BLUE)
    } else if app.needs_reconnect {
        ("Нужно переподключить", MUTED)
    } else if app.session.is_none() {
        ("Сессия завершена", DANGER)
    } else {
        ("USB подключён", SUCCESS)
    };
    let mut header = row![device].align_y(Center).spacing(10);
    if app.backup_dir().is_none()
        && !app.backup_error()
        && !app.details
        && app.enabled(Focus::Details)
    {
        header = header.push(link(app, Focus::Details, "Подробнее", MUTED));
    }
    header = header
        .push(
            container(space().width(8).height(8)).style(move |theme| container::Style {
                background: Some(tone.get(theme).into()),
                border: iced::border::rounded(4),
                ..Default::default()
            }),
        )
        .push(text(status).font(BOLD).size(14).style(tone.text()));
    let body = column![header]
        .spacing(if compact { 14 } else { 22 })
        .width(Fill);
    if let Some(offer) = &app.recovery
        && matches!(app.busy, Busy::None | Busy::InspectBackup)
    {
        return body
            .push(text(offer.to_string()).style(WARNING.text()))
            .push(
                text("Выберите, как восстановить штатную разметку. Текущие данные будут заменены.")
                    .size(15),
            )
            .push(recovery(app))
            .into();
    }
    let content = if id.model.diagnostics_only() {
        diagnostics(app)
    } else if app.busy != Busy::None {
        working(app)
    } else if app.details {
        details(app)
    } else if app.backup_error() {
        damaged(app)
    } else {
        preparation(app, firmware.as_ref(), compact)
    };
    body.push(
        container(content)
            .width(Fill)
            .padding(if compact { 20 } else { 28 })
            .style(panel),
    )
    .into()
}

fn diagnostics(app: &App) -> View<'_> {
    let stock = Package::PRESTIGIO;
    let mut body = column![
        text("Диагностика без записи").font(BOLD).size(23),
        text(format!(
            "Пакет в каталоге  ·  {}  ·  {}",
            stock.platform(),
            stock.version()
        ))
        .style(MUTED.text())
        .size(15),
        divider(),
    ]
    .spacing(14);
    if app.busy != Busy::None {
        return body.push(text("Читаю разметку и активный слот…")).into();
    }
    if let Some(info) = app.session.as_ref().and_then(|s| s.loader_info()) {
        body = body.push(text(format!(
            "Активный слот {}  ·  Разделов GPT {}  ·  userdata {}",
            info.active_slot,
            info.partitions,
            humansize(info.data_bytes)
        )));
        body = body.push(match info.firmware {
            Some(fw) => text(format!("На колонке  ·  {}  ·  {}", fw.platform, fw.fw_version)),
            None => text("Штатный Loader не даёт прочитать систему. Платформа и версия на колонке не подтверждены.").style(WARNING.text()),
        });
    }
    body.push(action(app, Focus::BackToModels, "← К выбору модели", BLUE))
        .into()
}

fn intro(title: &str, description: impl Into<String>, tone: Tone) -> View<'_> {
    column![
        text(title).font(BOLD).size(25).style(tone.text()),
        text(description.into()).size(15).style(MUTED.text()),
    ]
    .spacing(5)
    .into()
}

fn working(app: &App) -> View<'_> {
    if let Some(stage) = &app.write_stage
        && app.busy != Busy::WaitingForAdb
    {
        let title = if app.busy == Busy::Jailbreak {
            "Устанавливаю прошивку…"
        } else {
            "Восстанавливаю колонку…"
        };
        return intro(title, stage, BLUE);
    }
    let title = match app.busy {
        Busy::InspectDevice => "Проверяю прошивку колонки…",
        Busy::InspectBackup => "Проверяю копию…",
        Busy::Backup => "Создаю копию для отката…",
        Busy::WaitingForAdb => "Жду ответа по ADB…",
        Busy::Jailbreak if app.approved => "Готовлю файлы для записи…",
        Busy::Jailbreak if app.settings.no_backup => "Готовлю прошивку без копии…",
        Busy::Jailbreak => match app.backup {
            Some(BackupState::None | BackupState::Incomplete) => "Создаю копию для отката…",
            _ => "Проверяю копию для отката…",
        },
        Busy::RestoreStock => "Проверяю штатную прошивку и разметку…",
        Busy::Restore => "Проверяю копию и разметку колонки…",
        Busy::None => unreachable!(),
    };
    text(title).font(BOLD).size(25).style(BLUE.text()).into()
}

fn preparation<'a>(app: &'a App, firmware: Option<&FirmwareInfo>, compact: bool) -> View<'a> {
    let marker = app.session.as_ref().and_then(|s| s.device_jailbreak());
    let current = marker == Some(JailbreakStatus::Current);
    let mut sheet = column![].spacing(if compact { 15 } else { 21 });
    if app.needs_reconnect {
        sheet = sheet.push(text("Выберите действие, затем подключите ту же колонку."));
    } else if app
        .identity
        .as_ref()
        .is_some_and(|id| id.restricted_firstgen())
    {
        sheet = sheet.push(
            text(format!(
                "Установлю версию {} в оба слота. Нужен интернет.",
                Package::CAPSULE_14.version()
            ))
            .font(BOLD),
        );
    } else if let Some(info) = firmware
        && let Err(reason) = info.check_version(app.selected_model)
    {
        sheet = sheet.push(match reason {
            FirmwareError::Incompatible { target, .. } if app.settings.no_backup => text(format!(
                "Для версии {target} снимите галочку «Пропустить копию»."
            ))
            .style(WARNING.text()),
            FirmwareError::Incompatible { target, .. } => {
                firmware_update(&info.fw_version, target).size(20)
            }
            _ => text(reason.to_string()).style(WARNING.text()),
        });
    } else if let Some(status) = marker {
        let label = match &status {
            JailbreakStatus::Current => Some("Джейлбрейк уже установлен".into()),
            JailbreakStatus::Different(v) => Some(format!("Установлен джейлбрейк версии {v}")),
            JailbreakStatus::Legacy => Some("Установлен джейлбрейк неизвестной версии".into()),
            JailbreakStatus::Unknown if !app.restricted_loader() => {
                Some("Не удалось проверить наличие джейлбрейка".into())
            }
            _ => None,
        };
        if let Some(label) = label {
            let mut heading = column![text(label).font(BOLD).size(20)].spacing(5);
            if let Some(target) = status.available_update()
                && app.can_prepare_flash()
            {
                heading = heading.push(
                    text(format!("Можно обновить до версии {target}."))
                        .size(15)
                        .style(MUTED.text()),
                );
            }
            sheet = sheet.push(heading);
        }
    }
    let (backup, tone) = if app.restricted_loader() {
        ("Создание и восстановление копий недоступны".into(), WARNING)
    } else if app.settings.no_backup {
        ("Копию не создам и не проверю".into(), WARNING)
    } else if app.incompatible_layout {
        ("Копия не подходит к разметке колонки".into(), WARNING)
    } else if let Some(info) = app.verified_backup() {
        (format!("Копия от {} проверена", info.date), INK)
    } else {
        match app.backup {
            Some(BackupState::Complete { .. }) => {
                ("Перед записью проверю копию для отката".into(), INK)
            }
            Some(BackupState::Incomplete) => ("Копирование прервалось. Начну заново".into(), INK),
            _ => ("Перед записью создам копию для отката".into(), INK),
        }
    };
    let mut info = row![
        icons::shield(),
        text(backup)
            .font(BOLD)
            .size(16)
            .style(tone.text())
            .width(Fill)
    ]
    .align_y(Center)
    .spacing(12);
    if app.backup_command(Focus::TakeBackup).is_some() {
        info = info.push(link(app, Focus::TakeBackup, "Только создать копию", BLUE));
    } else if app.backup_dir().is_some() {
        info = info.push(link(app, Focus::Details, "Подробнее о копии", BLUE));
    }
    let mut prefs = column![
        text("Настройки прошивки").font(BOLD).size(16),
        text(settings_summary(&app.settings))
            .style(MUTED.text())
            .size(14)
    ]
    .spacing(4)
    .width(Fill);
    match app.data_mode() {
        DataMode::OptionsRequired => {
            prefs = prefs.push(
                text("Для прошивки выберите «Стереть все данные» и «Пропустить копию».")
                    .size(14)
                    .style(WARNING.text()),
            );
        }
        DataMode::Format => {
            prefs = prefs.push(
                text("Все данные и сети Wi-Fi будут удалены.")
                    .size(14)
                    .style(DANGER.text()),
            );
        }
        DataMode::Preserve => {}
    }
    if app.profile_warning {
        prefs = prefs.push(
            text("Не удалось загрузить профиль. Проверьте настройки.")
                .size(14)
                .style(WARNING.text()),
        );
    }
    let options = row![
        icons::controls(),
        prefs,
        link(app, Focus::Advanced, "Изменить", BLUE)
    ]
    .align_y(Center)
    .spacing(12);
    sheet = sheet.push(info).push(divider()).push(options);
    if app.can_prepare_flash() {
        let label = if current {
            "Переустановить…"
        } else {
            "Подготовить прошивку…"
        };
        let tone = if app.settings.format_userdata {
            DANGER
        } else {
            BLUE
        };
        sheet = sheet.push(
            container(action(app, Focus::Flash, label, tone)).width(if current {
                186
            } else {
                236
            }),
        );
    }
    sheet.into()
}

fn damaged(app: &App) -> View<'_> {
    let Some(BackupState::Invalid { reason, .. }) = &app.backup else {
        unreachable!()
    };
    let cause = reason
        .strip_prefix("бэкап не прошёл проверку: ")
        .unwrap_or(reason);
    let mut actions =
        row![container(action(app, Focus::Details, "Как сохранить копию", BLUE)).width(210),]
            .spacing(12)
            .align_y(Center);
    if app.enabled(Focus::RetryBackup) {
        actions = actions.push(link(app, Focus::RetryBackup, "Проверить ещё раз", BLUE));
    }
    column![
        intro(
            "Копия не прошла проверку",
            "Файлы на компьютере остались без изменений.",
            DANGER
        ),
        divider(),
        text(cause).size(15).style(DANGER.text()),
        text("Чтобы создать новую копию, сначала перенесите старую.")
            .size(15)
            .style(MUTED.text()),
        actions,
        link(app, Focus::Advanced, "Настройки прошивки", MUTED)
    ]
    .spacing(16)
    .into()
}

fn details(app: &App) -> View<'_> {
    let mut info = column![
        row![
            text("Сведения о колонке").size(21).font(BOLD),
            space::horizontal(),
            link(app, Focus::Details, "К управлению", BLUE)
        ]
        .align_y(Center),
    ]
    .spacing(12);
    if let Some(platform) = app.device_platform() {
        info = info.push(text(platform).size(14).style(MUTED.text()));
    }
    match &app.backup {
        Some(BackupState::Complete { dir }) => {
            info = info
                .push(divider())
                .push(text("Копия для отката").font(BOLD).size(18));
            if let Some(saved) = app.verified_backup() {
                info = info
                    .push(text(format!("{}  ·  {}", saved.date, humansize(saved.size))).size(15));
            }
            if let Some(slots) = app.session.as_ref().and_then(|s| s.backup_slots()) {
                let active = match slots.active_slot {
                    Some(slot) => format!("Активный слот {slot}"),
                    None => "Активный слот неизвестен".into(),
                };
                let version = |slot| slots.version(slot).unwrap_or("версия неизвестна");
                info = info.push(
                    text(format!(
                        "Слот A — {}  ·  Слот B — {}  ·  {active}",
                        version(BootSlot::A),
                        version(BootSlot::B)
                    ))
                    .size(14),
                );
            }
            info = info.push(text(dir.display().to_string()).size(14).style(MUTED.text()));
            let mut actions = row![].spacing(6).align_y(Center);
            if app.backup_command(Focus::Restore).is_some() {
                actions = actions
                    .push(container(action(app, Focus::Restore, "Восстановить…", BLUE)).width(168));
            }
            if app.enabled(Focus::RetryBackup) {
                actions = actions.push(link(app, Focus::RetryBackup, "Проверить ещё раз", BLUE));
            }
            info = info.push(actions.push(space::horizontal()).push(link(
                app,
                Focus::DeleteBackup,
                "Удалить копию…",
                DANGER,
            )));
        }
        Some(BackupState::Invalid { dir, .. }) => {
            let hint = if app.restricted_loader() {
                "Загрузчик не позволяет создать новую копию."
            } else {
                "После переноса нажмите «Проверить ещё раз»."
            };
            info = info
                .push(divider())
                .push(text("Как сохранить файлы").font(BOLD).size(18))
                .push(text("Переместите эту папку со всеми файлами за пределы backup.").size(15))
                .push(
                    text(dir.display().to_string())
                        .size(14)
                        .font(iced::Font::MONOSPACE),
                )
                .push(text(hint).size(15))
                .push(link(app, Focus::RetryBackup, "Проверить ещё раз", BLUE));
        }
        _ => {}
    }
    info.into()
}

fn recovery(app: &App) -> View<'_> {
    let details = match (&app.backup, &app.recovery_backup_version) {
        _ if app.busy == Busy::InspectBackup => "Проверяю, подходит ли копия…".into(),
        (Some(BackupState::Complete { .. }), Some(version)) => {
            format!("Верну прошивку {version} и данные из копии.")
        }
        (_, None) if app.incompatible_layout => {
            "Разметка в копии не подходит для этой Мини.".into()
        }
        (Some(BackupState::Complete { .. } | BackupState::Invalid { .. }), None) => {
            "Копия не прошла проверку.".into()
        }
        _ => "Полной копии нет. Если она у вас есть, верните её в папку backup.".into(),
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
    let (focus, label) = if app.recovery_backup_version.is_some() {
        (Focus::Restore, "Восстановить из копии…")
    } else {
        (Focus::RetryBackup, "Проверить ещё раз")
    };
    row![
        choice("Резервная копия", details, focus, label, BLUE),
        choice(
            "Штатная прошивка",
            format!(
                "Установлю версию {} и удалю все данные с колонки.",
                Package::MINI_6.version()
            ),
            Focus::RestoreStock,
            "Скачать и установить…",
            DANGER
        ),
    ]
    .spacing(16)
    .into()
}
