//! The device pane: Android's screen, drawn here from the emulator's stream, when it is showing;
//! otherwise Graphite's hero, saying where the device is and what to do about it.

use iced::widget::{canvas, column, container, mouse_area, row, space, text, Row, Stack};
use iced::{Alignment, Element, Length};
use oe_core::device::{CLOSED, DeviceState, EmuPhase};

use super::controls::{self, KeyOverlay};
use super::{action, go, megabytes};
use crate::app::{App, Message};
use crate::mapping::Panel;
use crate::probe::probe;
use crate::screen::screen;
use crate::theme::{self, Kind, Tokens};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Idle {
    Checking,
    Idle,
    Starting,
    Booting,
    Waiting,
    Stopping,
}

const FIRST_RUN: &str = "First-time setup takes about a minute. You can browse Apps and the Store while this finishes. The device will be ready when you come back.";

fn kind(device: &DeviceState) -> Idle {
    match device.phase {
        EmuPhase::Stopping => Idle::Stopping,
        EmuPhase::Starting => Idle::Starting,
        _ if device.busy && device.phase != EmuPhase::Running => Idle::Starting,
        EmuPhase::Running if device.boot_completed => Idle::Waiting,
        EmuPhase::Running => Idle::Booting,
        EmuPhase::Unknown => Idle::Checking,
        EmuPhase::Stopped => Idle::Idle,
    }
}

/// The headline: a sentence, with its full stop, as Graphite's is.
fn headline(kind: Idle, device: &DeviceState) -> &'static str {
    match kind {
        Idle::Checking => "Looking for your device.",
        Idle::Idle if device.error.as_ref().is_some_and(|error| error.starts_with(CLOSED)) => "Android closed by itself.",
        Idle::Idle if device.error.is_some() => "Android couldn’t start.",
        Idle::Idle => "Your Android phone, right on this PC.",
        Idle::Starting if device.provisioned => "Starting Android.",
        Idle::Booting if device.provisioned => "Booting Android.",
        Idle::Starting | Idle::Booting => "Preparing your device.",
        Idle::Waiting => "Android is running.",
        Idle::Stopping => "Stopping Android.",
    }
}

fn copy(kind: Idle, device: &DeviceState) -> String {
    match kind {
        Idle::Checking => "Checking whether Android is already running.".into(),
        Idle::Idle if device.provisioned => "A real Android phone in one window. Start it to install apps from the Store and use them here.".into(),
        Idle::Idle => "A real Android phone in one window. The first start prepares the device and can take a few minutes.".into(),
        Idle::Starting if !device.provisioned => FIRST_RUN.into(),
        // Nobody knows yet whether it can come back.
        Idle::Starting => "Coming back to where you left it takes a few seconds, and a full start up to a minute.".into(),
        Idle::Booting if device.provisioned => "Android is up. Waiting for it to finish booting. This can take a minute the first time.".into(),
        Idle::Booting => FIRST_RUN.into(),
        Idle::Waiting => "Waiting for the first frame.".into(),
        Idle::Stopping => "The device is shutting down.".into(),
    }
}

/// The fine print under the buttons.
fn fine_print(kind: Idle, device: &DeviceState) -> Option<&'static str> {
    match kind {
        Idle::Idle if device.snapshot => Some("Android comes back where you left it. If something there is stuck, restart it instead: your apps and files stay."),
        Idle::Idle if device.provisioned => Some("This start can take up to a minute. After it, Android comes back where you left it."),
        Idle::Idle => Some("You can browse Apps and the Store while the device is prepared."),
        _ => None,
    }
}

pub fn view(app: &App) -> Element<'_, Message> {
    let t = app.tokens;
    let showing = app.mirroring && app.frame.is_some();
    // The screen sits on a deeper black; the hero on the page itself.
    let pane = probe(Message::Pane).background(if showing { t.bg_deep } else { t.bg });
    let mut layers = Stack::new().width(Length::Fill).height(Length::Fill).push(pane);
    // Nothing is drawn over an embedded guest: its window is on top of anything here anyway.
    if !app.embedded {
        let overlay: Element<'_, Message> = match &app.frame {
            // Each new frame is put on the graphics card as the window draws it, so the picture
            // never goes missing while a frame is on its way: see `crate::screen`.
            Some(picture) if app.mirroring => mouse_area(screen(picture.clone()))
                .on_move(Message::PointerMoved)
                .on_press(Message::PointerDown)
                .on_release(Message::PointerUp)
                .on_exit(Message::PointerLeft)
                .interaction(if app.aiming() { iced::mouse::Interaction::Hidden } else { iced::mouse::Interaction::None })
                .on_scroll(|delta| Message::Wheel(match delta {
                    iced::mouse::ScrollDelta::Lines { y, .. } => y,
                    iced::mouse::ScrollDelta::Pixels { y, .. } => y / 40.0,
                }))
                .into(),
            _ => placeholder(t, app),
        };
        layers = layers.push(overlay);
        // The app's keys over its screen: always while editing, otherwise when there are some to
        // show and showing them is on.
        if let Some(picture) = app.frame.as_ref().filter(|_| showing) {
            let editing = app.mapping.panel == Some(Panel::Keys);
            let shown = app.mapping.maps.enabled && app.mapping.maps.show_on_screen && !app.mapping.controls().is_empty();
            if editing || shown {
                let keys = KeyOverlay {
                    controls: app.mapping.controls(),
                    frame: (picture.width, picture.height),
                    editing,
                    selected: app.mapping.selected,
                    pending: app.mapping.pending,
                    tokens: t,
                };
                layers = layers.push(canvas(keys).width(Length::Fill).height(Length::Fill));
            }
        }
        if let Some(rate) = app.rate.filter(|_| showing && app.shows_rate()) {
            let words = text(format!("{rate} fps")).size(theme::TEXT_XS).font(theme::MONO).color(t.text_dim);
            layers = layers.push(container(container(words).padding([3, 8]).style(theme::tooltip(t))).padding(8));
        }
    }
    match app.mapping.panel {
        Some(panel) if app.device.phase == EmuPhase::Running => row![layers, controls::panel(app, panel)].into(),
        _ => layers.into(),
    }
}

