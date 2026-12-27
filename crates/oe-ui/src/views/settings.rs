//! Settings: appearance, the identity the device reports, display and performance, storage, the
//! antivirus exclusion, and updates.

use iced::widget::{button, column, container, progress_bar, row, scrollable, slider, space, text, toggler, Column};
use iced::{Alignment, Element, Length};
use oe_core::core::SettingsState;
use oe_core::settings::{
    DeviceId, ThemeChoice, DENSITY_MAX, DENSITY_MIN, DENSITY_STEP, PICTURE_EDGES, RAM_MAX_MB, RAM_MIN_MB, RAM_STEP_MB,
};
use oe_core::update::UpdatePhase;
use oe_engine::defender::ExclusionState;
use oe_engine::host::MAX_CORES;
use oe_store::types::format_bytes;

use super::{action, body, chip, empty, keys, megabytes, page_header, quiet, section};
use crate::app::{App, Deleting, Message};
use crate::theme::{self, Kind, Tokens};

pub fn view(app: &App) -> Element<'_, Message> {
    let t = app.tokens;
    let Some(state) = &app.settings.state else {
        return empty(t, "Settings", "Loading…".into(), None);
    };
    let mut page = column![page_header(t, "Settings", "How Android looks, runs and stays up to date on this PC.")].spacing(28).max_width(720);
    page = page.push(super::acceleration(app));
    page = page.push(appearance(t, state));
    page = page.push(identity(t, state));
    page = page.push(display(app, state));
    page = page.push(performance(app, state));
    page = page.push(engine(app, state));
    page = page.push(closing(t, state));
    page = page.push(storage(app, state));
    page = page.push(phones(app, state));
    page = page.push(antivirus(app));
    page = page.push(updates(app));
    page = page.push(shortcuts(t));
    scrollable(container(page).padding([32, 24]).center_x(Length::Fill)).height(Length::Fill).into()
}

fn block<'a>(t: Tokens, title: &'a str, content: Column<'a, Message>) -> Element<'a, Message> {
    column![section(t, title), container(content.spacing(10)).padding(16).width(Length::Fill).style(theme::panel(t))].spacing(8).into()
}

fn appearance(t: Tokens, state: &SettingsState) -> Element<'_, Message> {
    let mut choices = row![].spacing(6);
    for (label, choice) in [("System", ThemeChoice::System), ("Light", ThemeChoice::Light), ("Dark", ThemeChoice::Dark)] {
        choices = choices.push(chip(t, None, label, state.settings.theme == choice, Some(Message::SetTheme(choice))));
    }
    let note = if state.settings.theme == ThemeChoice::System {
        "Follows Windows. Light or dark is an override that stays put."
    } else {
        "This window only. Windows itself is unchanged."
    };
    block(t, "Appearance", column![choices, quiet(t, note)])
}

fn identity(t: Tokens, state: &SettingsState) -> Element<'_, Message> {
    let mut list = Column::new().spacing(6);
    for device in DeviceId::ALL {
        let chosen = state.settings.device == device;
        list = list.push(
            button(column![
                text(device.label()).size(theme::TEXT_MD).font(theme::SEMIBOLD).color(t.text),
                text(device.description()).size(theme::TEXT_SM).color(t.muted),
            ]
            .spacing(2))
            .width(Length::Fill)
            .padding([8, 10])
            .style(theme::button_style(t, Kind::Nav(chosen)))
            .on_press(Message::SetDevice(device)),
        );
    }
    block(t, "Device identity", list.push(quiet(t, "Takes effect the next time you start the device.")))
}

