//! Google Play as a store source: its catalogue, read from Google Play's public web pages, with
//! installs left to Google's own Play Store app in the guest.
//!
//! Google publishes no catalogue API. Its store pages carry their data as JSON for the page's own
//! script, in `AF_initDataCallback({key: 'ds:4', hash: '7', data: [...], sideChannel: {}})`
//! blocks, and need no account or cookie. Apps are picked out of that data by their shape, not by
//! a fixed position, so a page whose sections move around still reads. A page that stops carrying
//! the data at all is an error, and the store says so rather than waiting forever.
//!
//! Nothing is downloaded from Google here but listings and pictures. An app is installed by
//! opening its listing in the Play Store app on the device, where the user presses Install; see
//! [`crate::store::Store::play_get`].

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::join_all;
use oe_engine::download::MessageHandler;
use oe_engine::engine::BoxFuture;
use serde_json::Value;

use crate::app_library::is_valid_package_name;
use crate::fetch::{FetchRequest, Fetcher};
use crate::image_cache::ImageCache;
use crate::play::encode_uri_component;
use crate::source::{AppSource, DownloadSpec};
use crate::types::{now_ms, AppDetail, PlayInfo, SourceId, StoreApp, StoreShelf};
use crate::{err, Result};

const STORE: &str = "https://play.google.com/store";
/// English listings from the US store: the app speaks English, and prices read in one currency.
const LOCALE: &str = "hl=en&gl=US";
/// The pages are one to three megabytes; this is a sanity bound.
const MAX_PAGE_BYTES: usize = 8 * 1024 * 1024;
const PAGE_TIMEOUT: Duration = Duration::from_secs(20);
/// How long the front page is reused before it is read again.
const SHELVES_TTL_MS: i64 = 60 * 60_000;
/// The most-installed of each page: past this, a shelf runs into apps few people have heard of.
const SHELF_SIZE: usize = 30;
/// Icons are small and come over one connection; this many at once is quick and still polite.
const IMAGE_BATCH: usize = 16;
/// Pictures still missing after this show a placeholder; they keep downloading for next time.
const IMAGE_WAIT: Duration = Duration::from_secs(5);
const IMAGE_HOST: &str = "https://play-lh.googleusercontent.com/";
const MAX_SCREENSHOTS: usize = 8;
/// Two lines of a card.
const CARD_SUMMARY_CHARS: usize = 72;
/// Deeper than any page nests its data (16 at the time of writing); a bound against hostile input.
const MAX_DEPTH: usize = 64;

/// The shelves the store opens on, and the page each one is read from.
const SHELVES: [(&str, &str); 2] = [("Popular apps", "apps"), ("Popular games", "apps/category/GAME")];

/// One app as a Google Play page lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayListing {
    pub package: String,
    pub title: String,
    pub icon_url: Option<String>,
    pub developer: Option<String>,
    /// As Play prints it: "4.6".
    pub rating: Option<String>,
    pub category: Option<String>,
    /// A line for the card, from the start of the description.
    pub summary: Option<String>,
    /// "100,000,000+".
    pub installs: Option<String>,
    /// "$4.99" for a paid app; `None` when it is free.
    pub price: Option<String>,
}

/// An app's own page on Google Play.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayDetails {
    pub listing: PlayListing,
    pub description: String,
    pub ratings: Option<u64>,
    pub content_rating: Option<String>,
    pub in_app_purchases: Option<String>,
    pub screenshot_urls: Vec<String>,
}

// ── Reading a page ──────────────────────────────────────────────────────────────────────────────

/// Every `data` value of a page's `AF_initDataCallback` blocks, in page order. The blocks are
/// JavaScript (their keys are not quoted); only the `data` value inside each is JSON, and exactly
/// that one value is parsed, wherever it ends. A block whose data does not parse is skipped.
pub fn page_data(html: &str) -> Vec<Value> {
    const BLOCK: &str = "AF_initDataCallback({key:";
    const DATA: &str = "data:";
    let mut values = Vec::new();
    let mut rest = html;
    while let Some(at) = rest.find(BLOCK) {
        rest = &rest[at + BLOCK.len()..];
        let Some(data_at) = rest.find(DATA) else { break };
        // Only `'ds:4', hash: '7', ` stands between the two. A block without data must not borrow
        // a `data:` from whatever follows it.
        if rest[..data_at].contains(['}', ')', '<']) {
            continue;
        }
        let text = &rest[data_at + DATA.len()..];
        let mut stream = serde_json::Deserializer::from_str(text).into_iter::<Value>();
        if let Some(Ok(value)) = stream.next() {
            rest = &text[stream.byte_offset()..];
            values.push(value);
        }
    }
    values
}