/// What this device is, in one muted row, where Graphite lines up its customers' logos.
fn facts<'a>(t: Tokens, app: &'a App) -> Element<'a, Message> {
    let device = &app.device;
    let mut items = vec![device.profile.spec().label.to_owned()];
    if let Some(version) = &device.android_version {
        items.push(format!("Android {version}"));
    }
    if let Some(api) = device.api {
        items.push(format!("API {api}"));
    }
    if let Some(state) = &app.settings.state {
        items.push(format!("{} cores", state.tuning.cores));
        items.push(format!("{} memory", megabytes(state.tuning.ram_mb)));
    }
    let mut line = Row::new().spacing(22).align_y(Alignment::Center).push(text("This device").size(theme::TEXT_XS).color(t.faint));
    for item in items {
        line = line.push(text(item).size(theme::TEXT_SM).font(theme::SEMIBOLD).color(t.faint));
    }
    // A long version name leaves no room for the memory, which moves down whole.
    line.wrap().vertical_spacing(6).into()
}

fn hero<'a>(t: Tokens, left: iced::widget::Column<'a, Message>) -> Element<'a, Message> {
    super::hero(t, left.max_width(500), 300.0)
}

fn placeholder<'a>(t: Tokens, app: &'a App) -> Element<'a, Message> {
    let device = &app.device;
    let words = |title: &'a str, copy: String| {
        column![text(title).size(theme::DISPLAY_XL).font(theme::HEADLINE).color(t.text), text(copy).size(theme::TEXT_LG).color(t.muted)].spacing(18)
    };
    if app.own_window() && device.phase == EmuPhase::Running {
        let left = words(
            "Android is in its own window.",
            "“Show the emulator's own window” is on in Settings, so Android opens in a window of its own. Turn it off to see Android here.".into(),
        );
        return hero(t, left);
    }
    let kind = kind(device);
    let mut left = words(headline(kind, device), copy(kind, device));

    if let Some(error) = &device.error {
        left = left.push(text(error.clone()).size(theme::TEXT_SM).color(t.danger));
        left = left.push(super::more(t, "What happened, in full", Some(Message::Open(app.core.log_path().display().to_string()))));
    }
    if matches!(kind, Idle::Idle | Idle::Starting | Idle::Booting) {
        left = left.push(super::acceleration(app));
    }
    match kind {
        Idle::Idle => {
            let when_idle = |message| (!device.busy).then_some(message);
            let restart = device.snapshot.then(|| action(t, "Restart Android", Kind::Secondary, when_idle(Message::DeviceRestart)));
            left = left.push(
                row![
                    go(t, if device.error.is_some() { "Try again" } else { "Start device" }, when_idle(Message::DeviceStart)),
                    restart,
                    action(t, "Android version", Kind::Secondary, when_idle(Message::ToggleProfileMenu)),
                ]
                .spacing(10)
                .align_y(Alignment::Center),
            );
        }
        Idle::Starting | Idle::Booting | Idle::Waiting => {
            // There is no percentage to give, so this says where the wait is instead.
            let current = match kind {
                Idle::Starting => 0,
                Idle::Booting => 1,
                _ => 2,
            };
            let mut stages = row![].spacing(18).align_y(Alignment::Center);
            for (index, stage) in ["Start", "Boot", "Display"].into_iter().enumerate() {
                let color = match index.cmp(&current) {
                    std::cmp::Ordering::Less => t.ok,
                    std::cmp::Ordering::Equal => t.text,
                    std::cmp::Ordering::Greater => t.faint,
                };
                stages = stages.push(text(stage).size(theme::TEXT_SM).font(theme::SEMIBOLD).color(color));
            }
            if let Some(since) = app.busy_since {
                stages = stages.push(text(format!("{} s", since.elapsed().as_secs())).size(theme::TEXT_XS).color(t.faint));
            }
            left = left.push(stages);
        }
        _ => {}
    }
    if let Some(fine) = fine_print(kind, device) {
        left = left.push(text(fine).size(theme::TEXT_SM).color(t.faint));
    }
    left = left.push(space().height(14)).push(facts(t, app));
    hero(t, left)
}