/// A slider with an Automatic switch: off, the value is the user's; on, it is this machine's.
#[allow(clippy::too_many_arguments)]
fn slider_field<'a>(
    t: Tokens,
    label: &'a str,
    value: f64,
    automatic: bool,
    range: std::ops::RangeInclusive<f64>,
    step: f64,
    shown: String,
    advice: String,
    on_change: fn(f64) -> Message,
    on_auto: fn(bool) -> Message,
) -> Element<'a, Message> {
    let mut field = column![
        row![
            text(label).size(theme::TEXT_MD).font(theme::SEMIBOLD).color(t.text),
            space().width(Length::Fill),
            text(shown).size(theme::TEXT_MD).color(t.text_dim),
        ]
        .align_y(Alignment::Center),
    ]
    .spacing(8);
    if !automatic {
        field = field.push(slider(range, value, on_change).step(step).on_release(Message::CommitSliders));
    }
    field = field.push(toggler(automatic).label("Automatic").size(18).text_size(theme::TEXT_SM).on_toggle(on_auto));
    field = field.push(quiet(t, advice));
    field.into()
}

fn display<'a>(app: &'a App, state: &'a SettingsState) -> Element<'a, Message> {
    let t = app.tokens;
    let tuning = &state.tuning;
    let automatic = state.settings.density.is_none();
    let density = app.settings.density.unwrap_or(f64::from(tuning.density));
    let advice = if density <= 200.0 {
        "Tablet-sized: small text and a lot of room. Takes effect the next time you start the device."
    } else if density >= 400.0 {
        "Phone-sized: large text and buttons. Takes effect the next time you start the device."
    } else {
        "Takes effect the next time you start the device."
    };
    let mut sharpness = row![].spacing(6);
    for (label, edge) in [("As the window", None), ("1080p", Some(PICTURE_EDGES[0])), ("720p", Some(PICTURE_EDGES[1]))] {
        sharpness = sharpness.push(chip(t, None, label, state.settings.picture_edge == edge, Some(Message::SetPictureEdge(edge))));
    }
    block(
        t,
        "Display",
        column![
            slider_field(
                t,
                "Interface size",
                density,
                automatic,
                f64::from(DENSITY_MIN)..=f64::from(DENSITY_MAX),
                f64::from(DENSITY_STEP),
                format!("{} dpi", density.round()),
                advice.into(),
                Message::SliderDensity,
                Message::AutoDensity,
            ),
            text("Sharpness").size(theme::TEXT_MD).font(theme::SEMIBOLD).color(t.text),
            sharpness,
            quiet(t, "Fewer pixels are less work for the graphics card: heavy games run faster, and look a little softer. It changes at once."),
            toggler(state.settings.show_rate)
                .label("Show how many frames a second Android draws")
                .size(18)
                .text_size(theme::TEXT_SM)
                .on_toggle(Message::SetShowRate),
            toggler(state.settings.emulator_window)
                .label("Show the emulator's own window")
                .size(18)
                .text_size(theme::TEXT_SM)
                .on_toggle(Message::SetEmulatorWindow),
            quiet(
                t,
                "Opens Android in the emulator's own window, with its toolbar down the side, instead of inside this one. \
                 Takes effect the next time you start the device.",
            ),
        ],
    )
}

fn engine<'a>(app: &'a App, state: &'a SettingsState) -> Element<'a, Message> {
    let t = app.tokens;
    block(
        t,
        "Engine",
        column![
            toggler(state.settings.own_machine)
                .label("Run Android on open-emulator's own engine (experimental)")
                .size(18)
                .text_size(theme::TEXT_SM)
                .on_toggle(Message::SetOwnMachine),
            quiet(
                t,
                "Replaces Google's emulator with our own. It is a separate phone: apps and data from the other one are \
                 not on it, and are there again when you switch back. Takes effect the next time you \
                 start the device.",
            ),
        ],
    )
}

