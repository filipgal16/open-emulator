//! The store: Google Play's apps and games, F-Droid's open-source catalogue and the app files on
//! this PC behind one search box, an app's page, and the install queue. Google Play's apps are
//! installed by the Play Store on the device, which the Install button opens at the app.

use iced::widget::{button, column, container, image, progress_bar, row, scrollable, space, text, text_input, Column, Row};
use iced::{Alignment, Element, Length};
use oe_core::device::EmuPhase;
use oe_store::types::{format_bytes, install_blocked, AppDetail, InstallJob, InstallState, PlayInfo, SourceId, StoreApp};

use super::{action, body, cards, chip, column_of, empty, heading, more, page_header, pill, quiet, scrolling, section};
use crate::app::{App, Message, NO_PLAY};
use crate::icons::{icon, Icon};
use crate::theme::{self, Kind};

/// F-Droid's anti-features, said plainly.
fn anti_feature(id: &str) -> &str {
    match id {
        "Ads" => "Contains ads",
        "Tracking" => "Tracks you",
        "NonFreeNet" => "Uses non-free network services",
        "NonFreeAdd" => "Promotes non-free add-ons",
        "NonFreeDep" => "Depends on non-free software",
        "NonFreeAssets" => "Contains non-free assets",
        "UpstreamNonFree" => "Upstream includes non-free parts",
        "NonFreeComp" => "Includes non-free components",
        "KnownVuln" => "Has a known vulnerability",
        "DisabledAlgorithm" => "Uses a disabled algorithm",
        "NoSourceSince" => "Source is no longer available",
        "NSFW" => "Not safe for work",
        "TetheredNet" => "Needs a specific online service",
        other => other,
    }
}

fn percent(job: &InstallJob) -> Option<u64> {
    (job.bytes_total > 0).then(|| job.bytes_done.min(job.bytes_total) * 100 / job.bytes_total)
}

/// `248878912` -> "249M": a rating count as Play says it.
fn compact(count: u64) -> String {
    let (value, unit) = match count {
        1_000_000_000.. => (count as f64 / 1e9, "B"),
        1_000_000.. => (count as f64 / 1e6, "M"),
        1_000.. => (count as f64 / 1e3, "K"),
        _ => return count.to_string(),
    };
    let rounded = if value < 10.0 { format!("{value:.1}") } else { format!("{value:.0}") };
    format!("{}{unit}", rounded.trim_end_matches(".0"))
}

/// What an app's button says: its job's progress, or whether it can be installed at all. A Google
/// Play app's button opens it in Play on the device, and says its price when it has one.
fn button_label(app: &App, item: &StoreApp) -> (String, Option<Message>) {
    if item.source == SourceId::Play {
        if app.is_installed(&item.package_name) {
            return ("Installed".into(), None);
        }
        let label = item.play.as_ref().and_then(|play| play.price.clone()).unwrap_or_else(|| "Install".to_owned());
        return (label, Some(Message::StoreInstall(SourceId::Play, item.package_name.clone(), None)));
    }
    if let Some(job) = app.job_for(item.source, &item.package_name).filter(|job| !job.state.is_finished()) {
        let label = match job.state {
            InstallState::Queued => "Queued".to_owned(),
            InstallState::Downloading => percent(job).map_or_else(|| "Downloading".to_owned(), |p| format!("{p}%")),
            InstallState::Verifying => "Verifying".to_owned(),
            InstallState::Unpacking => "Unpacking".to_owned(),
            InstallState::Installing => "Installing".to_owned(),
            InstallState::Done | InstallState::Failed => "Installed".to_owned(),
        };
        return (label, None);
    }
    if app.is_installed(&item.package_name) || (item.source == SourceId::Local && app.is_file_installed(&item.package_name)) {
        return ("Installed".into(), None);
    }
    if app.store.state.guest_sdk.is_none() {
        return ("Start Android first".into(), None);
    }
    if install_blocked(item, app.store.state.guest_sdk).is_some() {
        return ("Unavailable".into(), None);
    }
    ("Install".into(), Some(Message::StoreInstall(item.source, item.package_name.clone(), None)))
}

