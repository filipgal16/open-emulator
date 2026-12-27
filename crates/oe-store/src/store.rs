//! The store as the rest of the app sees it: one handle over the catalogue, the guest's facts, the
//! installer and Play, with its events delivered to one callback.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use oe_engine::client::OpenEmuClient;
use oe_engine::download::{http_client, MessageHandler};

use crate::app_library::{is_valid_package_name, AppLibrary};
use crate::bundle::{inspect_package_file, package_file_label};
use crate::catalog::Catalog;
use crate::fdroid::FdroidSource;
use crate::fetch::{http_fetcher, Fetcher};
use crate::google_play::GooglePlaySource;
use crate::guest_facts::GuestFactsProbe;
use crate::image_cache::ImageCache;
use crate::installer::{http_downloader, Downloader, Installer};
use crate::local::LocalSource;
use crate::play::PlayController;
use crate::source::AppSource;
use crate::types::{AppDetail, InstallJob, InstallState, PlayGet, SourceId, StoreApp, StoreShelf, StoreState};
use crate::{err, Result};

const MAX_SEARCH_LIMIT: usize = 120;
const DEFAULT_SEARCH_LIMIT: usize = 60;
const MAX_FILES_AT_ONCE: usize = 20;
const MAX_ICON_BYTES: usize = 4 * 1024 * 1024;
/// How long after the start the F-Droid catalogue is brought up to date.
const CATALOGUE_LATER: Duration = Duration::from_secs(90);
const MAX_QUERY_CHARS: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreEvent {
    /// A job changed: progress, a new state, an error.
    Job(InstallJob),
    /// An install really landed in the guest: the cue to re-read the app list.
    Installed(String),
    /// Pictures have arrived that the last F-Droid search did not wait for.
    PicturesArrived,
    /// The name or the picture of an installed app has been read.
    AppsChanged,
    /// The catalogue or the guest's facts changed.
    IndexUpdated(StoreState),
}

pub type EventSink = Arc<dyn Fn(StoreEvent) + Send + Sync>;

/// Where the store keeps what it downloads and imports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorePaths {
    /// The app's own data folder: icons, the catalogue, downloaded and imported APKs.
    pub user_data: PathBuf,
    /// `android/apps` beside the app, listed under Local.
    pub repo_apps: PathBuf,
    /// Where bundles are unpacked, one directory per job.
    pub scratch: PathBuf,
}

pub struct Store {
    fdroid: Arc<FdroidSource>,
    google: Arc<GooglePlaySource>,
    local: Arc<LocalSource>,
    catalog: Catalog,
    facts: GuestFactsProbe,
    installer: Arc<Installer>,
    play: PlayController,
    library: AppLibrary,
    on_event: EventSink,
    on_log: MessageHandler,
}

impl Store {
    pub fn new(client: OpenEmuClient, paths: &StorePaths, on_log: MessageHandler, on_event: EventSink) -> Arc<Store> {
        let fetch = http_fetcher(http_client());
        Store::with_network(client, paths, on_log, on_event, fetch, http_downloader(http_client()))
    }

