//! The apps installed in the guest: each a tile that opens it, and a card with what else can be done
//! with one.

use iced::widget::{button, column, container, image, mouse_area, opaque, row, space, text, text_input, tooltip, Stack};
use iced::{Alignment, Element, Length};
use oe_core::device::EmuPhase;
use oe_store::app_library::{AppAction, InstalledApp};

use super::{action, cards, column_of, empty, go, icon_action, more, page_header, quiet, scrolling, tip};
use crate::app::{App, Message, Workspace};
use crate::icons::{icon, Icon};
use crate::theme::{self, Kind};

/// How wide a tile may be.
const TILE: f32 = 190.0;

fn picture<'a>(app: &'a App, installed: &InstalledApp, size: f32) -> Element<'a, Message> {
    let t = app.tokens;
    if let Some(handle) = installed.icon.as_deref().and_then(|path| app.image_for(path)) {
        return image(handle.clone()).width(size).height(size).into();
    }
    let initial = installed.label.chars().next().unwrap_or('?').to_uppercase().to_string();
    // A dark tile, edged: the light fill is kept for the one thing to do next.
    container(text(initial).size(size * 0.42).font(theme::SEMIBOLD).color(t.text))
        .center(size)
        .style(move |_| container::Style {
            background: Some(iced::Background::Color(t.surface_active)),
            border: iced::Border { radius: theme::RADIUS_MD.into(), width: 1.0, color: t.border_subtle },
            ..container::Style::default()
        })
        .into()
}

fn tile<'a>(app: &'a App, installed: &'a InstalledApp) -> Element<'a, Message> {
    let t = app.tokens;
    let face = column![
        picture(app, installed, 56.0),
        text(installed.label.clone()).size(theme::TEXT_MD).font(theme::SEMIBOLD).color(t.text).center().wrapping(text::Wrapping::WordOrGlyph),
    ]
    .spacing(10)
    .align_x(Alignment::Center)
    .width(Length::Fill);
    let open = button(container(face).center_y(104)).width(Length::Fill).padding(12).style(theme::card_button(t)).on_press(Message::Launch(installed.package_name.clone()));
    let menu = Message::AppMenu(Some(installed.package_name.clone()));
    let dots = button(icon(Icon::More, 16.0, t.muted)).padding(6).style(theme::button_style(t, Kind::Ghost)).on_press(menu.clone());
    // The right button opens the same card, as on a desktop.
    mouse_area(Stack::new().push(open).push(container(dots).align_right(Length::Fill).padding(4))).on_right_press(menu).into()
}

/// What can be done with one app, over the page.
fn card<'a>(app: &'a App, installed: &'a InstalledApp) -> Element<'a, Message> {
    let t = app.tokens;
    let ui = &app.apps_ui;
    let idle = |message: Message| (!ui.working).then_some(message);
    let title = row![
        picture(app, installed, 64.0),
        column![
            text(installed.label.clone()).size(theme::TEXT_2XL).font(theme::SEMIBOLD).color(t.text),
            text(installed.package_name.clone()).size(theme::TEXT_XS).color(t.faint),
        ]
        .spacing(4)
        .width(Length::Fill),
        button(icon(Icon::X, 16.0, t.muted)).padding(6).style(theme::button_style(t, Kind::Ghost)).on_press(Message::AppMenu(None)),
    ]
    .spacing(16)
    .align_y(Alignment::Center);

    let mut content = column![title].spacing(18);
    if let Some(sure) = ui.asking {
        let (question, answer) = match sure {
            AppAction::Uninstall => ("Uninstall it? The app and everything saved in it are deleted from Android.", "Uninstall"),
            _ => ("Delete everything this app has saved? Its accounts, settings and progress on this device are gone afterwards. The app itself stays.", "Delete its data"),
        };
        content = content.push(text(question).size(theme::TEXT_MD).color(t.text_dim));
        content = content.push(
            row![
                action(t, if ui.working { "Working…" } else { answer }, Kind::Danger, idle(Message::AppDo(sure))),
                action(t, "Cancel", Kind::Secondary, idle(Message::AppMenu(Some(installed.package_name.clone())))),
            ]
            .spacing(8),
        );
    } else {
        content = content.push(
            row![
                icon_action(t, Icon::Play, "Open", Kind::Secondary, idle(Message::Launch(installed.package_name.clone()))),
                icon_action(t, Icon::Stop, "Force stop", Kind::Secondary, idle(Message::AppDo(AppAction::Stop))),
                icon_action(t, Icon::Settings, "Android settings", Kind::Secondary, idle(Message::AppDo(AppAction::Info))),
            ]
            .spacing(8),
        );
        content = content.push(
            row![
                action(t, "Icon on the desktop", Kind::Ghost, idle(Message::MakeShortcut(installed.package_name.clone()))),
                action(t, "Clear data", Kind::Ghost, idle(Message::AppDo(AppAction::ClearData))),
                action(t, "Uninstall", Kind::Danger, idle(Message::AppDo(AppAction::Uninstall))),
            ]
            .spacing(8),
        );
    }
    if let Some(note) = &ui.note {
        content = content.push(quiet(t, note.clone()));
    }
    let card = opaque(container(content).padding(22).max_width(520).style(theme::menu(t)));
    // A click beside the card closes it, and does nothing else.
    opaque(mouse_area(container(card).center(Length::Fill).style(theme::scrim(t))).on_press(Message::AppMenu(None)))
}