fn performance<'a>(app: &'a App, state: &'a SettingsState) -> Element<'a, Message> {
    let t = app.tokens;
    let tuning = &state.tuning;
    let cores = app.settings.cores.unwrap_or(f64::from(tuning.cores));
    let ram = app.settings.ram.unwrap_or(f64::from(tuning.ram_mb));
    let host_cores = f64::from(tuning.host_cpus.max(1));
    let max_cores = host_cores.min(f64::from(MAX_CORES));
    let cores_advice = if !tuning.accelerated {
        "Without acceleration, more than two cores usually makes Android slower, not faster.".to_owned()
    } else if cores >= host_cores {
        "That is every core this PC has. Windows and Android will compete for them, and both get slower.".to_owned()
    } else if cores >= max_cores {
        format!("Uses {} of this PC's {}. The emulator cannot give Android more.", cores.round(), tuning.host_cpus)
    } else {
        format!("Uses {} of this PC's {}, leaving the rest for Windows.", cores.round(), tuning.host_cpus)
    };
    let ram_advice = if ram > (tuning.host_ram_mb as f64) / 2.0 {
        format!("More than half of this PC's {}. Windows may slow down while Android is running.", megabytes(tuning.host_ram_mb as u32))
    } else if (ram - f64::from(tuning.auto_ram_mb)).abs() < 1.0 {
        format!("Gives Android {}: enough for most apps, and quick to resume.", megabytes(ram as u32))
    } else if ram > f64::from(tuning.auto_ram_mb) {
        "More memory helps large games. Resuming takes a little longer, because there is more to bring back.".to_owned()
    } else {
        format!("Less than the automatic {}. Lighter on this PC, but large games may close themselves.", megabytes(tuning.auto_ram_mb))
    };
    let graphics = match tuning.gpu_mode.as_str() {
        "host" => "This PC's graphics card",
        "swiftshader_indirect" => "Software (SwiftShader)",
        "angle_indirect" => "Software (ANGLE)",
        other => other,
    };
    let facts = column![
        quiet(t, format!("This PC: {} processors, {}", tuning.host_cpus, megabytes(tuning.host_ram_mb as u32))),
        quiet(t, format!("Graphics: {graphics}")),
        quiet(t, format!("Acceleration: {}", app.acceleration.as_ref().map_or("being looked at", |state| &state.detail))),
        quiet(t, "Running natively on Windows".to_owned()),
    ]
    .spacing(2);
    let host_ram = (tuning.host_ram_mb as f64 - 2048.0).clamp(f64::from(RAM_MIN_MB), f64::from(RAM_MAX_MB));
    block(
        t,
        "Performance",
        column![
            facts,
            slider_field(
                t,
                "Processor",
                cores,
                state.settings.cores.is_none(),
                1.0..=max_cores,
                1.0,
                format!("{} cores", cores.round()),
                cores_advice,
                Message::SliderCores,
                Message::AutoCores,
            ),
            slider_field(
                t,
                "Memory",
                ram,
                state.settings.ram_mb.is_none(),
                f64::from(RAM_MIN_MB)..=host_ram,
                f64::from(RAM_STEP_MB),
                megabytes(ram as u32),
                ram_advice,
                Message::SliderRam,
                Message::AutoRam,
            ),
        ],
    )
}

fn closing(t: Tokens, state: &SettingsState) -> Element<'_, Message> {
    let mut choices = row![].spacing(6);
    for (label, choice) in [("Ask me", None), ("Stop Android", Some(true)), ("Keep it running", Some(false))] {
        choices = choices.push(chip(t, None, label, state.settings.stop_on_close == choice, Some(Message::SetStopOnClose(choice))));
    }
    let note = "Stopped, Android saves itself and comes back where you left it. Kept running, it is there again at once, but goes on using memory without a window.";
    block(t, "When you close open-emulator", column![choices, quiet(t, note)])
}