fn at<'a>(node: &'a Value, path: &[usize]) -> Option<&'a Value> {
    path.iter().try_fold(node, |node, &index| node.get(index))
}

fn text(node: &Value, path: &[usize]) -> Option<String> {
    at(node, path)?.as_str().map(str::trim).filter(|text| !text.is_empty()).map(str::to_owned)
}

fn https(url: String) -> Option<String> {
    url.starts_with("https://").then_some(url)
}

/// The price label of a paid app; `None` for a free one.
fn price(micros: Option<&Value>, label: Option<String>) -> Option<String> {
    match micros.and_then(Value::as_i64) {
        Some(micros) if micros > 0 => Some(label.unwrap_or_else(|| "Paid".to_owned())),
        _ => None,
    }
}

/// The children of an array or an object, to walk into.
fn children(node: &Value) -> Box<dyn Iterator<Item = &Value> + '_> {
    match node {
        Value::Array(items) => Box::new(items.iter()),
        Value::Object(fields) => Box::new(fields.values()),
        _ => Box::new(std::iter::empty()),
    }
}

/// A list entry, the shape every grid of apps on Play uses: `[0][0]` the package, `[3]` the title,
/// `[1][3][2]` the icon. Without all three it is something else.
fn listing(node: &Value) -> Option<PlayListing> {
    let package = text(node, &[0, 0]).filter(|package| package.contains('.') && is_valid_package_name(package))?;
    let title = text(node, &[3])?;
    let icon_url = text(node, &[1, 3, 2]).and_then(https)?;
    Some(PlayListing {
        package,
        title,
        icon_url: Some(icon_url),
        developer: text(node, &[14]),
        rating: text(node, &[4, 0]),
        category: text(node, &[5]),
        // The whole description, in HTML: its first line makes the card's.
        summary: text(node, &[13, 1]).and_then(|description| card_summary(&description)),
        installs: text(node, &[15]),
        price: price(at(node, &[8, 1, 0, 0]), text(node, &[8, 1, 0, 2])),
    })
}

fn collect_listings(node: &Value, depth: usize, seen: &mut HashSet<String>, found: &mut Vec<PlayListing>) {
    if depth > MAX_DEPTH {
        return;
    }
    if node.is_array() {
        if let Some(listing) = listing(node) {
            if seen.insert(listing.package.clone()) {
                found.push(listing);
            }
            return;
        }
    }
    for child in children(node) {
        collect_listings(child, depth + 1, seen, found);
    }
}

/// Every app a page lists, once each, in page order.
pub fn listings(data: &[Value]) -> Vec<PlayListing> {
    let (mut seen, mut found) = (HashSet::new(), Vec::new());
    for value in data {
        collect_listings(value, 0, &mut seen, &mut found);
    }
    found
}

/// The shape of an app's own page, and of a search's top hit: `[0][0]` the title, `[68][0]` the
/// developer, `[95][0][3][2]` the icon.
fn is_details(node: &Value) -> bool {
    node.is_array()
        && text(node, &[0, 0]).is_some()
        && text(node, &[68, 0]).is_some()
        && text(node, &[95, 0, 3, 2]).is_some_and(|url| url.starts_with("https://"))
}

fn find_details(node: &Value, depth: usize) -> Option<&Value> {
    if depth > MAX_DEPTH {
        return None;
    }
    if is_details(node) {
        return Some(node);
    }
    children(node).find_map(|child| find_details(child, depth + 1))
}

fn details_from(node: &Value, package: String) -> PlayDetails {
    let summary = text(node, &[73, 0, 1]).map(|summary| html_text(&summary));
    let screenshot_urls = at(node, &[78, 0])
        .and_then(Value::as_array)
        .map(|shots| shots.iter().filter_map(|shot| text(shot, &[3, 2]).and_then(https)).take(MAX_SCREENSHOTS).collect())
        .unwrap_or_default();
    PlayDetails {
        listing: PlayListing {
            package,
            title: text(node, &[0, 0]).unwrap_or_default(),
            icon_url: text(node, &[95, 0, 3, 2]).and_then(https),
            developer: text(node, &[68, 0]),
            rating: text(node, &[51, 0, 0]),
            category: text(node, &[79, 0, 0, 0]),
            summary: summary.clone(),
            installs: text(node, &[13, 0]),
            price: price(at(node, &[57, 0, 0, 0, 0, 1, 0, 0]), text(node, &[57, 0, 0, 0, 0, 1, 0, 2])),
        },
        description: text(node, &[72, 0, 1]).map(|description| html_text(&description)).or(summary).unwrap_or_default(),
        ratings: at(node, &[51, 2, 1]).and_then(Value::as_u64),
        content_rating: text(node, &[9, 0]),
        in_app_purchases: text(node, &[19, 0]),
        screenshot_urls,
    }
}