fn app_icon<'a>(app: &'a App, item: &StoreApp, size: f32) -> Element<'a, Message> {
    let t = app.tokens;
    match item.icon.as_deref().and_then(|path| app.image_for(path)) {
        Some(handle) => image(handle.clone()).width(size).height(size).into(),
        None => {
            let initial = item.name.chars().next().unwrap_or('?').to_uppercase().to_string();
            container(text(initial).size(size * 0.45).font(theme::SEMIBOLD).color(t.text_dim))
                .center(size)
                .style(move |_| iced::widget::container::Style {
                    background: Some(iced::Background::Color(t.surface_active)),
                    border: iced::Border { radius: theme::RADIUS_MD.into(), ..iced::Border::default() },
                    ..iced::widget::container::Style::default()
                })
                .into()
        }
    }
}

pub fn view(app: &App) -> Element<'_, Message> {
    let t = app.tokens;
    let store = &app.store;
    let state = &store.state;
    let device_ready = state.guest_sdk.is_some();

    let placeholder = match store.source {
        SourceId::Play => "Search Google Play and press Enter".to_owned(),
        SourceId::Fdroid if state.index_ready => format!("Search {} open-source apps…", state.index_app_count),
        SourceId::Fdroid => "Search F-Droid…".to_owned(),
        SourceId::Local => "Search the app files on this PC…".to_owned(),
    };
    let search = text_input(&placeholder, &store.query)
        .on_input(Message::StoreQuery)
        .on_submit(Message::StoreSearch)
        .padding(8)
        .size(theme::TEXT_MD)
        .style(theme::input_style(t));

    // Graphite's feature chips, as the choice of where to look.
    let mut sources = row![].spacing(6).align_y(Alignment::Center);
    for (label, glyph, source) in [("Google Play", Icon::Store, SourceId::Play), ("F-Droid", Icon::Apps, SourceId::Fdroid), ("On this PC", Icon::Folder, SourceId::Local)] {
        sources = sources.push(chip(t, Some(glyph), label, store.source == source, Some(Message::StoreSource(source))));
    }
    let from_file = button(row![icon(Icon::Folder, 14.0, t.text), text("Install from file").size(theme::TEXT_SM).font(theme::SEMIBOLD)].spacing(6).align_y(Alignment::Center))
        .padding([7, 12])
        .style(theme::button_style(t, Kind::Secondary))
        .on_press_maybe(device_ready.then_some(Message::InstallFromFile));

    let header = column![
        page_header(t, "Find apps for your device", "Apps and games from Google Play, open-source apps from F-Droid, and app files on this PC."),
        container(row![search.width(Length::Fill), from_file].spacing(8).align_y(Alignment::Center)).max_width(680),
        sources,
    ]
    .spacing(16)
    .align_x(Alignment::Center)
    .width(Length::Fill);

    let main: Element<'_, Message> = if let Some(detail) = &store.detail {
        detail_view(app, detail)
    } else if store.opening.is_some() {
        empty(t, "Opening", "Fetching this app’s page.".to_owned(), Some(action(t, "Back", Kind::Ghost, Some(Message::StoreBack))))
    } else if store.source == SourceId::Play && store.searched.is_none() {
        shelves(app)
    } else {
        results(app)
    };

    let mut page = column![header].spacing(24);
    if let Some(message) = &store.message {
        // A Google Play app's page says this one itself, just under its Install button.
        let said_on_page = message == NO_PLAY && store.detail.as_ref().is_some_and(|detail| detail.app.play.is_some());
        if !said_on_page {
            page = page.push(super::banner(t.warn_bg, t.warn_border, t.text, message.clone()));
        }
    }
    page = page.push(row![container(main).width(Length::Fill).height(Length::Fill)].push(queue(app)).spacing(16).height(Length::Fill));
    if !device_ready {
        page = page.push(quiet(t, "Android is not running. Start it to install apps."));
    }
    container(column_of(page)).padding([32, 32]).width(Length::Fill).height(Length::Fill).into()
}

