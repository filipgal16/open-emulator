//! The window's frame, Graphite's header: a full-width announcement strip over the navigation bar,
//! then the page; and, beside the device, the bezel of device buttons.
//!
//! The version menu lies over the page. Pushing the page down, as it did, gave Android a display of
//! another shape for as long as the menu was open, and whatever ran in it was laid out again.

use iced::widget::{button, column, container, mouse_area, opaque, row, space, text, toggler, tooltip, Column, Stack};
use iced::{Alignment, Color, Element, Length};
use oe_core::device::EmuPhase;
use oe_core::update::UpdatePhase;
use oe_engine::profiles::ProfileId;

use super::{account, action, apps, device, go, keys, more, settings, store, tip};
use crate::app::{App, Message, Workspace};
use crate::icons::{icon, Icon};
use crate::mapping::{MapMessage, Panel};
use crate::theme::{self, Kind};

pub fn view(app: &App) -> Element<'_, Message> {
    let t = app.tokens;
    let stage: Element<'_, Message> = if app.show_account {
        account::view(app)
    } else {
        match app.workspace {
            Workspace::Device => device::view(app),
            Workspace::Apps => apps::view(app),
            Workspace::Store => store::view(app),
            Workspace::Settings => settings::view(app),
        }
    };

    let mut main = Column::new();
    if !app.theater {
        main = main.push(strip(app));
        main = main.push(navbar(app));
        main = main.push(hairline(app));
    }
    let mut page = Stack::new().width(Length::Fill).height(Length::Fill).push(container(stage).width(Length::Fill).height(Length::Fill));
    if app.profile_menu && !app.theater {
        // A click beside the menu closes it, and does nothing else.
        page = page.push(mouse_area(space().width(Length::Fill).height(Length::Fill)).on_press(Message::ToggleProfileMenu));
        page = page.push(profile_menu(app));
    }
    main = main.push(page);

    let mut body = row![main.width(Length::Fill)];
    if !app.show_account && (app.workspace == Workspace::Device || app.theater) {
        body = body.push(container(space().width(1)).height(Length::Fill).style(theme::rule(t)));
        body = body.push(tool_rail(app));
    }
    container(body).width(Length::Fill).height(Length::Fill).style(theme::fill(t.bg)).into()
}

/// What to do with Android as the window closes, over everything.
pub(super) fn closing(app: &App) -> Element<'_, Message> {
    let t = app.tokens;
    let with = |stop| Some(Message::CloseWith { stop, always: app.close_always });
    let card = column![
        text("Android is still running").size(theme::TEXT_XL).font(theme::SEMIBOLD).color(t.text),
        super::body(t, "Stop it, and it saves itself and comes back where you left it. Kept running, it goes on without a window: apps keep playing sound and using memory, and it is here again when you open open-emulator."),
        toggler(app.close_always).label("Do the same every time").size(18).text_size(theme::TEXT_SM).on_toggle(Message::CloseAlways),
        row![
            action(t, "Stop Android and close", Kind::Primary, with(true)),
            action(t, "Keep it running", Kind::Secondary, with(false)),
            action(t, "Cancel", Kind::Ghost, Some(Message::StayOpen)),
        ]
        .spacing(8)
        .align_y(Alignment::Center),
    ]
    .spacing(16);
    let card = opaque(container(card).padding(22).max_width(520).style(theme::menu(t)));
    opaque(mouse_area(container(card).center(Length::Fill).style(theme::scrim(t))).on_press(Message::StayOpen))
}

fn hairline(app: &App) -> Element<'_, Message> {
    container(space().height(1)).width(Length::Fill).style(theme::rule(app.tokens)).into()
}

fn dot<'a>(color: Color) -> Element<'a, Message> {
    container(space().width(7).height(7))
        .style(move |_| iced::widget::container::Style {
            background: Some(iced::Background::Color(color)),
            border: iced::Border { radius: 4.0.into(), ..iced::Border::default() },
            ..iced::widget::container::Style::default()
        })
        .into()
}