    /// [`Store::new`] over a network of the caller's choosing: a test's script.
    pub fn with_network(
        client: OpenEmuClient,
        paths: &StorePaths,
        on_log: MessageHandler,
        on_event: EventSink,
        fetch: Fetcher,
        downloader: Downloader,
    ) -> Arc<Store> {
        let log: MessageHandler = {
            let on_log = on_log.clone();
            Arc::new(move |message: &str| on_log(&format!("[store] {message}")))
        };
        let icons = Arc::new(
            ImageCache::new(paths.user_data.join("store-icons"), fetch.clone()).with_max_bytes(MAX_ICON_BYTES).with_log(log.clone()),
        );
        let google = Arc::new(GooglePlaySource::new(icons.clone(), fetch.clone()).with_log(log.clone()));
        let sink = on_event.clone();
        let fdroid = Arc::new(
            FdroidSource::new(paths.user_data.join("store-fdroid-index.json"), icons, fetch)
                .with_log(log.clone())
                .with_on_pictures(Arc::new(move || sink(StoreEvent::PicturesArrived))),
        );
        let local = Arc::new(LocalSource::new(vec![paths.repo_apps.clone()], paths.user_data.join("local-apks")));
        let catalog = Catalog::new(vec![
            local.clone() as Arc<dyn AppSource>,
            google.clone() as Arc<dyn AppSource>,
            fdroid.clone() as Arc<dyn AppSource>,
        ]);
        let library = AppLibrary::new(client.clone()).with_faces(paths.user_data.join("app-faces"), {
            let on_event = on_event.clone();
            Arc::new(move || on_event(StoreEvent::AppsChanged))
        });
        let installer = Arc::new(
            Installer::new(client.clone(), paths.user_data.join("store-apks"), downloader)
                .with_scratch_dir(paths.scratch.clone())
                .with_log(log.clone()),
        );
        let sink = on_event.clone();
        installer.on_update(Arc::new(move |job: &InstallJob| {
            sink(StoreEvent::Job(job.clone()));
            if job.state == InstallState::Done {
                sink(StoreEvent::Installed(job.resolved_package.clone().unwrap_or_else(|| job.package_name.clone())));
            }
        }));
        Arc::new(Store {
            fdroid,
            google,
            local,
            catalog,
            facts: GuestFactsProbe::new(client.clone()).with_log(log.clone()),
            installer,
            play: PlayController::new(client, library.clone()),
            library,
            on_event,
            on_log: log,
        })
    }

    pub fn state(&self) -> StoreState {
        let facts = self.facts.current();
        StoreState {
            index_ready: self.fdroid.is_ready(),
            index_error: self.fdroid.last_error(),
            index_updated_at: self.fdroid.updated_at(),
            index_app_count: self.fdroid.app_count(),
            guest_sdk: facts.sdk,
            play_available: facts.play_available,
            identity_spoofed: facts.identity_spoofed,
        }
    }

    /// Which AVD last answered the guest probe.
    pub fn avd_name(&self) -> Option<String> {
        self.facts.current().avd_name
    }

    pub fn library(&self) -> &AppLibrary {
        &self.library
    }

    pub fn play(&self) -> &PlayController {
        &self.play
    }

    /// Reads the F-Droid catalogue kept on this PC, and brings it up to date a while later, when
    /// there is less to do. Without one it is downloaded when F-Droid is first opened: it is tens
    /// of megabytes. Asks the guest about itself. All in the background.
    pub fn start(self: &Arc<Self>) {
        let installer = self.installer.clone();
        tokio::task::spawn_blocking(move || installer.delete_old_downloads());
        let store = Arc::clone(self);
        tokio::spawn(async move {
            store.fdroid.load().await;
            (store.on_event)(StoreEvent::IndexUpdated(store.state()));
            if store.fdroid.is_ready() {
                tokio::time::sleep(CATALOGUE_LATER).await;
                store.fdroid.refresh(false).await;
                (store.on_event)(StoreEvent::IndexUpdated(store.state()));
            }
        });
        let store = Arc::clone(self);
        tokio::spawn(async move {
            store.facts.probe(false).await;
        });
    }

    /// Re-asks the guest for its API level, Play presence, and identity.
    pub async fn probe_guest(&self, force: bool) -> StoreState {
        self.facts.probe(force).await;
        self.state()
    }

    pub async fn refresh_index(&self, force: bool) -> StoreState {
        self.fdroid.refresh(force).await;
        self.state()
    }

    /// Google Play's front page: popular apps and popular games. `force` reads it again now.
    pub async fn browse(&self, force: bool) -> Result<Vec<StoreShelf>> {
        self.google.browse(force).await
    }

    /// One source's matches, or why it could not answer.
    pub async fn search(self: &Arc<Self>, query: &str, source: SourceId, limit: Option<usize>) -> Result<Vec<StoreApp>> {
        if source == SourceId::Fdroid {
            self.fdroid.load().await;
            if !self.fdroid.is_ready() && self.fdroid.last_error().is_none() {
                let store = Arc::clone(self);
                tokio::spawn(async move {
                    store.fdroid.refresh(false).await;
                    (store.on_event)(StoreEvent::IndexUpdated(store.state()));
                });
            }
        }
        let query: String = query.chars().take(MAX_QUERY_CHARS).collect();
        let limit = limit.filter(|&limit| limit > 0).map_or(DEFAULT_SEARCH_LIMIT, |limit| limit.min(MAX_SEARCH_LIMIT));
        self.catalog.search_in(source, &query, self.facts.current().sdk, limit).await
    }