fn storage<'a>(app: &'a App, state: &'a SettingsState) -> Element<'a, Message> {
    let t = app.tokens;
    let storage = &state.storage;
    let idle = !app.settings.working && app.settings.moving.is_none();
    let size = if storage.total_bytes > 0 { format!("{} is here right now.", format_bytes(storage.total_bytes)) } else { "Nothing is here yet.".into() };
    let mut content = column![
        text("Where Android is downloaded").size(theme::TEXT_MD).font(theme::SEMIBOLD).color(t.text),
        text(storage.root.display().to_string()).size(theme::TEXT_SM).font(theme::MONO).color(t.text_dim),
        quiet(t, format!("This is several gigabytes, the largest thing the app puts on a disk. Changing the folder moves what has already been downloaded; nothing is re-downloaded. {size}")),
        row![
            match app.settings.moving {
                Some(percent) => action(t, format!("Moving… {percent}%"), Kind::Secondary, None),
                None => action(t, if app.settings.working { "Working…" } else { "Change folder" }, Kind::Secondary, idle.then_some(Message::ChooseFolder)),
            },
            if storage.reclaimable_bytes > 0 {
                action(t, format!("Free {}", format_bytes(storage.reclaimable_bytes)), Kind::Secondary, idle.then_some(Message::FreeSpace))
            } else {
                quiet(t, "Nothing to free")
            },
        ]
        .spacing(8)
        .align_y(Alignment::Center),
    ];
    if let Some(message) = &state.last_message {
        content = content.push(body(t, message.clone()));
        if message.contains("restarts") {
            content = content.push(action(t, "Restart to apply", Kind::Primary, Some(Message::RestartApp)));
        }
    }
    block(t, "Storage", content)
}

/// The versions of Android that are here, and the phone in use: what each takes, and the way to be rid of it.
fn phones<'a>(app: &'a App, state: &'a SettingsState) -> Element<'a, Message> {
    let t = app.tokens;
    let idle = |message: Message| (!app.settings.working && app.settings.moving.is_none() && !app.device.busy).then_some(message);
    let sure = |what: Deleting, question: &'a str, answer: &'a str, message: Message| -> Option<Element<'a, Message>> {
        (app.settings.deleting == Some(what)).then(|| {
            column![
                text(question).size(theme::TEXT_SM).color(t.text_dim),
                row![action(t, answer, Kind::Danger, idle(message)), action(t, "Cancel", Kind::Secondary, Some(Message::KeepIt))].spacing(8),
            ]
            .spacing(8)
            .into()
        })
    };
    let mut content = Column::new();
    for &(profile, bytes) in &state.storage.versions {
        let in_use = profile == app.device.profile;
        let button = if in_use { quiet(t, "In use") } else { action(t, "Delete", Kind::Ghost, idle(Message::RemoveVersion(profile))) };
        content = content.push(
            row![
                text(profile.spec().label).size(theme::TEXT_MD).font(theme::SEMIBOLD).color(t.text),
                quiet(t, format_bytes(bytes)),
                space().width(Length::Fill),
                button,
            ]
            .spacing(12)
            .align_y(Alignment::Center),
        );
        let question = "Delete this Android, with the apps and files on it? This cannot be undone. Using it again means downloading it again.";
        content = content.push(sure(Deleting::Version(profile), question, "Delete it", Message::RemoveVersion(profile)));
    }
    let question = "Erase the phone you use now? Its apps, accounts, files and settings are deleted. This cannot be undone.";
    let erase = sure(Deleting::Phone, question, "Erase it", Message::ErasePhone)
        .unwrap_or_else(|| action(t, "Erase this phone", Kind::Danger, idle(Message::ErasePhone)));
    content = content.push(quiet(t, "If Android is broken and restarting it does not help, erase the phone and begin anew. Nothing is downloaded again."));
    block(t, "Android on this PC", content.push(erase))
}

fn antivirus(app: &App) -> Element<'_, Message> {
    let t = app.tokens;
    let state = app.settings.defender;
    let excluded = state == Some(ExclusionState::Excluded);
    let mut content = column![
        body(t, "Windows Defender scans every write, and a starting device writes a lot. Excluding the emulator's own folder makes starts quicker. Windows will ask for permission."),
    ];
    content = match state {
        None => content.push(quiet(t, "Asking Windows…")),
        // Windows shows the list only to administrators, which this app never is.
        Some(ExclusionState::Unknown) => content.push(
            row![
                action(t, "Exclude the folder", Kind::Secondary, Some(Message::SetDefender(true))),
                action(t, "Scan it again", Kind::Ghost, Some(Message::SetDefender(false))),
            ]
            .spacing(8),
        ),
        Some(_) => content.push(toggler(excluded).label("Exclude the emulator folder from scanning").text_size(theme::TEXT_SM).on_toggle(Message::SetDefender)),
    };
    if let Some(message) = &app.settings.defender_message {
        content = content.push(quiet(t, message.clone()));
    }
    block(t, "Antivirus", content)
}