/// The announcement strip: what is happening now, in a sentence, and the one thing to do about it.
/// A message from the app wins, then an update, then the device's state.
fn strip(app: &App) -> Element<'_, Message> {
    let t = app.tokens;
    let device = &app.device;
    let latest = app.update.latest_version.clone().unwrap_or_default();
    let (mark, words, link): (Option<Color>, String, Option<(&str, Message)>) = if app.mapping.recording {
        (Some(t.danger), "Recording a macro: what you do on the screen goes into it.".to_owned(), Some(("Stop", Message::Mapping(MapMessage::StopRecording))))
    } else if let Some(toast) = &app.toast {
        (None, toast.clone(), app.toast_link.clone())
    } else if app.update.phase == UpdatePhase::Ready {
        (None, format!("open-emulator {latest} is downloaded and ready."), Some(("Restart to update", Message::UpdateInstall)))
    } else if app.update.phase == UpdatePhase::Downloading {
        (None, format!("Downloading open-emulator {latest}: {}%.", app.update.percent.unwrap_or(0)), None)
    } else if let Some(error) = &device.error {
        (Some(t.danger), error.clone(), (!device.busy).then_some(("Try again", Message::DeviceStart)))
    } else if let Some(room) = device.low_room {
        let gb = room as f64 / f64::from(1 << 30);
        (Some(t.warn), format!("Only {gb:.1} GB is free on the drive with Android. When it is full, apps lose what they save."), None)
    } else if app.update.phase == UpdatePhase::Available {
        (None, format!("open-emulator {latest} is out."), Some(("Download it", Message::UpdateDownload)))
    } else if app.update.phase == UpdatePhase::Error {
        (Some(t.warn), app.update.message.clone().unwrap_or_else(|| "Updating failed.".into()), Some(("Try again", Message::UpdateCheck)))
    } else {
        match device.phase {
            EmuPhase::Running if device.boot_completed => {
                let version = match (&device.android_version, device.api) {
                    (Some(version), Some(api)) => format!("Android {version} (API {api}) is running."),
                    (Some(version), None) => format!("Android {version} is running."),
                    _ => "Android is running.".to_owned(),
                };
                (Some(t.ok), version, Some(("Open your apps", Message::Select(Workspace::Apps))))
            }
            EmuPhase::Running => (Some(t.warn), "Android is booting.".to_owned(), None),
            EmuPhase::Starting => (Some(t.warn), "Android is starting.".to_owned(), None),
            EmuPhase::Stopping => (Some(t.warn), "Android is stopping.".to_owned(), None),
            EmuPhase::Stopped if !device.provisioned => {
                (Some(t.idle), "This device hasn’t been prepared yet.".to_owned(), (!device.busy).then_some(("Prepare it", Message::DevicePrepare)))
            }
            EmuPhase::Stopped => (Some(t.idle), "Android is stopped.".to_owned(), (!device.busy).then_some(("Start it", Message::DeviceStart))),
            EmuPhase::Unknown => (Some(t.idle), "Looking for the device.".to_owned(), None),
        }
    };
    let mut line = row![].spacing(10).align_y(Alignment::Center);
    if let Some(color) = mark {
        line = line.push(dot(color));
    }
    line = line.push(text(shortened(words)).size(theme::TEXT_SM).font(theme::MEDIUM).color(t.text));
    if let Some((label, message)) = link {
        line = line.push(more(t, label, Some(message)));
    }
    container(line).padding([5, 16]).height(32).center_x(Length::Fill).center_y(32).style(theme::strip(t)).into()
}

/// What fits into the strip in the smallest window, with its button.
const STRIP: usize = 110;

fn shortened(words: String) -> String {
    match words.char_indices().nth(STRIP) {
        Some((end, _)) => format!("{}…", words[..end].trim_end()),
        None => words,
    }
}

const WORKSPACE_KEYS: [&str; 4] = ["1", "2", "3", "4"];