fn try_again(t: theme::Tokens, message: Message) -> Element<'static, Message> {
    action(t, "Try again", Kind::Primary, Some(message))
}

/// Google Play's front page: popular apps, then popular games.
fn shelves(app: &App) -> Element<'_, Message> {
    let t = app.tokens;
    let store = &app.store;
    if store.shelves.is_empty() {
        if let (Some(error), false) = (&store.shelves_error, store.shelves_loading) {
            return empty(t, "Couldn’t load Google Play", error.clone(), Some(try_again(t, Message::StoreRetry)));
        }
        return empty(t, "Loading Google Play", "Fetching today’s popular apps and games.".to_owned(), None);
    }
    let mut page = Column::new().spacing(12);
    for shelf in &store.shelves {
        page = page.push(section(t, shelf.title.clone()));
        page = page.push(cards(shelf.apps.iter().map(|item| card(app, item)), CARD));
        page = page.push(space().height(12));
    }
    scrolling(page)
}

fn results(app: &App) -> Element<'_, Message> {
    let t = app.tokens;
    let store = &app.store;
    if let Some(error) = &store.error {
        let title = if store.source == SourceId::Play { "Couldn’t search Google Play" } else { "Couldn’t search" };
        return empty(t, title, error.clone(), Some(try_again(t, Message::StoreRetry)));
    }
    if store.results.is_empty() {
        if store.searching {
            let sentence = if store.source == SourceId::Play { "Asking Google Play." } else { "One moment." };
            return empty(t, "Searching", sentence.to_owned(), None);
        }
        if store.source == SourceId::Fdroid && !store.state.index_ready {
            if let Some(error) = &store.state.index_error {
                return empty(t, "Couldn’t download the F-Droid catalogue", error.clone(), Some(try_again(t, Message::StoreRefreshIndex)));
            }
            return empty(t, "Fetching the catalogue", "Fetching the F-Droid catalogue. This happens once, then search is local.".to_owned(), None);
        }
        let (title, sentence) = if !store.query.trim().is_empty() {
            ("Nothing matched", store.source.empty_hint().to_owned())
        } else if store.source == SourceId::Local {
            ("No app files yet", SourceId::Local.empty_hint().to_owned())
        } else {
            ("The catalogue is empty", "The F-Droid index is downloaded once, then searched locally.".to_owned())
        };
        return empty(t, title, sentence, None);
    }
    let label = match (store.source, store.query.trim().is_empty()) {
        (SourceId::Local, true) => "On this PC",
        (_, true) => "Recently updated",
        (SourceId::Play, false) => "On Google Play",
        (_, false) => "Results",
    };
    column![section(t, label), scrolling(cards(store.results.iter().map(|item| card(app, item)), CARD))].spacing(12).into()
}

/// How wide a card may be.
const CARD: f32 = 360.0;

