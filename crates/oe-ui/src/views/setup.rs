//! First run: which Android to download, the checks setup makes, Google's licence, the one long
//! download, and what to do if something fails.

use iced::widget::{button, column, container, progress_bar, row, scrollable, text, Column};
use iced::{Alignment, Element, Length};
use oe_core::setup::StepState;
use oe_engine::profiles::ProfileId;

use super::{action, go, quiet};
use crate::app::{App, Message};
use crate::icons::{icon, Icon};
use crate::theme::{self, Kind};

pub fn view(app: &App) -> Element<'_, Message> {
    if let Some(picked) = app.setup.picking {
        return hero(app, choose_android(app, picked));
    }
    if !app.setup.licenses.is_empty() {
        return hero(app, google_licenses(app));
    }
    let t = app.tokens;
    let setup = &app.setup;
    let failed = setup.finished && !app.setup_passed();
    let running = setup.steps.iter().find(|step| step.status == StepState::Running);
    let headline = if failed {
        "Setup could not finish".to_owned()
    } else if setup.steps.iter().all(|step| step.status == StepState::Pending) {
        "Checking this PC".to_owned()
    } else {
        running.map_or_else(|| "Getting things ready".to_owned(), |step| step.label.clone())
    };
    let detail = if failed {
        setup.steps.iter().find(|s| s.status == StepState::Fail).map(|s| s.detail.clone()).unwrap_or_default()
    } else {
        running.map(|step| step.detail.clone()).filter(|d| !d.is_empty()).unwrap_or_else(|| "Checking what this PC already has…".to_owned())
    };

    let mut steps = Column::new().spacing(10);
    for step in &setup.steps {
        let (glyph, color) = match step.status {
            StepState::Pass => (Icon::Check, t.ok),
            StepState::Warn => (Icon::Alert, t.warn),
            StepState::Fail => (Icon::X, t.danger),
            StepState::Running => (Icon::Loader, t.accent),
            StepState::Pending => (Icon::Circle, t.faint),
        };
        steps = steps.push(
            row![
                icon(glyph, 16.0, color),
                column![
                    text(step.label.clone()).size(theme::TEXT_MD).font(theme::SEMIBOLD).color(t.text),
                    text(step.detail.clone()).size(theme::TEXT_SM).color(t.muted).wrapping(text::Wrapping::WordOrGlyph),
                ]
                .spacing(2)
            ]
            .spacing(10)
            .align_y(Alignment::Start),
        );
    }

    let mut card = column![
        row![icon(Icon::Brand, 20.0, t.text), text("open-emulator").size(theme::TEXT_LG).font(theme::SEMIBOLD).color(t.text)]
            .spacing(8)
            .align_y(Alignment::Center),
        text(headline).size(theme::DISPLAY).font(theme::HEADLINE).color(t.text),
        // What failed can name a long path, which has no spaces to break a line at.
        text(detail).size(theme::TEXT_LG).color(if failed { t.danger } else { t.muted }).wrapping(text::Wrapping::WordOrGlyph),
    ]
    .spacing(14)
    .max_width(520);

    if let Some((done, total)) = setup.progress.filter(|(_, total)| setup.running && *total > 0) {
        card = card.push(progress_bar(0.0..=total as f32, done as f32).girth(6));
        card = card.push(quiet(t, format!("{} of {}", oe_store::types::format_bytes(done), oe_store::types::format_bytes(total))));
    }
    card = card.push(container(steps).padding(16).width(Length::Fill).style(theme::panel(t)));

    let mut buttons = row![].spacing(8).align_y(Alignment::Center);
    if failed {
        buttons = buttons.push(go(t, if setup.running { "Trying again…" } else { "Try again" }, (!setup.running).then_some(Message::SetupRetry)));
    }
    if setup.finished && !failed {
        buttons = buttons.push(go(t, "Continue", Some(Message::SetupContinue)));
    }
    // Out of a download that failed, or is not wanted after all. Once everything is here and only
    // unpacking is left, it is over in a minute, and there is nothing to stop.
    if failed || (setup.running && setup.progress.is_some()) {
        buttons = buttons.push(way_out(app));
    }
    if failed && !setup.running {
        buttons = buttons.push(match app.settings.moving {
            Some(percent) => action(t, format!("Moving… {percent}%"), Kind::Ghost, None),
            None => action(t, "Change folder", Kind::Ghost, Some(Message::ChooseFolder)),
        });
    }
    buttons = buttons.push(action(t, if setup.show_details { "Hide details" } else { "Details" }, Kind::Ghost, Some(Message::SetupDetails)));
    card = card.push(buttons);
    if let Some(why) = not_moved(app) {
        card = card.push(why);
    }

    if setup.show_details {
        let log = setup.log.iter().rev().take(200).rev().fold(Column::new().spacing(2), |column, line| {
            column.push(text(line.clone()).size(theme::TEXT_XS).font(theme::MONO).color(t.muted))
        });
        card = card.push(container(scrollable(log).height(220).anchor_bottom()).padding(10).width(Length::Fill).style(theme::panel(t)));
    }

    hero(app, card)
}