/// Graphite's bar: the mark and wordmark, sentence-case links with a menu among them, and two
/// buttons at the right: a recessed one with its keycap, and the light one.
fn navbar(app: &App) -> Element<'_, Message> {
    let t = app.tokens;
    let device = &app.device;
    let brand = row![icon(Icon::Brand, 20.0, t.text), text("open-emulator").size(theme::TEXT_LG).font(theme::SEMIBOLD).color(t.text)]
        .spacing(8)
        .align_y(Alignment::Center);

    let mut links = row![].spacing(2).align_y(Alignment::Center);
    for (index, workspace) in Workspace::ALL.into_iter().enumerate() {
        let current = app.workspace == workspace && !app.show_account;
        let link = button(text(workspace.label()).size(theme::TEXT_MD).font(theme::MEDIUM))
            .padding([6, 10])
            .style(theme::button_style(t, Kind::Link(current)))
            .on_press(Message::Select(workspace));
        links = links.push(tip(t, link, workspace.label(), &["Alt", WORKSPACE_KEYS[index]], tooltip::Position::Bottom));
    }
    // The Android version menu, as Graphite's "Features" opens one.
    let versions = button(row![text("Android").size(theme::TEXT_MD).font(theme::MEDIUM), icon(Icon::ChevronDown, 14.0, t.muted)].spacing(4).align_y(Alignment::Center))
        .padding([6, 10])
        .style(theme::button_style(t, Kind::Link(app.profile_menu)))
        .on_press_maybe((!device.busy).then_some(Message::ToggleProfileMenu));
    links = links.push(tip(t, versions, device.profile.spec().label, &[], tooltip::Position::Bottom));

    let account_label = app
        .account
        .state
        .as_ref()
        .map(|state| state.profile.display_name.clone())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "Account".to_owned());
    // Recessed, with its shortcut on a keycap: Graphite's "Log in".
    let account = button(row![text(account_label).size(theme::TEXT_SM).font(theme::SEMIBOLD), keys(t, &["Alt", "A"])].spacing(10).align_y(Alignment::Center))
        .padding([5, 6])
        .style(theme::button_style(t, if app.show_account { Kind::Nav(true) } else { Kind::Secondary }))
        .on_press(Message::ToggleAccount);

    let running = device.phase == EmuPhase::Running;
    let power: Element<'_, Message> = match (device.busy, running) {
        (true, _) if device.phase == EmuPhase::Starting => action(t, "Cancel", Kind::Secondary, Some(Message::DeviceStop)),
        (true, _) => action(t, "Working…", Kind::Secondary, None),
        (false, true) => action(t, "Stop", Kind::Secondary, Some(Message::DeviceStop)),
        (false, false) if !device.provisioned => go(t, "Prepare device", Some(Message::DevicePrepare)),
        (false, false) => go(t, "Start", Some(Message::DeviceStart)),
    };
    let hint = match device.phase {
        EmuPhase::Running => "Stop the device",
        EmuPhase::Starting if device.busy => "Give up this start",
        _ => "Start the device",
    };
    let power = tip(t, power, hint, &["Alt", "S"], tooltip::Position::Bottom);

    let bar = row![brand, space().width(28), links, space().width(Length::Fill), account, power].spacing(8).align_y(Alignment::Center);
    container(container(bar).max_width(theme::CONTENT_WIDTH).width(Length::Fill))
        .padding([0, 24])
        .height(theme::TITLEBAR_HEIGHT)
        .center_x(Length::Fill)
        .center_y(theme::TITLEBAR_HEIGHT)
        .style(theme::chrome(t))
        .into()
}

fn profile_menu(app: &App) -> Element<'_, Message> {
    let t = app.tokens;
    let mut items = column![super::section(t, "Android version")].spacing(4);
    for profile in ProfileId::ALL {
        let spec = profile.spec();
        let chosen = profile == app.device.profile;
        let mut label = row![text(spec.label).size(theme::TEXT_MD).font(theme::SEMIBOLD).color(t.text)].spacing(6).align_y(Alignment::Center);
        if chosen {
            label = label.push(icon(Icon::Check, 14.0, t.accent));
        }
        let mut entry = column![label, text(spec.description).size(theme::TEXT_SM).color(t.muted)].spacing(2);
        if spec.proprietary {
            entry = entry.push(text("Includes Google software: personal use").size(theme::TEXT_XS).color(t.warn));
        }
        items = items.push(
            button(entry).width(Length::Fill).padding([8, 10]).style(theme::button_style(t, Kind::Nav(chosen))).on_press(Message::SetProfile(profile)),
        );
    }
    items = items.push(
        container(super::quiet(
            t,
            "Each version keeps its own device and apps. Stop Android before switching. A version that isn’t on this PC yet is downloaded first, and you are asked before that.",
        ))
        .padding([6, 10]),
    );
    // Under the bar, at the start of the content column, where its link is.
    let menu = opaque(container(items).padding(8).max_width(560).style(theme::menu(t)));
    container(container(menu).max_width(theme::CONTENT_WIDTH).width(Length::Fill)).padding([8, 24]).center_x(Length::Fill).into()
}