/// A bento card, Graphite's: a white title over grey copy, and a white pill to act on it.
fn card<'a>(app: &'a App, item: &'a StoreApp) -> Element<'a, Message> {
    let t = app.tokens;
    let (label, install) = button_label(app, item);
    let byline = match &item.play {
        Some(play) => play.developer.clone().unwrap_or_default(),
        None if item.source == SourceId::Local => format!("{} · On this PC", format_bytes(item.size_bytes)),
        None => format_bytes(item.size_bytes),
    };
    let act: Element<'a, Message> = match install {
        Some(message) => pill(t, label, Some(message)),
        None => container(text(label).size(theme::TEXT_SM).font(theme::MEDIUM).color(t.faint)).padding([5, 0]).into(),
    };
    let mut foot = row![act, space().width(Length::Fill)].spacing(8).align_y(Alignment::Center);
    if let Some(rating) = item.play.as_ref().and_then(|play| play.rating.clone()) {
        foot = foot.push(text(format!("{rating} ★")).size(theme::TEXT_XS).color(t.faint));
    }
    foot = foot.push(icon(Icon::ArrowRight, 14.0, t.faint));
    let tile = column![
        row![
            app_icon(app, item, 40.0),
            column![text(item.name.clone()).size(theme::TEXT_LG).font(theme::SEMIBOLD).color(t.text), text(byline).size(theme::TEXT_XS).color(t.faint)].spacing(2)
        ]
        .spacing(12)
        .align_y(Alignment::Center),
        text(item.summary.clone()).size(theme::TEXT_SM).color(t.muted).height(38),
        foot,
    ]
    .spacing(12);
    button(tile).width(Length::Fill).padding(18).style(theme::card_button(t)).on_press(Message::StoreOpen(item.source, item.package_name.clone())).into()
}

fn fact<'a>(t: theme::Tokens, key: &'a str, value: String) -> Element<'a, Message> {
    column![text(key).size(theme::TEXT_XS).color(t.faint), text(value).size(theme::TEXT_SM).color(t.text)].spacing(2).into()
}

/// What Google Play says about the app, in a row, and what to know before installing it.
fn play_facts<'a>(app: &'a App, play: &'a PlayInfo, category: Option<&'a String>) -> Column<'a, Message> {
    let t = app.tokens;
    let state = &app.store.state;
    let mut facts = Row::new().spacing(28);
    if let Some(rating) = &play.rating {
        let count = play.ratings.map(|count| format!(" ({} ratings)", compact(count))).unwrap_or_default();
        facts = facts.push(fact(t, "Rating", format!("{rating} ★{count}")));
    }
    if let Some(installs) = &play.installs {
        facts = facts.push(fact(t, "Downloads", installs.clone()));
    }
    if let Some(category) = category {
        facts = facts.push(fact(t, "Category", category.clone()));
    }
    if let Some(content) = &play.content_rating {
        facts = facts.push(fact(t, "Rated", content.clone()));
    }
    facts = facts.push(fact(t, "Price", play.price.clone().unwrap_or_else(|| "Free".to_owned())));
    let mut part = column![facts].spacing(16);
    if state.guest_sdk.is_none() {
        part = part.push(super::banner(t.warn_bg, t.warn_border, t.text, "Start the device to install apps from Google Play: the Play Store inside Android does the installing.".to_owned()));
    } else if !state.play_available {
        part = part.push(super::banner(t.warn_bg, t.warn_border, t.text, NO_PLAY.to_owned()));
        part = part.push(row![
            action(t, "Switch to “Play Store”", Kind::Secondary, (!app.device.busy).then_some(Message::SwitchToPlay)),
            action(t, "Look in F-Droid", Kind::Ghost, Some(Message::StoreSource(SourceId::Fdroid))),
        ].spacing(8));
    } else if state.identity_spoofed {
        part = part.push(super::banner(
            t.warn_bg,
            t.warn_border,
            t.text,
            "The device is reporting as another phone, and Play may refuse to sign in because of it. Set Device identity to Default in Settings.".to_owned(),
        ));
    }
    if let Some(purchases) = &play.in_app_purchases {
        part = part.push(column![section(t, "Things to know"), body(t, format!("In-app purchases: {purchases}"))].spacing(4));
    }
    part
}