pub fn view(app: &App) -> Element<'_, Message> {
    let t = app.tokens;
    let mut header = column![page_header(t, "Your apps", "Everything installed on this device, one click from opening.")].spacing(14).align_x(Alignment::Center).width(Length::Fill);
    let wanted = app.apps_ui.query.trim().to_lowercase();
    let running = app.device.phase == EmuPhase::Running && app.device.boot_completed;
    let mut tools = row![].spacing(18).align_y(Alignment::Center);
    if !app.apps.is_empty() {
        let search = text_input("Search your apps…", &app.apps_ui.query).on_input(Message::AppsQuery).on_submit(Message::AppsOpenFirst).padding(8).size(theme::TEXT_MD).style(theme::input_style(t));
        tools = tools.push(container(search).max_width(320)).push(more(t, "Refresh the list", Some(Message::RefreshApps)));
    }
    if running {
        let idle = |message| (app.copies.left == 0).then_some(message);
        tools = tools.push(tip(
            t,
            more(t, "Send files", idle(Message::SendFiles)),
            "Copies files into Android's Downloads. You can also drop them on this window",
            &[],
            tooltip::Position::Bottom,
        ));
        tools = tools.push(tip(
            t,
            more(t, "Get files", idle(Message::FetchFiles)),
            "Copies Android's Downloads, Pictures and other files into your Downloads",
            &[],
            tooltip::Position::Bottom,
        ));
    }
    if running || !app.apps.is_empty() {
        header = header.push(tools);
    }

    let content: Element<'_, Message> = if app.apps.is_empty() && app.device.phase != EmuPhase::Running {
        let start = (!app.device.busy).then_some(Message::DeviceStart);
        empty(t, "Android isn’t running", "Your apps are inside Android. Start it to see them here.".into(), Some(go(t, "Start device", start)))
    } else if !app.apps_loaded {
        empty(t, "Your apps", "Asking the device…".into(), None)
    } else if app.apps.is_empty() {
        empty(
            t,
            "Nothing installed yet",
            "Apps you install from the Store, or from a file on this PC, appear here.".into(),
            Some(go(t, "Open the Store", Some(Message::Select(Workspace::Store)))),
        )
    } else {
        let found: Vec<_> = app.apps_found(&wanted).map(|installed| tile(app, installed)).collect();
        if found.is_empty() {
            empty(t, "No app by that name", format!("Nothing installed here matches “{}”.", app.apps_ui.query.trim()), None)
        } else {
            scrolling(column![cards(found, TILE), space().height(8)])
        }
    };

    let page = container(column_of(column![header, content].spacing(28))).padding([32, 32]).width(Length::Fill).height(Length::Fill);
    let mut layers = Stack::new().push(page);
    if let Some(installed) = app.apps_ui.open.as_ref().and_then(|open| app.apps.iter().find(|installed| installed.package_name == *open)) {
        layers = layers.push(card(app, installed));
    }
    layers.into()
}