fn tool_rail(app: &App) -> Element<'_, Message> {
    let t = app.tokens;
    let live = app.device.phase == EmuPhase::Running;
    // A tool on a chip's tile while what it controls is at work: a key map in force, a macro going.
    let tool_lit = |name: Icon, hint: &'static str, shortcut: &[&'static str], message: Option<Message>, lit: bool| -> Element<'_, Message> {
        let lit = lit && message.is_some();
        let color = match (message.is_some(), lit) {
            (false, _) => t.faint,
            (true, true) => t.text,
            (true, false) => t.text_dim,
        };
        tip(
            t,
            button(container(icon(name, 18.0, color)).center(theme::BEZEL_BUTTON))
                .padding(0)
                .width(theme::BEZEL_BUTTON)
                .height(theme::BEZEL_BUTTON)
                .style(theme::button_style(t, if lit { Kind::Chip(true) } else { Kind::Ghost }))
                .on_press_maybe(message),
            hint,
            shortcut,
            tooltip::Position::Left,
        )
    };
    let tool = |name: Icon, hint: &'static str, shortcut: &[&'static str], message: Option<Message>| tool_lit(name, hint, shortcut, message, false);
    let when_live = |message: Message| live.then_some(message);
    let mapping = &app.mapping;
    let rail = column![
        tool(Icon::Back, "Back", &["Alt", "←"], when_live(Message::Press("KEYCODE_BACK"))),
        tool(Icon::Home, "Home", &["Alt", "H"], when_live(Message::Press("KEYCODE_HOME"))),
        tool(Icon::Recents, "Recents", &["Alt", "R"], when_live(Message::Press("KEYCODE_APP_SWITCH"))),
        space().height(12),
        if app.theater {
            tool(Icon::FullscreenExit, "Exit fullscreen", &["Esc"], Some(Message::ToggleTheater))
        } else {
            tool(Icon::Fullscreen, "Fullscreen", &["F11"], Some(Message::ToggleTheater))
        },
        tool(Icon::Rotate, "Rotate", &[], when_live(Message::Rotate)),
        tool(Icon::Screenshot, "Screenshot", &["Alt", "P"], when_live(Message::Screenshot)),
        space().height(12),
        tool_lit(
            Icon::Keyboard,
            "Key mapping",
            &[],
            when_live(Message::Mapping(MapMessage::TogglePanel(Panel::Keys))),
            mapping.active() || mapping.panel == Some(Panel::Keys)
        ),
        tool_lit(
            Icon::Record,
            "Macros",
            &[],
            when_live(Message::Mapping(MapMessage::TogglePanel(Panel::Macros))),
            mapping.recording || mapping.playing.is_some() || mapping.panel == Some(Panel::Macros)
        ),
        space().height(Length::Fill),
        tool(Icon::VolumeDown, "Volume down", &[], when_live(Message::Press("KEYCODE_VOLUME_DOWN"))),
        tool(Icon::VolumeUp, "Volume up", &[], when_live(Message::Press("KEYCODE_VOLUME_UP"))),
        tool(Icon::Power, "Power", &[], when_live(Message::Press("KEYCODE_POWER"))),
    ]
    .spacing(4)
    .padding([10, 6])
    .align_x(Alignment::Center);
    container(rail).width(theme::BEZEL_WIDTH).height(Length::Fill).style(theme::chrome(t)).into()
}