/// What Google gives the download out under, in full. The download waits here for somebody to agree
/// to it, or to leave by the same way out the download has.
fn google_licenses(app: &App) -> Column<'_, Message> {
    let t = app.tokens;
    let mut words = Column::new().spacing(14).width(Length::Fill);
    let texts = app.setup.licenses.len();
    for (at, open) in app.setup.licenses.iter().enumerate() {
        // The second starts far below the first, so the first says that there is one.
        let number = if texts > 1 { format!("Licence {} of {texts}: for", at + 1) } else { "For".to_owned() };
        words = words.push(text(format!("{number} {}", open.packages.join(", "))).size(theme::TEXT_SM).font(theme::SEMIBOLD).color(t.text));
        words = words.push(text(&open.license.text).size(theme::TEXT_SM).color(t.text_dim));
    }
    column![
        row![icon(Icon::Brand, 20.0, t.text), text("open-emulator").size(theme::TEXT_LG).font(theme::SEMIBOLD).color(t.text)]
            .spacing(8)
            .align_y(Alignment::Center),
        text("Google’s licence terms").size(theme::DISPLAY).font(theme::HEADLINE).color(t.text),
        text("Android is downloaded straight from Google. Please read Google’s terms: the download starts once you agree to them.")
            .size(theme::TEXT_LG)
            .color(t.muted),
        container(scrollable(words).height(300).spacing(12)).padding(16).width(Length::Fill).style(theme::panel(t)),
        row![go(t, "Agree and download", Some(Message::AgreeToLicenses)), way_out(app), super::keys(t, &["Alt", "Enter"]), quiet(t, "agrees too")]
            .spacing(8)
            .align_y(Alignment::Center),
    ]
    .spacing(14)
    .max_width(520)
}

/// Where the download goes, how much room is there, and the way to send it elsewhere.
fn folder(app: &App) -> Element<'_, Message> {
    let t = app.tokens;
    let place = app.core.download_folder().display();
    let words = match app.setup.free {
        Some(free) => format!("Everything goes to {place}, with {} free.", oe_store::types::format_bytes(free)),
        None => format!("Everything goes to {place}."),
    };
    let change = match app.settings.moving {
        Some(percent) => super::more(t, format!("Moving… {percent}%"), None),
        None => super::more(t, "Change folder", Some(Message::ChooseFolder)),
    };
    let place = row![text(words).size(theme::TEXT_SM).color(t.faint).wrapping(text::Wrapping::WordOrGlyph).width(Length::Fill), change]
        .spacing(12)
        .align_y(Alignment::Center);
    column![place].push(not_moved(app)).spacing(8).into()
}

/// Why the folder that was chosen last is not the one in use.
fn not_moved(app: &App) -> Option<Element<'_, Message>> {
    let why = app.settings.state.as_ref()?.last_message.as_ref().filter(|_| app.settings.moving.is_none())?;
    Some(text(why).size(theme::TEXT_SM).color(app.tokens.warn).wrapping(text::Wrapping::WordOrGlyph).into())
}