fn updates(app: &App) -> Element<'_, Message> {
    let t = app.tokens;
    let state = &app.update;
    let current = &state.current_version;
    let (title, detail) = match state.phase {
        UpdatePhase::Unsupported => (format!("Version {current}"), state.message.clone()),
        UpdatePhase::Idle => (format!("Version {current}"), Some("New versions are looked for in the background. Nothing is downloaded until you choose to.".into())),
        UpdatePhase::Checking => ("Checking for updates…".into(), None),
        UpdatePhase::UpToDate => (format!("Version {current} is the latest"), None),
        UpdatePhase::Available => (
            format!("Version {} is available", state.latest_version.clone().unwrap_or_default()),
            Some(format!("You have {current}. It downloads only when you press the button.")),
        ),
        UpdatePhase::Downloading => (format!("Downloading {}… {}%", state.latest_version.clone().unwrap_or_else(|| "the update".into()), state.percent.unwrap_or(0)), None),
        UpdatePhase::Ready => (format!("{} is ready to install", state.latest_version.clone().unwrap_or_else(|| "The update".into())), None),
        UpdatePhase::Error => (state.message.clone().unwrap_or_else(|| "Updating failed.".into()), None),
    };
    let mut content = column![text(title).size(theme::TEXT_MD).font(theme::SEMIBOLD).color(t.text)];
    if let Some(detail) = detail {
        content = content.push(quiet(t, detail));
    }
    if state.phase == UpdatePhase::Downloading {
        content = content.push(progress_bar(0.0..=100.0, f32::from(state.percent.unwrap_or(0))).girth(6));
    }
    let button = match state.phase {
        UpdatePhase::Unsupported | UpdatePhase::Checking | UpdatePhase::Downloading => None,
        UpdatePhase::Available => Some(action(t, "Download", Kind::Primary, Some(Message::UpdateDownload))),
        UpdatePhase::Ready => Some(action(t, "Restart to update", Kind::Primary, Some(Message::UpdateInstall))),
        UpdatePhase::Error => Some(action(t, "Try again", Kind::Secondary, Some(Message::UpdateCheck))),
        UpdatePhase::UpToDate => Some(action(t, "Check again", Kind::Secondary, Some(Message::UpdateCheck))),
        UpdatePhase::Idle => Some(action(t, "Check for updates", Kind::Secondary, Some(Message::UpdateCheck))),
    };
    if let Some(button) = button {
        content = content.push(button);
    }
    block(t, "Updates", content)
}

fn shortcuts(t: Tokens) -> Element<'static, Message> {
    let mut list = Column::new().spacing(8);
    for (combo, what) in [
        (&["Alt", "1"][..], "Device"),
        (&["Alt", "2"][..], "Apps"),
        (&["Alt", "3"][..], "Store"),
        (&["Alt", "4"][..], "Settings"),
        (&["Alt", "S"][..], "Start or stop the device"),
        (&["Alt", "A"][..], "Account"),
        (&["Alt", "←"][..], "Android Back"),
        (&["Alt", "H"][..], "Android Home"),
        (&["Alt", "R"][..], "Android's recent apps"),
        (&["Alt", "P"][..], "Screenshot, saved in Pictures"),
        (&["Alt", "K"][..], "Turn key mapping on or off"),
        (&["F11"][..], "Fullscreen"),
        (&["Ctrl", "C"][..], "Copy in Android. X and V work too, and A and Z on Android 14"),
        (&["Win", "Alt", "R"][..], "Record the window as a video. Windows does this one"),
        (&["F1–F12"][..], "Play or stop the macro on that key"),
        (&["Esc"][..], "Close the current panel, menu, or fullscreen"),
    ] {
        list = list.push(row![container(keys(t, combo)).width(110), quiet(t, what)].spacing(12).align_y(Alignment::Center));
    }
    block(t, "Keyboard", list)
}