/// An app's own page. `package` is the one asked for: the page does not repeat it anywhere easy
/// to find.
pub fn details(data: &[Value], package: &str) -> Option<PlayDetails> {
    let node = data.iter().find_map(|value| find_details(value, 0))?;
    Some(details_from(node, package.to_owned()))
}

/// `…/details?id=com.whatsapp&hl=en` -> `com.whatsapp`.
fn package_from_link(url: &str) -> Option<String> {
    let id = url.split_once("id=")?.1.split(['&', '#']).next()?;
    is_valid_package_name(id).then(|| id.to_owned())
}

/// A search page: its top hit first (an app-page shape that carries its link), then the list.
pub fn search_results(data: &[Value]) -> Vec<PlayListing> {
    let mut results: Vec<PlayListing> = Vec::new();
    if let Some(top) = data.iter().find_map(|value| find_details(value, 0)) {
        if let Some(package) = text(top, &[41, 0, 2]).and_then(|url| package_from_link(&url)) {
            results.push(details_from(top, package).listing);
        }
    }
    for listing in listings(data) {
        if !results.iter().any(|known| known.package == listing.package) {
            results.push(listing);
        }
    }
    results
}

/// "100,000,000+" -> 100000000, for putting the apps most people use first.
pub fn install_count(installs: Option<&str>) -> u64 {
    installs.map_or(0, |text| text.chars().filter(char::is_ascii_digit).collect::<String>().parse().unwrap_or(0))
}

/// Play's descriptions are HTML: line breaks, bold, links, headings. This keeps the words and the
/// breaks, with at most one blank line in a row.
pub fn html_text(html: &str) -> String {
    let mut plain = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(open) = rest.find('<') {
        plain.push_str(&rest[..open]);
        let Some(close) = rest[open..].find('>') else {
            plain.push_str(&rest[open..]);
            rest = "";
            break;
        };
        let tag = rest[open + 1..open + close].trim().to_ascii_lowercase();
        let name = tag.trim_start_matches('/').split([' ', '/']).next().unwrap_or("");
        match name {
            "br" | "p" | "div" | "h1" | "h2" | "h3" | "h4" | "ul" | "ol" => plain.push('\n'),
            "li" if !tag.starts_with('/') => plain.push_str("\n• "),
            _ => {}
        }
        rest = &rest[open + close + 1..];
    }
    plain.push_str(rest);
    let decoded = decode_entities(&plain);
    let mut out = String::with_capacity(decoded.len());
    let mut blank = 0;
    for line in decoded.lines().map(str::trim) {
        if line.is_empty() {
            blank += 1;
            if blank > 1 || out.is_empty() {
                continue;
            }
        } else {
            blank = 0;
        }
        out.push_str(line);
        out.push('\n');
    }
    out.trim().to_owned()
}