fn detail_view<'a>(app: &'a App, detail: &'a AppDetail) -> Element<'a, Message> {
    let t = app.tokens;
    let item = &detail.app;
    let guest_sdk = app.store.state.guest_sdk;
    let (mut label, mut install) = button_label(app, item);
    if app.device.phase == EmuPhase::Stopped && app.device.provisioned && install.is_none() && guest_sdk.is_none() {
        (label, install) = ("Start Android".to_owned(), (!app.device.busy).then_some(Message::DeviceStart));
    }
    let byline = item.play.as_ref().and_then(|play| play.developer.clone()).unwrap_or_else(|| item.summary.clone());

    // The copy the app made of a file dropped on it; the file itself is where it was.
    let ours = item.source == SourceId::Local && app.core.owns_app_file(&item.summary);
    let mut page = column![
        action(t, "Back", Kind::Ghost, Some(Message::StoreBack)),
        row![
            app_icon(app, item, 64.0),
            column![heading(t, item.name.clone()), body(t, byline)].spacing(4),
            space().width(Length::Fill),
            if ours { action(t, "Delete this copy", Kind::Ghost, Some(Message::StoreForget(item.package_name.clone()))) } else { space().into() },
            action(t, label, Kind::Primary, install)
        ]
        .spacing(16)
        .align_y(Alignment::Center),
    ]
    .spacing(16);

    match &item.play {
        Some(play) => {
            if !item.summary.is_empty() {
                page = page.push(body(t, item.summary.clone()));
            }
            page = page.push(play_facts(app, play, item.categories.first()));
        }
        None => {
            page = page.push(
                row![
                    fact(t, "Version", if item.version_name.is_empty() { "Unknown".into() } else { item.version_name.clone() }),
                    fact(t, "Size", format_bytes(item.size_bytes)),
                    fact(t, "Licence", item.license.clone().unwrap_or_else(|| "Unknown".into())),
                    fact(t, "Minimum API", if item.min_sdk == 0 { "Unknown".into() } else { item.min_sdk.to_string() }),
                    fact(t, "Source", item.source.label().to_owned()),
                ]
                .spacing(28),
            );
            if install_blocked(item, guest_sdk).is_some() {
                let sentence = if guest_sdk.is_none() {
                    "Start the device to see whether this app can run on it.".to_owned()
                } else {
                    format!("This build needs API {}. This device is on API {}, so it can’t install.", item.min_sdk, guest_sdk.unwrap_or(0))
                };
                page = page.push(super::banner(t.warn_bg, t.warn_border, t.text, sentence));
            }
            page = page.push(
                column![section(t, "Native code"), body(t, if item.abis.is_empty() { "None: runs on any device".to_owned() } else { item.abis.join(", ") })]
                    .spacing(4),
            );
            if !item.anti_features.is_empty() {
                let things = item.anti_features.iter().fold(Column::new().spacing(2), |column, id| column.push(body(t, format!("• {}", anti_feature(id)))));
                page = page.push(column![section(t, "Things to know"), things].spacing(4));
            }
        }
    }
    if !detail.screenshots.is_empty() {
        let shots = detail.screenshots.iter().filter_map(|path| app.image_for(path)).map(|handle| image(handle.clone()).height(280).into());
        page = page.push(scrollable(Row::with_children(shots).spacing(8)).direction(scrollable::Direction::Horizontal(scrollable::Scrollbar::default())));
    }
    if !detail.description.is_empty() {
        page = page.push(column![section(t, "About"), body(t, detail.description.clone())].spacing(4));
    }
    let website = if item.play.is_some() { "On Google Play" } else { "Website" };
    for (key, value) in [(website, &detail.web_site), ("Source code", &detail.source_code)] {
        if let Some(value) = value {
            page = page.push(column![section(t, key), more(t, value.clone(), Some(Message::Open(value.clone())))].spacing(4));
        }
    }
    if !detail.other_versions.is_empty() {
        let mut versions = Column::new().spacing(6);
        for version in &detail.other_versions {
            let blocked = guest_sdk.is_some_and(|sdk| version.min_sdk > sdk);
            let note = if blocked {
                format!("This build needs API {}. This device is on API {}.", version.min_sdk, guest_sdk.unwrap_or(0))
            } else {
                format_bytes(version.size_bytes)
            };
            versions = versions.push(
                row![
                    text(version.version_name.clone()).size(theme::TEXT_SM).font(theme::SEMIBOLD).color(t.text),
                    text(note).size(theme::TEXT_XS).color(t.faint),
                    space().width(Length::Fill),
                    action(
                        t,
                        "Install",
                        Kind::Secondary,
                        (!blocked && guest_sdk.is_some()).then(|| Message::StoreInstall(item.source, item.package_name.clone(), Some(version.version_code)))
                    ),
                ]
                .spacing(12)
                .align_y(Alignment::Center),
            );
        }
        page = page.push(column![section(t, "Other versions"), versions].spacing(6));
    }
    scrolling(page.padding([0, 4]))
}