    /// One app's page, or why it could not be had.
    pub async fn detail(&self, source: SourceId, package_name: &str) -> Result<AppDetail> {
        if source == SourceId::Play {
            return self.google.app_details(package_name).await;
        }
        self.catalog.detail(source, package_name, self.facts.current().sdk).await.ok_or_else(|| err!("That app is no longer in the catalogue."))
    }

    /// Opens an app's listing in the Play Store on the device, for the user to press Install there:
    /// Google Play's apps are installed by Google Play. The guest is asked afresh, since the answer
    /// changes with every start, stop and switch of Android version.
    pub async fn play_get(&self, package_name: &str) -> PlayGet {
        if !is_valid_package_name(package_name) {
            return PlayGet::Failed;
        }
        let state = self.probe_guest(true).await;
        if state.guest_sdk.is_none() {
            return PlayGet::NotRunning;
        }
        if !state.play_available {
            return PlayGet::NoPlay;
        }
        if self.play.details(package_name).await { PlayGet::Opened } else { PlayGet::Failed }
    }

    /// `None` when the app or version could not be resolved. Progress arrives as events.
    pub async fn install(&self, source: SourceId, package_name: &str, version_code: Option<i64>) -> Option<InstallJob> {
        let spec = self.catalog.resolve(source, package_name, version_code, self.facts.current().sdk).await?;
        Some(self.installer.enqueue(spec))
    }

    pub fn jobs(&self) -> Vec<InstallJob> {
        self.installer.jobs()
    }

    /// Calls off an install that is waiting or downloading.
    pub fn cancel(&self, job: &str) {
        self.installer.cancel(job);
    }

    pub fn clear_finished(&self) {
        self.installer.clear_finished();
    }

    pub fn owns_file(&self, path: &str) -> bool {
        self.local.is_ours(path)
    }

    /// Deletes the app's own copy of an app file. One in a folder of the user's stays.
    pub fn forget_file(&self, id: &str) -> bool {
        self.local.forget(id)
    }

    /// Installs app files already on this PC: a drop onto the window, or a file chosen. One job
    /// per file; a file that is not an app comes back as a failed job saying why.
    pub async fn install_files(&self, paths: &[PathBuf]) -> Vec<InstallJob> {
        let mut jobs = Vec::new();
        for path in paths.iter().take(MAX_FILES_AT_ONCE) {
            jobs.push(self.install_file(path).await);
        }
        (self.on_event)(StoreEvent::IndexUpdated(self.state()));
        jobs
    }