/// `&amp;`, `&#39;`, `&#x263A;`… in one pass, so `&amp;lt;` stays the text `&lt;`.
fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let decoded = rest.find(';').filter(|&end| end <= 10).and_then(|end| {
            let name = &rest[1..end];
            let c = match name {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                "nbsp" => ' ',
                _ => {
                    let code = match name.strip_prefix("#x").or_else(|| name.strip_prefix("#X")) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok(),
                        None => name.strip_prefix('#').and_then(|decimal| decimal.parse().ok()),
                    };
                    code.and_then(char::from_u32)?
                }
            };
            Some((c, end))
        });
        match decoded {
            Some((c, end)) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The first line of a description, short enough for a card.
fn card_summary(description: &str) -> Option<String> {
    let plain = html_text(description);
    let line = plain.lines().map(str::trim).find(|line| !line.is_empty())?;
    if line.chars().count() <= CARD_SUMMARY_CHARS {
        return Some(line.to_owned());
    }
    let cut: String = line.chars().take(CARD_SUMMARY_CHARS).collect();
    let cut = cut.rsplit_once(' ').map_or(cut.as_str(), |(head, _)| head).trim_end_matches([',', '.', ';', ':', '-', ' ']);
    Some(format!("{cut}…"))
}

/// The icon at the size the grid draws it, as PNG (Play's own pages ask for WebP).
fn icon_url(url: &str) -> String {
    format!("{url}=s128")
}

fn screenshot_url(url: &str) -> String {
    format!("{url}=h480")
}

// ── The source ──────────────────────────────────────────────────────────────────────────────────

#[derive(Clone)]
struct Shelves {
    fetched_at: i64,
    shelves: Vec<(String, Vec<PlayListing>)>,
}

pub struct GooglePlaySource {
    fetch: Fetcher,
    icons: Arc<ImageCache>,
    on_log: Option<MessageHandler>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
    shelves: Mutex<Option<Shelves>>,
    /// One front-page fetch at a time; a caller arriving during one waits for it and reuses it.
    fetching: tokio::sync::Mutex<()>,
}

impl GooglePlaySource {
    pub fn new(icons: Arc<ImageCache>, fetch: Fetcher) -> GooglePlaySource {
        GooglePlaySource { fetch, icons, on_log: None, now: Arc::new(now_ms), shelves: Mutex::new(None), fetching: tokio::sync::Mutex::new(()) }
    }

    pub fn with_log(mut self, on_log: MessageHandler) -> GooglePlaySource {
        self.on_log = Some(on_log);
        self
    }

    pub fn with_clock(mut self, now: impl Fn() -> i64 + Send + Sync + 'static) -> GooglePlaySource {
        self.now = Arc::new(now);
        self
    }

    fn log(&self, message: &str) {
        if let Some(on_log) = &self.on_log {
            on_log(message);
        }
    }

    fn cached(&self) -> Option<Shelves> {
        self.shelves.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// One store page's data. An error when Play cannot be reached, or sends a page without any.
    async fn page(&self, path_and_query: &str) -> Result<Vec<Value>> {
        let mut request = FetchRequest::new(format!("{STORE}/{path_and_query}"), MAX_PAGE_BYTES, PAGE_TIMEOUT);
        request.accept = Some("text/html");
        let response = (self.fetch)(request).await.map_err(|error| err!("Google Play could not be reached: {}", error.0))?;
        if !response.ok() {
            return Err(err!("Google Play answered HTTP {}", response.status));
        }
        // Megabytes of JSON: parsed off the async threads.
        let data = tokio::task::spawn_blocking(move || page_data(&String::from_utf8_lossy(&response.body)))
            .await
            .map_err(|error| err!("{error}"))?;
        if data.is_empty() {
            return Err(err!("Google Play sent a page this version cannot read"));
        }
        Ok(data)
    }

    /// Both shelves, each with the apps most people use first. A shelf that fails is left out;
    /// with none, the reason is the error.
    async fn fetch_shelves(&self) -> Result<Vec<(String, Vec<PlayListing>)>> {
        let paths: Vec<String> = SHELVES.iter().map(|(_, path)| format!("{path}?{LOCALE}")).collect();
        let pages = join_all(paths.iter().map(|path| self.page(path))).await;
        let mut shelves = Vec::new();
        let mut failure = None;
        for ((title, _), page) in SHELVES.iter().zip(pages) {
            match page {
                Ok(data) => {
                    let mut apps = listings(&data);
                    // Page order puts editorial picks with a few hundred installs near the top.
                    apps.sort_by_key(|app| std::cmp::Reverse(install_count(app.installs.as_deref())));
                    apps.truncate(SHELF_SIZE);
                    if apps.is_empty() {
                        failure = Some(err!("Google Play's page of {} listed nothing this version can read", title.to_lowercase()));
                    } else {
                        shelves.push(((*title).to_owned(), apps));
                    }
                }
                Err(error) => failure = Some(error),
            }
        }
        match failure {
            Some(error) if shelves.is_empty() => Err(error),
            _ => Ok(shelves),
        }
    }

    /// The front page: reused while fresh, otherwise fetched. A failed fetch falls back to the last
    /// one, and is an error only when there was none.
    async fn shelves(&self, force: bool) -> Result<Vec<(String, Vec<PlayListing>)>> {
        let _turn = self.fetching.lock().await;
        let cached = self.cached();
        if let Some(cached) = &cached {
            if !force && (self.now)() - cached.fetched_at < SHELVES_TTL_MS {
                return Ok(cached.shelves.clone());
            }
        }
        match self.fetch_shelves().await {
            Ok(shelves) => {
                *self.shelves.lock().unwrap_or_else(|p| p.into_inner()) = Some(Shelves { fetched_at: (self.now)(), shelves: shelves.clone() });
                let count: usize = shelves.iter().map(|(_, apps)| apps.len()).sum();
                self.log(&format!("Google Play: {count} popular apps and games"));
                Ok(shelves)
            }
            Err(error) => {
                self.log(&format!("Google Play could not be read: {}", error.0));
                cached.map(|cached| cached.shelves).ok_or(error)
            }
        }
    }

    /// Downloads the pictures not cached yet, waiting at most [`IMAGE_WAIT`]: what is late shows
    /// a placeholder now and is there next time.
    async fn fetch_images(&self, urls: Vec<String>) {
        let wanted: Vec<String> = urls.into_iter().filter(|url| url.starts_with(IMAGE_HOST) && self.icons.path_if_ready(url).is_none()).collect();
        if wanted.is_empty() {
            return;
        }
        let icons = self.icons.clone();
        let work = tokio::spawn(async move {
            for batch in wanted.chunks(IMAGE_BATCH) {
                icons.prefetch(batch).await;
            }
        });
        let _ = tokio::time::timeout(IMAGE_WAIT, work).await;
    }

    fn store_app(&self, listing: &PlayListing) -> StoreApp {
        StoreApp {
            id: format!("play:{}", listing.package),
            source: SourceId::Play,
            package_name: listing.package.clone(),
            name: listing.title.clone(),
            summary: listing.summary.clone().unwrap_or_default(),
            icon: listing.icon_url.as_deref().and_then(|url| self.icons.path_if_ready(&icon_url(url))),
            version_name: String::new(),
            version_code: 0,
            size_bytes: 0,
            license: None,
            // Play itself decides what this device can install.
            min_sdk: 0,
            abis: Vec::new(),
            categories: listing.category.iter().cloned().collect(),
            last_updated: 0,
            anti_features: Vec::new(),
            play: Some(PlayInfo {
                developer: listing.developer.clone(),
                rating: listing.rating.clone(),
                installs: listing.installs.clone(),
                price: listing.price.clone(),
                ..PlayInfo::default()
            }),
        }
    }

    fn icons_of(listings: &[PlayListing]) -> Vec<String> {
        listings.iter().filter_map(|listing| listing.icon_url.as_deref()).map(icon_url).collect()
    }

    /// The store's front page: popular apps and popular games.
    pub async fn browse(&self, force: bool) -> Result<Vec<StoreShelf>> {
        let shelves = self.shelves(force).await?;
        self.fetch_images(shelves.iter().flat_map(|(_, apps)| Self::icons_of(apps)).collect()).await;
        Ok(shelves
            .iter()
            .map(|(title, apps)| StoreShelf { title: title.clone(), apps: apps.iter().map(|listing| self.store_app(listing)).collect() })
            .collect())
    }

    /// Google Play's own search. An empty query is the front page, one shelf after the other.
    pub async fn search_apps(&self, query: &str, limit: usize) -> Result<Vec<StoreApp>> {
        let query = query.trim();
        if query.is_empty() {
            let shelves = self.browse(false).await?;
            return Ok(shelves.into_iter().flat_map(|shelf| shelf.apps).take(limit).collect());
        }
        let data = self.page(&format!("search?q={}&c=apps&{LOCALE}", encode_uri_component(query))).await?;
        let mut results = search_results(&data);
        results.truncate(limit);
        self.fetch_images(Self::icons_of(&results)).await;
        Ok(results.iter().map(|listing| self.store_app(listing)).collect())
    }

    /// An app's page: what Play says about it, its screenshots, and its description.
    pub async fn app_details(&self, package: &str) -> Result<AppDetail> {
        if !is_valid_package_name(package) {
            return Err(err!("not a package name"));
        }
        let data = self.page(&format!("apps/details?id={package}&{LOCALE}")).await?;
        let details = details(&data, package).ok_or_else(|| err!("Google Play has no page for {package}"))?;
        let mut images = Self::icons_of(std::slice::from_ref(&details.listing));
        images.extend(details.screenshot_urls.iter().map(|url| screenshot_url(url)));
        self.fetch_images(images).await;
        let mut app = self.store_app(&details.listing);
        if let Some(play) = app.play.as_mut() {
            play.ratings = details.ratings;
            play.content_rating = details.content_rating.clone();
            play.in_app_purchases = details.in_app_purchases.clone();
        }
        Ok(AppDetail {
            app,
            description: details.description,
            web_site: Some(format!("{STORE}/apps/details?id={package}")),
            source_code: None,
            screenshots: details.screenshot_urls.iter().filter_map(|url| self.icons.path_if_ready(&screenshot_url(url))).collect(),
            other_versions: Vec::new(),
        })
    }
}

impl AppSource for GooglePlaySource {
    fn id(&self) -> SourceId {
        SourceId::Play
    }

    fn search<'a>(&'a self, query: &'a str, _guest_sdk: Option<u32>, limit: usize) -> BoxFuture<'a, Result<Vec<StoreApp>>> {
        Box::pin(self.search_apps(query, limit))
    }

    fn detail<'a>(&'a self, package_name: &'a str, _guest_sdk: Option<u32>) -> BoxFuture<'a, Option<AppDetail>> {
        Box::pin(async move { self.app_details(package_name).await.ok() })
    }

    /// Play apps are installed by Play, in the guest: there is nothing here to download.
    fn resolve<'a>(&'a self, _: &'a str, _: Option<i64>, _: Option<u32>) -> BoxFuture<'a, Option<DownloadSpec>> {
        Box::pin(async { None })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use serde_json::json;

    use super::*;
    use crate::fetch::FetchResponse;
    use crate::image_cache::tests::PNG;

    /// A list entry, in the shape every grid on Play's pages uses.
    fn entry(package: &str, title: &str, installs: &str, paid: bool) -> Value {
        json!([
            [package, 7],
            [null, 2, [512, 512], [null, null, format!("{IMAGE_HOST}{package}")]],
            null,
            title,
            ["4.6", 4.5913234],
            "Board",
            null,
            null,
            [null, [[if paid { 4_990_000 } else { 0 }, "USD", if paid { "$4.99" } else { "" }]], null, [null, "Buy"]],
            null,
            null,
            null,
            null,
            [null, "Roll the dice &amp; win – it’s free!<br>Second line"],
            "Studio",
            installs
        ])
    }

    /// An app's own page, and a search's top hit, with the fields where Play keeps them.
    fn app_page(title: &str, link: Option<&str>) -> Value {
        let mut node = vec![Value::Null; 100];
        node[0] = json!([title]);
        node[9] = json!(["Everyone"]);
        node[13] = json!(["10,000,000,000+"]);
        node[19] = json!(["$0.40 - $199.99 per item"]);
        if let Some(package) = link {
            node[41] = json!([[null, null, format!("https://play.google.com/store/apps/details?id={package}&hl=en")]]);
        }
        node[51] = json!([["4.6", 4.63363], null, [null, 248_878_912]]);
        let offer = json!([null, [[0, "USD", ""]]]);
        node[57] = json!([[[[offer]]]]);
        node[68] = json!(["WhatsApp LLC"]);
        node[72] = json!([[null, "Simple, reliable <b>messaging</b>.<br><br>  <br>Free &amp; private."]]);
        node[73] = json!([[null, "Simple. Reliable. Private."]]);
        let shot = |n: u32| json!([null, null, null, [null, null, format!("{IMAGE_HOST}shot{n}")]]);
        node[78] = json!([[shot(1), shot(2)]]);
        node[79] = json!([[["Communication"]]]);
        node[95] = json!([[null, null, null, [null, null, format!("{IMAGE_HOST}icon")]]]);
        Value::Array(node)
    }

    fn page(blobs: &[Value]) -> String {
        let mut html = String::from("<!doctype html><script>window.x = {data: 1};</script>");
        for (key, blob) in blobs.iter().enumerate() {
            html.push_str(&format!("<script nonce=\"n\">AF_initDataCallback({{key: 'ds:{key}', hash: '1', data:{blob}, sideChannel: {{}}}});</script>"));
        }
        html.push_str("</html>");
        html
    }

    #[test]
    fn a_page_gives_up_the_data_of_each_block_and_nothing_else() {
        let html = format!("{}<script>AF_initDataCallback({{key: 'ds:9', hash: '2'}});</script>{}", page(&[json!([1, [2]])]), page(&[json!({"a": "b"})]));
        assert_eq!(page_data(&html), [json!([1, [2]]), json!({"a": "b"})]);
        assert!(page_data("<html>AF_initDataCallback({key: 'ds:1', data:[1, 2").is_empty(), "cut off: nothing");
        assert!(page_data("<html>AF_initDataCallback({key: 'ds:1', data:[1, ]]], sideChannel: {}});</html>").is_empty(), "malformed: skipped");
        assert!(page_data("no blocks at all").is_empty());
    }

    #[test]
    fn apps_are_found_by_their_shape_wherever_a_page_puts_them_and_only_once() {
        let mut no_icon = entry("com.no.icon", "No icon", "1+", false);
        no_icon[1] = Value::Null;
        let data = page_data(&page(&[
            json!([[[entry("com.a", "Alpha", "1,000+", false)], [[[entry("com.b", "Beta", "5+", false)]]]], no_icon]),
            json!({"53": [entry("com.a", "Alpha again", "1+", false), entry("com.c", "Gamma", "10+", true)], "x": ["not.an.app; reboot", 1]}),
            json!([entry("NoDots", "Not a package", "1+", false)]),
        ]));
        let found = listings(&data);
        assert_eq!(found.iter().map(|app| app.package.as_str()).collect::<Vec<_>>(), ["com.a", "com.b", "com.c"]);
        let alpha = &found[0];
        assert_eq!(alpha.title, "Alpha");
        assert_eq!(alpha.icon_url.as_deref(), Some("https://play-lh.googleusercontent.com/com.a"));
        assert_eq!((alpha.rating.as_deref(), alpha.category.as_deref(), alpha.developer.as_deref()), (Some("4.6"), Some("Board"), Some("Studio")));
        assert_eq!(alpha.installs.as_deref(), Some("1,000+"));
        assert_eq!(alpha.summary.as_deref(), Some("Roll the dice & win – it’s free!"), "the first line, decoded");
        assert_eq!(alpha.price, None, "free");
        assert_eq!(found[2].price.as_deref(), Some("$4.99"));
    }

    #[test]
    fn an_apps_own_page_and_a_searchs_top_hit_are_read() {
        let data = page_data(&page(&[json!([[null, [app_page("WhatsApp Messenger", None)]], [entry("com.related", "Related", "1+", false)]])]));
        let details = details(&data, "com.whatsapp").unwrap();
        assert_eq!(details.listing.package, "com.whatsapp");
        assert_eq!(details.listing.title, "WhatsApp Messenger");
        assert_eq!(details.listing.developer.as_deref(), Some("WhatsApp LLC"));
        assert_eq!(details.listing.category.as_deref(), Some("Communication"));
        assert_eq!(details.listing.rating.as_deref(), Some("4.6"));
        assert_eq!(details.listing.installs.as_deref(), Some("10,000,000,000+"));
        assert_eq!(details.listing.price, None);
        assert_eq!(details.listing.summary.as_deref(), Some("Simple. Reliable. Private."));
        assert_eq!(details.ratings, Some(248_878_912));
        assert_eq!(details.content_rating.as_deref(), Some("Everyone"));
        assert_eq!(details.in_app_purchases.as_deref(), Some("$0.40 - $199.99 per item"));
        assert_eq!(details.description, "Simple, reliable messaging.\n\nFree & private.");
        assert_eq!(details.screenshot_urls.len(), 2);

        let search = page_data(&page(&[json!([
            [app_page("WhatsApp", Some("com.whatsapp"))],
            [entry("com.whatsapp.w4b", "WhatsApp Business", "1+", false), entry("com.whatsapp", "WhatsApp", "1+", false)]
        ])]));
        let results = search_results(&search);
        assert_eq!(results.iter().map(|app| app.package.as_str()).collect::<Vec<_>>(), ["com.whatsapp", "com.whatsapp.w4b"], "top hit first, once");
    }

    #[test]
    fn descriptions_keep_their_words_and_breaks() {
        assert_eq!(html_text("a<br>b<br/><br>   <br>c &amp; d &#39;e&#39; &#x263A; &bogus; &amp;lt; <b>bold</b> <a href=\"x\">link</a>"), "a\nb\n\nc & d 'e' \u{263a} &bogus; &lt; bold link");
        assert_eq!(html_text("<ul><li>one</li><li>two</li></ul>"), "• one\n• two");
        assert_eq!(html_text("unclosed <b"), "unclosed <b");
        assert_eq!(html_text("Zażółć gęślą jaźń — 日本語 ’quoted’ &"), "Zażółć gęślą jaźń — 日本語 ’quoted’ &");
        let long = format!("{} tail", "word ".repeat(40));
        let summary = card_summary(&long).unwrap();
        assert!(summary.ends_with('…') && summary.chars().count() <= CARD_SUMMARY_CHARS + 1, "{summary}");
        assert_eq!(card_summary("Ünïcödé ".repeat(30).as_str()).map(|s| s.ends_with('…')), Some(true));
        assert_eq!(install_count(Some("10,000,000,000+")), 10_000_000_000);
        assert_eq!(install_count(None), 0);
    }

    /// A network that serves Play's pages from a table and a PNG for any picture, counting the page
    /// requests.
    struct Net {
        fetch: Fetcher,
        pages: Arc<AtomicUsize>,
        offline: Arc<AtomicBool>,
    }

    fn net(table: Vec<(&'static str, String)>) -> Net {
        let pages = Arc::new(AtomicUsize::new(0));
        let offline = Arc::new(AtomicBool::new(false));
        let (count, down) = (pages.clone(), offline.clone());
        let fetch: Fetcher = Arc::new(move |request: FetchRequest| {
            let response = if request.url.starts_with(IMAGE_HOST) {
                Ok(FetchResponse { status: 200, etag: None, body: PNG.to_vec() })
            } else if down.load(Ordering::SeqCst) {
                Err(err!("offline"))
            } else {
                count.fetch_add(1, Ordering::SeqCst);
                Ok(match table.iter().find(|(path, _)| request.url.contains(path)) {
                    Some((_, html)) => FetchResponse { status: 200, etag: None, body: html.clone().into_bytes() },
                    None => FetchResponse { status: 404, etag: None, body: Vec::new() },
                })
            };
            Box::pin(async move { response })
        });
        Net { fetch, pages, offline }
    }

    fn play_net() -> Net {
        net(vec![
            ("/store/apps/category/GAME?", page(&[json!([entry("com.game", "Game", "10,000,000+", false)])])),
            ("/store/apps?", page(&[json!([entry("com.small", "Small", "100+", false), entry("com.big", "Big", "1,000,000,000+", true)])])),
            ("/store/search?q=whats%20app&", page(&[json!([[app_page("WhatsApp", Some("com.whatsapp"))], [entry("com.whatsapp.w4b", "Business", "1+", false)]])])),
            ("/store/apps/details?id=com.whatsapp&", page(&[json!([app_page("WhatsApp", None)])])),
        ])
    }

    fn source(dir: &std::path::Path, net: &Net) -> GooglePlaySource {
        GooglePlaySource::new(Arc::new(ImageCache::new(dir.join("icons"), net.fetch.clone())), net.fetch.clone()).with_clock(|| 1_000_000)
    }

    #[tokio::test]
    async fn the_front_page_is_popular_apps_then_games_the_most_installed_first() {
        let dir = tempfile::tempdir().unwrap();
        let net = play_net();
        let play = source(dir.path(), &net);
        let shelves = play.browse(false).await.unwrap();
        assert_eq!(shelves.iter().map(|shelf| shelf.title.as_str()).collect::<Vec<_>>(), ["Popular apps", "Popular games"]);
        assert_eq!(shelves[0].apps.iter().map(|app| app.package_name.as_str()).collect::<Vec<_>>(), ["com.big", "com.small"]);
        assert!(shelves.iter().flat_map(|shelf| &shelf.apps).all(|app| app.icon.is_some()), "icons ready with the first answer");
        assert_eq!(shelves[0].apps[0].play.as_ref().and_then(|play| play.price.as_deref()), Some("$4.99"));
        assert_eq!(shelves[0].apps[0].source, SourceId::Play);
        assert_eq!(net.pages.load(Ordering::SeqCst), 2);

        assert_eq!(play.browse(false).await.unwrap(), shelves);
        assert_eq!(net.pages.load(Ordering::SeqCst), 2, "fresh enough: not fetched again");
        let everything = play.search_apps("  ", 10).await.unwrap();
        assert_eq!(everything.len(), 3, "an empty search is the front page");
    }

    #[tokio::test]
    async fn without_google_play_the_front_page_is_an_error_until_one_has_been_read() {
        let dir = tempfile::tempdir().unwrap();
        let net = play_net();
        let play = source(dir.path(), &net);
        net.offline.store(true, Ordering::SeqCst);
        let error = play.browse(false).await.unwrap_err();
        assert!(error.0.contains("could not be reached"), "{}", error.0);

        net.offline.store(false, Ordering::SeqCst);
        assert_eq!(play.browse(false).await.unwrap().len(), 2, "tried again, not stuck on the failure");
        net.offline.store(true, Ordering::SeqCst);
        assert_eq!(play.browse(true).await.unwrap().len(), 2, "a failed refresh keeps the last front page");
    }

    #[tokio::test]
    async fn a_page_with_no_data_is_an_error_not_an_empty_store() {
        let dir = tempfile::tempdir().unwrap();
        let net = net(vec![("/store/", "<html>Before you continue to Google</html>".to_owned())]);
        let play = source(dir.path(), &net);
        assert!(play.browse(false).await.unwrap_err().0.contains("cannot read"));
        assert!(play.search_apps("chess", 20).await.unwrap_err().0.contains("cannot read"));
    }

    #[tokio::test]
    async fn search_puts_the_top_hit_first_and_an_apps_page_brings_its_screenshots() {
        let dir = tempfile::tempdir().unwrap();
        let net = play_net();
        let play = source(dir.path(), &net);
        let results = play.search_apps(" whats app ", 20).await.unwrap();
        assert_eq!(results.iter().map(|app| app.package_name.as_str()).collect::<Vec<_>>(), ["com.whatsapp", "com.whatsapp.w4b"]);
        assert_eq!(results[0].id, "play:com.whatsapp");

        let detail = play.app_details("com.whatsapp").await.unwrap();
        assert_eq!(detail.app.name, "WhatsApp");
        assert_eq!(detail.app.summary, "Simple. Reliable. Private.");
        assert_eq!(detail.screenshots.len(), 2, "downloaded before the page shows");
        assert!(detail.app.icon.is_some());
        assert_eq!(detail.app.play.as_ref().and_then(|play| play.ratings), Some(248_878_912));
        assert!(play.app_details("com.x; reboot").await.is_err());
        assert!(play.app_details("com.missing").await.unwrap_err().0.contains("HTTP 404"));
        assert!(play.resolve("com.whatsapp", None, None).await.is_none(), "Play installs, not us");
    }
}