/// What is being installed, beside the page, if anything is.
fn queue(app: &App) -> Option<Element<'_, Message>> {
    let t = app.tokens;
    if app.store.jobs.is_empty() {
        return None;
    }
    let mut title = row![section(t, "Installs"), space().width(Length::Fill)].align_y(Alignment::Center);
    if app.store.jobs.iter().any(|job| job.state.is_finished()) {
        title = title.push(more(t, "Clear", Some(Message::StoreClear)));
    }
    let mut list = column![title].spacing(10);
    for job in app.store.jobs.iter().take(12) {
        let (title, detail) = match job.state {
            InstallState::Queued => ("Queued".to_owned(), "Waiting to start".to_owned()),
            InstallState::Downloading => (
                percent(job).map_or_else(|| "Downloading".to_owned(), |p| format!("Downloading · {p}%")),
                format!("{} of {}", format_bytes(job.bytes_done), format_bytes(job.bytes_total)),
            ),
            InstallState::Verifying => ("Verifying".to_owned(), "Checking the file against its published digest".to_owned()),
            InstallState::Unpacking => (
                percent(job).map_or_else(|| "Unpacking".to_owned(), |p| format!("Unpacking · {p}%")),
                "Getting this app’s files ready".to_owned(),
            ),
            InstallState::Installing => ("Installing".to_owned(), "Writing into the device".to_owned()),
            InstallState::Done => ("Installed".to_owned(), job.error.clone().unwrap_or_else(|| "Ready to open from Apps".to_owned())),
            InstallState::Failed => ("Couldn’t install".to_owned(), job.error.clone().unwrap_or_else(|| "Something went wrong".to_owned())),
        };
        let color = match job.state {
            InstallState::Failed => t.danger,
            InstallState::Done => t.ok,
            _ => t.text,
        };
        let mut entry = column![
            text(job.label.clone()).size(theme::TEXT_SM).font(theme::SEMIBOLD).color(t.text),
            text(title).size(theme::TEXT_XS).color(color),
            text(detail).size(theme::TEXT_XS).color(t.faint),
        ]
        .spacing(2);
        if !job.state.is_finished() {
            let fraction = percent(job).unwrap_or(0) as f32;
            entry = entry.push(progress_bar(0.0..=100.0, fraction).girth(4));
        }
        if matches!(job.state, InstallState::Queued | InstallState::Downloading) {
            entry = entry.push(more(t, "Cancel", Some(Message::StoreCancel(job.id.clone()))));
        }
        // A file that was turned away has nothing to try again with.
        if job.state == InstallState::Failed && job.package_name != job.label {
            entry = entry.push(more(t, "Try again", app.store.state.guest_sdk.map(|_| Message::StoreAgain(job.id.clone()))));
        }
        list = list.push(entry);
    }
    Some(container(scrollable(list)).padding(12).width(260).height(Length::Fill).style(theme::panel(t)).into())
}

#[cfg(test)]
mod tests {
    use super::compact;

    #[test]
    fn rating_counts_read_the_way_play_prints_them() {
        assert_eq!(compact(248_878_912), "249M");
        assert_eq!(compact(1_500), "1.5K");
        assert_eq!(compact(2_000_000), "2M");
        assert_eq!(compact(12_400_000_000), "12B");
        assert_eq!(compact(999), "999");
    }
}
