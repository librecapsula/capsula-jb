//! Pick a speaker and show the instructions for the current USB wait.
use super::*;
use iced::widget::column;

pub(super) fn picker(app: &App) -> View<'static> {
    let heading = text("Выберите колонку").font(BOLD).size(32);

    let mut cards = row![].spacing(20);
    for (i, &model) in Model::ALL.iter().enumerate() {
        let focus = Focus::Model(i);
        let selected = app.focus == focus;
        let label = row![
            text(model.label()).font(BOLD).size(19).width(Fill),
            text("→").size(23).style(BLUE.text()),
        ]
        .align_y(Center)
        .spacing(8);
        let card = button(column![speaker(model, 184), label].spacing(16))
            .width(Fill)
            .padding(20)
            .style(move |theme, status| {
                let hover = matches!(status, button::Status::Hovered | button::Status::Pressed);
                button::Style {
                    background: Some((if hover { TINT } else { SURFACE }).get(theme).into()),
                    text_color: INK.get(theme),
                    border: border::rounded(16)
                        .color((if selected || hover { BLUE } else { LINE }).get(theme))
                        .width(if selected { 2 } else { 1 }),
                    ..Default::default()
                }
            })
            .on_press(Message::Activate(focus));
        cards = cards.push(card);
    }

    let mut tools = row![link(
        app,
        Focus::Help,
        if app.help_open {
            "Скрыть подсказку"
        } else {
            "Как узнать модель?"
        },
        BLUE,
    )]
    .align_y(Center)
    .spacing(16);
    if app.journal.has_report() {
        tools = tools.push(copy_button(app, LogCopy::Report, "Отчёт для GitHub"));
    }
    let mut body = column![heading, cards, tools]
        .align_x(Center)
        .spacing(16)
        .max_width(708);
    if app.help_open {
        body = body.push(
            text("У Большой под нижней накладкой — micro-USB, у Мини — USB-C.")
                .size(14)
                .style(MUTED.text()),
        );
    }
    container(scrollable(container(body).center_x(Fill).padding([10, 26])))
        .center(Fill)
        .into()
}

/// Keep the actual wording shared with the CLI, including manual reconnects.
fn instruction(line: &str) -> View<'_> {
    let Some((number, step)) = line
        .split_once(". ")
        .filter(|(n, _)| n.parse::<u8>().is_ok())
    else {
        return text(line).size(15).into();
    };
    let marker = container(text(number).size(13).font(BOLD).style(BLUE.text()))
        .center(22)
        .style(|theme| container::Style {
            background: Some(TINT.get(theme).into()),
            border: border::rounded(11),
            ..Default::default()
        });
    row![marker, text(step).size(15).width(Fill)]
        .spacing(10)
        .into()
}

fn troubleshooting(model: Model) -> View<'static> {
    let cable = match model {
        Model::Capsula => {
            "Зажмите Recovery до подачи питания. Если это не помогло, \
            попробуйте другой USB-порт или кабель с передачей данных."
        }
        Model::CapsulaMiniAmlogic => {
            "Попробуйте другой кабель с передачей данных или USB-хаб без внешнего питания."
        }
    };
    let os = if cfg!(windows) {
        match model {
            Model::Capsula => {
                "Если Windows не установила драйвер, откройте DRIVER-SETUP.txt из архива."
            }
            Model::CapsulaMiniAmlogic => {
                "Установите WinUSB для 1b8e:c003 через Zadig. Инструкция — в DRIVER-SETUP.txt."
            }
        }
    } else if cfg!(target_os = "linux") {
        "Проверьте правила udev из архива. Если обновили их, переподключите колонку."
    } else {
        "Если macOS запросит доступ к USB, разрешите подключение."
    };
    container(column![text(cable).size(14), text(os).size(14)].spacing(6))
        .width(Fill)
        .padding(14)
        .style(|theme| container::Style {
            background: Some(BACKGROUND.get(theme).into()),
            border: border::rounded(10),
            ..Default::default()
        })
        .into()
}

pub(super) fn connection(app: &App) -> View<'_> {
    let waiting = app.screen == Screen::Waiting;
    let reconnect = app.waiting_to_reconnect();
    let title = if app.session.is_none() {
        "Подключение прервано"
    } else if !waiting {
        "Колонка найдена"
    } else if reconnect && app.identity.is_some() {
        "Переподключите ту же колонку"
    } else if reconnect {
        "Переподключите колонку"
    } else {
        "Ищу колонку по USB"
    };
    let mut instructions = column![text(title).font(BOLD).size(23)].spacing(10);
    if app.session.is_none() {
        instructions = instructions.push(text("Выберите модель заново.").size(15));
    } else if !waiting {
        instructions = instructions.push(text("Подготовка займёт до 30 секунд.").size(15));
    } else {
        for line in app
            .hints
            .iter()
            .flat_map(|hint| hint.lines())
            .filter(|s| !s.is_empty())
        {
            instructions = instructions.push(instruction(line));
        }
        if reconnect && app.writing() {
            instructions = instructions.push(
                text("Идёт запись. Не закрывайте программу.")
                    .size(15)
                    .style(WARNING.text()),
            );
        }
    }
    let mut device = column![
        speaker(app.selected_model, 132),
        text(app.selected_model.label()).size(15).font(BOLD),
    ]
    .spacing(10)
    .width(190)
    .align_x(Center);
    if app.enabled(Focus::BackToModels) {
        let label = if reconnect {
            "Отмена"
        } else {
            "← К выбору модели"
        };
        device = device.push(action(app, Focus::BackToModels, label, BLUE));
    }
    let help = app.enabled(Focus::Help);
    if help {
        device = device.push(link(
            app,
            Focus::Help,
            if app.help_open {
                "Скрыть подсказку"
            } else {
                "Колонка не появилась?"
            },
            BLUE,
        ));
    }
    let mut body = column![
        row![device, instructions.width(Fill)]
            .align_y(Center)
            .spacing(24),
    ]
    .spacing(16);
    if help && app.help_open {
        body = body.push(troubleshooting(app.selected_model));
    }
    container(body).style(panel).width(Fill).padding(24).into()
}