    async fn install_file(&self, path: &Path) -> InstallJob {
        let label = package_file_label(&path.to_string_lossy());
        let file = path.to_owned();
        let inspected = tokio::task::spawn_blocking(move || inspect_package_file(&file)).await;
        match inspected {
            Ok(Ok(_)) => {}
            Ok(Err(refused)) => return self.installer.refuse(&label, &refused.0),
            Err(_) => return self.installer.refuse(&label, "This file couldn’t be read."),
        }
        let stored = match self.local.import(path).await {
            Ok(stored) => stored,
            Err(error) => {
                (self.on_log)(&format!("could not import {}: {}", path.display(), error.0));
                return self.installer.refuse(&label, "This file couldn’t be copied. Check there is free disk space, then try again.");
            }
        };
        let id = stored.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        match self.local.resolve_file(&id) {
            Some(spec) => self.installer.enqueue(spec),
            None => self.installer.refuse(&label, "This file couldn’t be read."),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use oe_engine::testing::{ok, FakeEngine};
    use oe_formats::testing::fake_apk;

    use super::*;
    use crate::fetch::FetchResponse;
    use crate::installer::DownloadRequest;

    #[tokio::test]
    async fn a_dropped_file_is_imported_installed_and_announced_and_junk_is_refused_in_the_same_list() {
        let dir = tempfile::tempdir().unwrap();
        let paths = StorePaths {
            user_data: dir.path().join("data"),
            repo_apps: dir.path().join("apps"),
            scratch: dir.path().join("scratch"),
        };
        let events = Arc::new(Mutex::new(Vec::new()));
        let seen = events.clone();
        let offline: Fetcher = Arc::new(|_| Box::pin(async { Ok(FetchResponse { status: 503, etag: None, body: Vec::new() }) }));
        let no_downloads: Downloader = Arc::new(|_: DownloadRequest| Box::pin(async { Err(crate::err!("offline")) }));
        let engine = Arc::new(FakeEngine::new().answering(|_| ok(&[])));
        let store = Store::with_network(
            OpenEmuClient::new(engine.clone()),
            &paths,
            Arc::new(|_: &str| {}),
            Arc::new(move |event| seen.lock().unwrap().push(event)),
            offline,
            no_downloads,
        );

        let apk = dir.path().join("Game.apk");
        std::fs::write(&apk, fake_apk("game")).unwrap();
        let notes = dir.path().join("notes.txt");
        std::fs::write(&notes, "hello").unwrap();
        let jobs = store.install_files(&[apk, notes]).await;
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[1].state, InstallState::Failed);

        for _ in 0..200 {
            if events.lock().unwrap().iter().any(|event| matches!(event, StoreEvent::Installed(_))) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(events.lock().unwrap().contains(&StoreEvent::Installed("Game.apk".into())));
        assert!(paths.user_data.join("local-apks").join("Game.apk").exists(), "the drop was copied in");
        assert_eq!(store.search("game", SourceId::Local, None).await.unwrap().len(), 1);
    }

    fn store_with(engine: &Arc<FakeEngine>, dir: &std::path::Path) -> Arc<Store> {
        let paths = StorePaths { user_data: dir.join("data"), repo_apps: dir.join("apps"), scratch: dir.join("scratch") };
        let offline: Fetcher = Arc::new(|_| Box::pin(async { Ok(FetchResponse { status: 503, etag: None, body: Vec::new() }) }));
        let no_downloads: Downloader = Arc::new(|_: DownloadRequest| Box::pin(async { Err(crate::err!("offline")) }));
        Store::with_network(OpenEmuClient::new(engine.clone()), &paths, Arc::new(|_: &str| {}), Arc::new(|_: StoreEvent| {}), offline, no_downloads)
    }

    /// A guest that answers the facts probe: running on API 30, with or without the Play Store.
    fn guest(play: bool) -> Arc<FakeEngine> {
        Arc::new(FakeEngine::new().answering(move |command| {
            if command.contains("OE_SDK") {
                ok(&["OE_SDK=30", "OE_FP=google/sdk_gphone_x86_64/generic_x86_64:11/RSR1.201013.001/1:user/release-keys", if play { "OE_PLAY=1" } else { "OE_PLAY=0" }])
            } else {
                ok(&[])
            }
        }))
    }

    #[tokio::test]
    async fn a_play_app_is_installed_by_opening_its_listing_in_play_on_the_device() {
        let dir = tempfile::tempdir().unwrap();
        let engine = guest(true);
        let store = store_with(&engine, dir.path());
        assert_eq!(store.play_get("com.whatsapp").await, PlayGet::Opened);
        assert!(engine.shells.lock().unwrap().iter().any(|shell| shell.starts_with("am start") && shell.contains("market://details?id=com.whatsapp")));
        assert_eq!(store.play_get("com.x; reboot").await, PlayGet::Failed);
    }

    #[tokio::test]
    async fn without_play_in_the_guest_or_without_a_guest_it_says_which() {
        let dir = tempfile::tempdir().unwrap();
        let engine = guest(false);
        assert_eq!(store_with(&engine, dir.path()).play_get("com.whatsapp").await, PlayGet::NoPlay);
        assert!(!engine.shells.lock().unwrap().iter().any(|shell| shell.starts_with("am start")), "nothing to open it in");

        let stopped = Arc::new(FakeEngine::new().answering(|_| oe_engine::testing::failed("no devices/emulators found")));
        assert_eq!(store_with(&stopped, dir.path()).play_get("com.whatsapp").await, PlayGet::NotRunning);
    }

    #[tokio::test]
    async fn a_play_search_that_cannot_reach_google_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_with(&guest(true), dir.path());
        let error = store.search("chess", SourceId::Play, None).await.unwrap_err();
        assert!(error.0.contains("HTTP 503"), "{}", error.0);
        assert!(store.browse(false).await.is_err());
        assert!(store.detail(SourceId::Fdroid, "org.missing").await.is_err());
    }
}