/// Returns to the version in use before another was asked for, or, with none, to the question.
fn way_out(app: &App) -> Element<'_, Message> {
    let (label, message) =
        if app.setup.back_to.is_some() { ("Back to the app", Message::SetupBack) } else { ("Choose another version", Message::SetupChoose) };
    action(app.tokens, label, Kind::Secondary, Some(message))
}

/// The first launch's question: which Android setup should download. Every version the Android
/// menu offers, with what it is and what it costs, and the default picked to begin with. Asked
/// again, with a way back, for a version chosen from that menu that is not on this PC yet.
fn choose_android(app: &App, picked: ProfileId) -> Column<'_, Message> {
    let t = app.tokens;
    let mut options = Column::new().spacing(4);
    let mut needed = 0;
    for (profile, size) in ProfileId::ALL.into_iter().zip(app.setup.sizes) {
        let spec = profile.spec();
        let chosen = profile == picked;
        if chosen {
            needed = size;
        }
        let mut name = row![text(spec.label).size(theme::TEXT_MD).font(theme::SEMIBOLD).color(t.text)].spacing(8).align_y(Alignment::Center);
        if profile == ProfileId::Openemu {
            name = name.push(text("Recommended").size(theme::TEXT_XS).font(theme::MEDIUM).color(t.accent));
        }
        let games = if profile.spec().arm_apps { ("Runs most games", t.ok) } else { ("Few games: those for ARM phones only do not run", t.muted) };
        let cost = if size == 0 { "Already on this PC".to_owned() } else { format!("{} to download", oe_store::types::format_bytes(size)) };
        let mut facts = row![text(cost).size(theme::TEXT_XS).color(t.muted)].spacing(10);
        facts = facts.push(text(games.0).size(theme::TEXT_XS).color(games.1));
        if spec.proprietary {
            facts = facts.push(text("Includes Google software: personal use").size(theme::TEXT_XS).color(t.warn));
        }
        let entry = row![
            icon(if chosen { Icon::Check } else { Icon::Circle }, 16.0, if chosen { t.accent } else { t.faint }),
            column![name, text(spec.description).size(theme::TEXT_SM).color(t.muted), facts].spacing(3),
        ]
        .spacing(10)
        .align_y(Alignment::Start);
        options = options.push(
            button(entry).width(Length::Fill).padding([8, 10]).style(theme::button_style(t, Kind::Nav(chosen))).on_press(Message::PickAndroid(profile)),
        );
    }

    let switching = app.setup.back_to.is_some();
    let here = needed == 0;
    let confirm = if here { "Use this version" } else { "Download and set up" };
    let (title, note) = match (switching, here) {
        (false, false) => (
            "Choose your Android",
            "Setup downloads it once and keeps it on this PC. You can switch to another version later from the Android menu.",
        ),
        (false, true) => ("Choose your Android", "It is already on this PC. You can switch to another version later from the Android menu."),
        (true, false) => (
            "Download this Android?",
            "It is not on this PC yet. Setup downloads it once, and the device you use now keeps its apps and data.",
        ),
        (true, true) => ("Use this Android?", "It is already on this PC. The device you use now keeps its apps and data."),
    };
    let mut buttons = row![go(t, confirm, Some(Message::ConfirmAndroid))].spacing(8).align_y(Alignment::Center);
    if switching {
        buttons = buttons.push(way_out(app));
    }
    column![
        row![icon(Icon::Brand, 20.0, t.text), text("open-emulator").size(theme::TEXT_LG).font(theme::SEMIBOLD).color(t.text)]
            .spacing(8)
            .align_y(Alignment::Center),
        text(title).size(theme::DISPLAY).font(theme::HEADLINE).color(t.text),
        text(note).size(theme::TEXT_LG).color(t.muted),
        folder(app),
        container(options).padding(6).width(Length::Fill).style(theme::panel(t)),
        buttons,
    ]
    .spacing(14)
    .max_width(520)
}

/// The device screen's layout, with these words.
fn hero<'a>(app: &'a App, card: Column<'a, Message>) -> Element<'a, Message> {
    let t = app.tokens;
    container(super::hero(t, card, 280.0)).style(theme::fill(t.bg)).into()
}
