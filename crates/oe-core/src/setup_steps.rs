//! The first-run steps for the native Windows runtime.
//!
//! Installing a Linux distribution, apt-getting a JDK, syncing a shell backend into it, and
//! checking for `tar.exe` are all gone: archives are unpacked here, natively. What is left is the
//! work that was always the real cost: acceleration, the download, and the first boot.

use std::future::Future;
use std::sync::Arc;

use tokio::sync::watch;

use oe_engine::acceleration::detect_acceleration;
use oe_engine::client::OpenEmuClient;
use oe_engine::download::{http_client, DownloadProgress, ProgressHandler};
use oe_engine::engine::BoxFuture;
use oe_engine::env_file::GuestProfile;
use oe_engine::host::GuestTuning;
use oe_engine::layout::{system_image_path, SdkLayout};
use oe_engine::rom_profile::{recipe_for_profile, rom_params};
use oe_engine::sdk::dependencies::{download_dependencies, format_bytes, resolve_dependencies, unpack_dependencies, DependencyPlan, OpenLicense};
use oe_engine::sdk::licenses::accept_all;
use oe_engine::sdk::repository::SdkLicense;
use oe_engine::{no_log, LogHandler, LogStream};
use oe_formats::builder::{build_rom, rom_key_dir, rom_state, BuildOptions};
use oe_formats::recipe::RomParams;

use crate::setup::{CheckResult, Step};
use crate::{err, Result};

pub type ProfileSource = Arc<dyn Fn() -> Result<GuestProfile> + Send + Sync>;
pub type TuningSource = Arc<dyn Fn(&GuestProfile) -> BoxFuture<'static, GuestTuning> + Send + Sync>;
pub type ProgressSink = Arc<dyn Fn(Option<(u64, u64)>) + Send + Sync>;
pub type LicenseSink = Arc<dyn Fn(Vec<OpenLicense>) + Send + Sync>;

pub struct NativeSetupContext {
    pub layout: SdkLayout,
    pub client: OpenEmuClient,
    /// The profile setup is for, read live: switching profile changes what "downloaded" means.
    pub profile: ProfileSource,
    /// The tuning the engine will start a profile with: the engine's own, not a second
    /// derivation. `None` gives the ROM no facts rather than made-up ones.
    pub tuning: Option<TuningSource>,
    /// Bytes done and in all, as they arrive, so the wizard's single bar tracks the real download;
    /// both are 0 until its size is known. `None` once it has ended and what is left is this PC's
    /// own work. The bar and the way out of it belong to the first part only.
    pub on_progress: Option<ProgressSink>,
    /// Puts the licences on screen that somebody has to agree to before the download starts.
    pub on_licenses: LicenseSink,
    /// What somebody has just agreed to, in the words that were on the screen.
    pub agreed: Arc<watch::Sender<Vec<SdkLicense>>>,
    /// How often a stop was asked for. The next one stops the download, if there is one: see
    /// [`DOWNLOAD_STOPPED`]. Unpacking and building do not listen. They are over in a minute, and
    /// halfway they leave a mess.
    pub stop_download: Arc<watch::Sender<u64>>,
    /// Whether setup may turn hardware acceleration on by itself, for which Windows asks the user
    /// for permission.
    pub may_turn_on_acceleration: Arc<dyn Fn() -> bool + Send + Sync>,
}

/// What the step says after a download was stopped. What has arrived is kept.
pub const DOWNLOAD_STOPPED: &str = "The download was stopped. The next one goes on from where it was.";

pub fn build_native_steps(context: NativeSetupContext) -> Vec<Step> {
    let context = Arc::new(context);
    vec![acceleration_step(context.may_turn_on_acceleration.clone()), sdk_step(context.clone()), provisioned_step(context)]
}

/// What the ROM is told about the guest, from the facts the engine itself will start with.
///
/// Setup can run before acceleration is enabled, and the core count depends on it. That is fine:
/// at the first start the engine sees params that differ from the build's, rebuilds (it takes
/// seconds), and the new ROM id drops any snapshot taken against the old one.
async fn params_for(context: &NativeSetupContext, profile: &GuestProfile) -> RomParams {
    match &context.tuning {
        Some(tuning) => rom_params(&tuning(profile).await),
        None => RomParams::default(),
    }
}

async fn reboot_pending() -> bool {
    #[cfg(windows)]
    {
        tokio::task::spawn_blocking(oe_win::system::is_reboot_pending).await.unwrap_or(false)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn acceleration_step(may_turn_on: Arc<dyn Fn() -> bool + Send + Sync>) -> Step {
    Step {
        id: "acceleration",
        label: "Hardware acceleration",
        // Not blocking: without a hypervisor the guest still runs, just slowly. Refusing to
        // continue would be worse than a slow emulator, and the user may not be able to change
        // their firmware.
        blocking: false,
        working: Some("Turning on the Windows Hypervisor Platform. Windows will ask for permission."),
        defer_fix: false,
        may_fix_warning: Some(may_turn_on),
        check: Arc::new(|| {
            Box::pin(async {
                let state = detect_acceleration().await;
                if state.available {
                    return Ok(CheckResult::pass(state.detail));
                }
                // Windows waits for a restart, because of this feature or of something else, an
                // update of its own say. Turning anything on before that is of no use.
                if state.fixable && reboot_pending().await {
                    return Ok(CheckResult::warn(
                        "Windows is waiting for a restart. Restart it, then reopen open-emulator: hardware acceleration is looked for again.",
                    ));
                }
                Ok(if state.fixable { CheckResult::fixable(state.detail) } else { CheckResult::warn(state.detail) })
            })
        }),
        fix: Some(Arc::new(|on_log: LogHandler| {
            Box::pin(async move {
                // Only the fix that can actually work. Running DISM when the real problem is a
                // firmware setting burns a UAC prompt and changes nothing.
                if !detect_acceleration().await.fixable {
                    return Ok(());
                }
                enable_hypervisor_platform(on_log).await
            })
        })),
    }
}

#[cfg(windows)]
async fn enable_hypervisor_platform(on_log: LogHandler) -> Result<()> {
    oe_engine::acceleration::enable_whpx(on_log).await
}

#[cfg(not(windows))]
async fn enable_hypervisor_platform(_on_log: LogHandler) -> Result<()> {
    Err(err!("the Windows Hypervisor Platform exists only on Windows"))
}

fn sdk_step(context: Arc<NativeSetupContext>) -> Step {
    let for_check = context.clone();
    Step {
        id: "sdk",
        label: "Android system image",
        blocking: true,
        working: Some("Downloading Android. This is the long one, and it only happens once."),
        defer_fix: false,
        may_fix_warning: None,
        check: Arc::new(move || {
            let context = for_check.clone();
            Box::pin(async move { sdk_check(&context).await })
        }),
        fix: Some(Arc::new(move |on_log| {
            let context = context.clone();
            Box::pin(async move { sdk_fix(&context, on_log).await })
        })),
    }
}

/// Whether using `profile` means a download: neither its system image nor the one it is built from
/// is on this PC. A version that only has to be built is not one; the next start builds it.
pub fn needs_download(layout: &SdkLayout, profile: &GuestProfile) -> bool {
    let images = [Some(&profile.image_tag), profile.base_image_tag.as_ref()];
    !images.into_iter().flatten().any(|tag| system_image_path(layout, tag, profile.api_level).exists())
}

/// The emulator binary *and* the image the selected profile needs. Checking only the emulator was
/// wrong the moment there was more than one profile: switching to another guest sailed past it and
/// failed much later, long after "download Android" was the obvious remedy.
async fn sdk_check(context: &NativeSetupContext) -> Result<CheckResult> {
    let current = (context.profile)()?;
    let recipe = recipe_for_profile(&current)?;
    let layout = &context.layout;
    let have_emulator = layout.emulator.exists() && layout.adb.exists();
    let have_image = system_image_path(layout, &current.image_tag, current.api_level).exists();

    if !(have_emulator && have_image) && detect_acceleration().await.detail == oe_engine::acceleration::ARM {
        // Gigabytes of something that would hardly move.
        return Ok(CheckResult::fail(oe_engine::acceleration::ARM));
    }
    if have_emulator && have_image {
        let Some(recipe) = recipe else { return Ok(CheckResult::pass("Downloaded")) };
        // Any build passes. An outdated one is rebuilt by the engine at the next start, the one
        // moment Android is known to be stopped; failing setup over it would lock the user out of
        // an app whose guest may be running right now.
        let params = params_for(context, &current).await;
        let sdk_root = layout.sdk_root.clone();
        let name = recipe.display_name.clone();
        let state = tokio::task::spawn_blocking(move || rom_state(&sdk_root, &recipe, None, params))
            .await
            .map_err(|error| err!("checking the ROM stopped unexpectedly: {error}"))??;
        let version = state.manifest.map_or_else(|| "Built".to_owned(), |manifest| format!("{name} {}", manifest.recipe_version));
        return Ok(CheckResult::pass(if state.up_to_date {
            version
        } else {
            format!("{version}: an update is ready and applies at the next start")
        }));
    }
    if let Some(recipe) = recipe.filter(|recipe| have_emulator && system_image_path(layout, &recipe.base_tag, recipe.api_level).exists()) {
        return Ok(CheckResult::fail(format!("{} has not been built yet", recipe.display_name)));
    }
    Ok(CheckResult::fail(if have_emulator {
        format!("The {} system image is not downloaded yet", current.name)
    } else {
        "Not downloaded yet".to_owned()
    }))
}

async fn sdk_fix(context: &NativeSetupContext, on_log: LogHandler) -> Result<()> {
    if detect_acceleration().await.detail == oe_engine::acceleration::ARM {
        return Err(err!("{}", oe_engine::acceleration::ARM));
    }
    let current = (context.profile)()?;
    let recipe = recipe_for_profile(&current)?;
    let layout = &context.layout;
    // A ROM's base is at the profile's own API level: `recipe_for_profile` has just checked that.
    let base_tag = current.base_image_tag.clone().unwrap_or_else(|| current.image_tag.clone());
    let have_base =
        layout.emulator.exists() && layout.adb.exists() && system_image_path(layout, &base_tag, current.api_level).exists();

    if !have_base {
        let report = |progress: Option<(u64, u64)>| {
            if let Some(sink) = &context.on_progress {
                sink(progress);
            }
        };
        let plan = until_stopped(&context.stop_download, report, download_missing(context, &current, &on_log)).await?;
        unpack_dependencies(layout, &plan, on_log.clone()).await?;
    }

    // Our own ROM is built from the stock image just fetched. See design/openemu-rom.md.
    if let Some(recipe) = recipe {
        on_log(LogStream::Stdout, &format!("building {} from the {} image", recipe.display_name, recipe.base_tag));
        let options = (layout.sdk_root.clone(), rom_key_dir(&layout.root), params_for(context, &current).await);
        tokio::task::spawn_blocking(move || {
            let (sdk_root, key_dir, params) = options;
            let log_line = |line: &str| on_log(LogStream::Stdout, line);
            build_rom(&BuildOptions { sdk_root, key_dir, recipe, params, force: false, is_running: None, on_log: Some(&log_line) })
                .map(|_| ())
        })
        .await
        .map_err(|error| err!("the ROM build stopped unexpectedly: {error}"))??;
    }
    Ok(())
}

/// Runs `download`, reported as something that can be stopped for as long as it lasts, and stops it
/// when asked to.
async fn until_stopped<T>(
    stop: &watch::Sender<u64>,
    report: impl Fn(Option<(u64, u64)>),
    download: impl Future<Output = Result<T>>,
) -> Result<T> {
    // Listening before the first report, so a stop asked for the moment it is offered counts.
    let mut asked = stop.subscribe();
    report(Some((0, 0)));
    let downloaded = tokio::select! {
        biased;
        _ = asked.changed() => Err(err!("{DOWNLOAD_STOPPED}")),
        downloaded = download => downloaded,
    };
    report(None);
    // Asked for just as it ended, while the screen still offered it.
    if downloaded.is_ok() && asked.has_changed().unwrap_or(false) {
        return Err(err!("{DOWNLOAD_STOPPED}"));
    }
    downloaded
}

/// Waits for somebody to agree to the licences the plan's packages come under, for as long as that
/// takes, and notes it down. Nothing is asked when all of them are on record already.
///
/// The record decides, not the answer: agreeing to anything else leaves the question open.
async fn until_agreed(context: &NativeSetupContext, plan: &DependencyPlan, on_log: &LogHandler) -> Result<()> {
    let mut answers = context.agreed.subscribe();
    loop {
        let open = plan.open_licenses(&context.layout)?;
        if open.is_empty() {
            return Ok(());
        }
        for OpenLicense { license, packages } in &open {
            on_log(LogStream::Stdout, &format!("waiting for somebody to agree to {}, for {}", license.id, packages.join(", ")));
        }
        (context.on_licenses)(open);
        answers.changed().await.map_err(|_| err!("the question about Google's licence was never answered"))?;
        let agreed = answers.borrow_and_update().clone();
        accept_all(&context.layout.sdk_root, &agreed)?;
    }
}

/// Downloads what `profile` needs and this PC does not have yet, once its licences are agreed to.
async fn download_missing(context: &NativeSetupContext, profile: &GuestProfile, on_log: &LogHandler) -> Result<DependencyPlan> {
    let layout = &context.layout;
    let plan = resolve_dependencies(profile, &http_client()).await?.missing_from(layout);
    until_agreed(context, &plan, on_log).await?;
    on_log(LogStream::Stdout, &format!("{} packages, {} total", plan.archives.len(), format_bytes(plan.total_bytes)));
    let on_progress = context.on_progress.clone().map(|sink| -> ProgressHandler {
        Arc::new(move |progress: &DownloadProgress| sink(Some((progress.bytes_done, progress.bytes_total))))
    });
    download_dependencies(layout, &plan, on_progress, on_log.clone()).await?;
    Ok(plan)
}

fn provisioned_step(context: Arc<NativeSetupContext>) -> Step {
    let for_check = context.clone();
    Step {
        id: "provisioned",
        label: "Preparing your device",
        // Not blocking, and that is the point. Everything above can finish without a restart, so
        // setup completes and the download is banked; the one thing that genuinely needs a
        // hypervisor is starting Android.
        blocking: false,
        // Out of the auto-run entirely: the wizard hands the user into the app the moment the
        // download is banked, and the core starts this one-time cold boot in the background.
        defer_fix: true,
        may_fix_warning: None,
        working: Some("Starting Android for the first time and saving a snapshot, so later launches are quick."),
        check: Arc::new(move || {
            let context = for_check.clone();
            Box::pin(async move {
                let status = context.client.status(no_log()).await;
                if status.stdout.iter().any(|line| line.starts_with("provisioned_at=")) {
                    return Ok(CheckResult::pass("Ready"));
                }
                // Preparing means booting, and on Windows the emulator will not boot without a
                // hypervisor; it starts and then sits there. Say what is needed instead.
                let acceleration = detect_acceleration().await;
                if !acceleration.available {
                    return Ok(CheckResult::warn(format!("Everything is downloaded. {}", acceleration.detail)));
                }
                Ok(CheckResult::fail("Not prepared yet"))
            })
        }),
        fix: Some(Arc::new(move |on_log| {
            let context = context.clone();
            // Run only when asked for, so also on a PC that cannot accelerate Android: in software
            // it is many times slower, but it starts. In the background that is never done.
            Box::pin(async move {
                let result = context.client.provision(on_log).await;
                if !result.success() {
                    let reason = result.stderr.join(" ");
                    return Err(err!("{}", if reason.is_empty() { "the device could not be prepared".to_owned() } else { reason }));
                }
                Ok(())
            })
        })),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use oe_engine::sdk::repository::SdkArchive;
    use oe_engine::testing::FakeEngine;

    use super::*;

    fn fast() -> GuestProfile {
        GuestProfile {
            name: "fast".into(),
            description: String::new(),
            system_image: "system-images;android-30;default;x86_64".into(),
            image_tag: "default".into(),
            api_level: 30,
            ram_mb: None,
            base_image_tag: None,
            play_store: false,
            avd_name: "OpenEmulator_API30_fast".into(),
        }
    }

    fn derived() -> GuestProfile {
        GuestProfile {
            name: "openemu".into(),
            system_image: "system-images;android-30;openemu;x86_64".into(),
            image_tag: "openemu".into(),
            base_image_tag: Some("default".into()),
            avd_name: "OpenEmulator_API30_openemu".into(),
            ..fast()
        }
    }

    fn steps(dir: &Path, profile: GuestProfile, status: &[&str]) -> Vec<Step> {
        steps_with(dir, profile, Arc::new(FakeEngine::new().with_status(status)))
    }

    fn steps_with(dir: &Path, profile: GuestProfile, engine: Arc<FakeEngine>) -> Vec<Step> {
        build_native_steps(NativeSetupContext {
            layout: SdkLayout::new(dir),
            client: OpenEmuClient::new(engine),
            profile: Arc::new(move || Ok(profile.clone())),
            tuning: None,
            on_progress: None,
            on_licenses: Arc::new(|_| {}),
            agreed: Arc::default(),
            stop_download: Arc::default(),
            may_turn_on_acceleration: Arc::new(|| false),
        })
    }

    fn step<'a>(steps: &'a [Step], id: &str) -> &'a Step {
        steps.iter().find(|step| step.id == id).unwrap()
    }

    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "x").unwrap();
    }

    #[test]
    fn the_native_wizard_is_acceleration_the_download_and_the_first_boot() {
        let dir = tempfile::tempdir().unwrap();
        let all = steps(dir.path(), fast(), &[]);
        assert_eq!(all.iter().map(|step| step.id).collect::<Vec<_>>(), ["acceleration", "sdk", "provisioned"]);
    }

    #[test]
    fn only_the_download_blocks_and_every_step_offers_a_fix() {
        let dir = tempfile::tempdir().unwrap();
        let all = steps(dir.path(), fast(), &[]);
        // Acceleration is not blocking: a slow guest beats no guest. Preparing the device is not
        // either: it is the only step that needs a hypervisor, so blocking on it would gate the
        // whole download behind a restart.
        assert!(!step(&all, "acceleration").blocking);
        assert!(step(&all, "sdk").blocking);
        assert!(!step(&all, "provisioned").blocking);
        assert!(step(&all, "provisioned").defer_fix);
        assert!(all.iter().all(|step| step.fix.is_some()));
    }

    #[tokio::test]
    async fn the_sdk_check_wants_the_profile_image_not_just_the_emulator_binary() {
        let dir = tempfile::tempdir().unwrap();
        let layout = SdkLayout::new(dir.path());
        let all = steps(dir.path(), fast(), &[]);
        let sdk = step(&all, "sdk");
        assert!(!(sdk.check)().await.unwrap().pass, "nothing installed");

        touch(&layout.emulator);
        touch(&layout.adb);
        let partial = (sdk.check)().await.unwrap();
        assert!(!partial.pass, "the case that used to sail through and fail later");
        assert!(partial.detail.contains("system image is not downloaded"), "{}", partial.detail);

        touch(&system_image_path(&layout, "default", 30));
        assert!((sdk.check)().await.unwrap().pass);
    }

    #[tokio::test]
    async fn a_derived_image_with_its_base_present_still_reports_as_not_built() {
        let dir = tempfile::tempdir().unwrap();
        let layout = SdkLayout::new(dir.path());
        let all = steps(dir.path(), derived(), &[]);
        let sdk = step(&all, "sdk");
        touch(&layout.emulator);
        touch(&layout.adb);
        touch(&system_image_path(&layout, "default", 30));

        let pending = (sdk.check)().await.unwrap();
        assert!(!pending.pass);
        assert!(pending.detail.contains("not been built"), "{}", pending.detail);

        touch(&system_image_path(&layout, "openemu", 30));
        assert!((sdk.check)().await.unwrap().pass);
    }

    #[tokio::test]
    async fn a_download_can_be_stopped_from_the_moment_it_is_shown_and_the_step_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let (stop, seen) = (Arc::new(watch::Sender::new(0)), Arc::new(std::sync::Mutex::new(Vec::new())));
        let all = build_native_steps(NativeSetupContext {
            layout: SdkLayout::new(dir.path()),
            client: OpenEmuClient::new(Arc::new(FakeEngine::new())),
            profile: Arc::new(|| Ok(fast())),
            tuning: None,
            on_progress: Some({
                let (stop, seen) = (stop.clone(), seen.clone());
                Arc::new(move |progress| {
                    seen.lock().unwrap().push(progress);
                    if progress.is_some() {
                        stop.send_modify(|times| *times += 1);
                    }
                })
            }),
            on_licenses: Arc::new(|_| {}),
            agreed: Arc::default(),
            stop_download: stop.clone(),
            may_turn_on_acceleration: Arc::new(|| false),
        });
        // One asked for earlier, with nothing to stop, does not stop the next download.
        stop.send_modify(|times| *times += 1);
        let error = step(&all, "sdk").fix.as_ref().unwrap()(no_log()).await.unwrap_err();
        assert_eq!(error.0, DOWNLOAD_STOPPED);
        assert_eq!(*seen.lock().unwrap(), [Some((0, 0)), None], "shown as something to stop, then as over");
        assert!(!dir.path().join("sdk").exists());
    }

    #[tokio::test]
    async fn a_stop_asked_for_as_the_download_ends_still_counts() {
        let stop = watch::Sender::new(0);
        let ask = || stop.send_modify(|times| *times += 1);
        ask();
        assert_eq!(until_stopped(&stop, |_| {}, async { Ok(7) }).await.unwrap(), 7, "asked for before there was anything to stop");
        let late = |progress: Option<(u64, u64)>| if progress.is_none() { ask() };
        assert_eq!(until_stopped(&stop, late, async { Ok(7) }).await.unwrap_err().0, DOWNLOAD_STOPPED);
        let failed = until_stopped(&stop, late, async { Err::<(), _>(err!("no answer")) }).await;
        assert_eq!(failed.unwrap_err().0, "no answer", "what went wrong says more than that it was stopped");
    }

    #[tokio::test]
    async fn a_download_waits_for_its_licence_and_asks_again_only_for_other_words() {
        let dir = tempfile::tempdir().unwrap();
        let words = |text: &str| SdkLicense { id: "terms".into(), text: text.into() };
        let plan = |text: &str| {
            let image = SdkArchive {
                path: "emulator".into(),
                display_name: "Android Emulator".into(),
                url: "http://127.0.0.1:9/emulator.zip".into(),
                size_bytes: 1,
                sha1: "ab".into(),
                license_id: Some("terms".into()),
            };
            DependencyPlan { archives: vec![image], licenses: vec![words(text)], total_bytes: 1 }
        };
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let context = NativeSetupContext {
            layout: SdkLayout::new(dir.path()),
            client: OpenEmuClient::new(Arc::new(FakeEngine::new())),
            profile: Arc::new(|| Ok(fast())),
            tuning: None,
            on_progress: None,
            on_licenses: {
                let asked = asked.clone();
                Arc::new(move |open| asked.lock().unwrap().extend(open.into_iter().map(|open| (open.license.text, open.packages))))
            },
            agreed: Arc::default(),
            stop_download: Arc::default(),
            may_turn_on_acceleration: Arc::new(|| false),
        };
        let question = |text: &str| (text.to_owned(), vec!["Android Emulator".to_owned()]);
        let (first, log) = (plan("first words"), no_log());
        let soon = std::time::Duration::from_millis(50);

        // Agreed to before the question was asked: that was about something else.
        context.agreed.send_replace(vec![words("first words")]);
        let mut waiting = Box::pin(until_agreed(&context, &first, &log));
        assert!(tokio::time::timeout(soon, &mut waiting).await.is_err(), "it waits");
        context.agreed.send_replace(vec![words("older words")]);
        assert!(tokio::time::timeout(soon, &mut waiting).await.is_err(), "and goes on waiting after the answer to another question");
        assert_eq!(*asked.lock().unwrap(), [question("first words"), question("first words")]);
        context.agreed.send_replace(vec![words("first words")]);
        waiting.await.unwrap();

        // The next download, also after the app was closed in between, asks nothing.
        until_agreed(&context, &first, &log).await.unwrap();
        assert_eq!(asked.lock().unwrap().len(), 2);

        // Google says something new: that is another question, and a stop ends it with nothing noted.
        let reworded = plan("new words");
        let stop = watch::Sender::new(0);
        let ask_then_stop = async { tokio::join!(until_stopped(&stop, |_| {}, until_agreed(&context, &reworded, &log)), async { stop.send_replace(1) }).0 };
        assert_eq!(ask_then_stop.await.unwrap_err().0, DOWNLOAD_STOPPED);
        assert_eq!(asked.lock().unwrap().last(), Some(&question("new words")));
        assert_eq!(reworded.open_licenses(&context.layout).unwrap().len(), 1);
    }

    #[test]
    fn a_version_needs_a_download_until_its_image_or_the_one_it_is_built_from_is_here() {
        let dir = tempfile::tempdir().unwrap();
        let layout = SdkLayout::new(dir.path());
        assert!(needs_download(&layout, &fast()) && needs_download(&layout, &derived()));
        touch(&system_image_path(&layout, "default", 30));
        assert!(!needs_download(&layout, &fast()));
        assert!(!needs_download(&layout, &derived()), "built from that image, by the next start");
        let newer = GuestProfile { api_level: 34, ..fast() };
        assert!(needs_download(&layout, &newer), "the same kind of image, for another Android");
    }

    #[tokio::test]
    async fn provisioning_is_judged_by_the_marker_the_engine_reports() {
        let dir = tempfile::tempdir().unwrap();
        let unprovisioned = steps(dir.path(), fast(), &["avd=x", "emulator=stopped"]);
        assert!(!(step(&unprovisioned, "provisioned").check)().await.unwrap().pass);
        let ready = steps(dir.path(), fast(), &["avd=x", "provisioned_at=2026-08-24T00:00:00Z"]);
        assert!((step(&ready, "provisioned").check)().await.unwrap().pass);
    }

    /// On a PC without acceleration "Prepare device" once did nothing at all, and did not say so.
    #[tokio::test]
    async fn asking_for_the_device_to_be_prepared_starts_it_whatever_this_pc_can_do() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Arc::new(FakeEngine::new());
        let all = steps_with(dir.path(), fast(), engine.clone());
        step(&all, "provisioned").fix.as_ref().unwrap()(oe_engine::no_log()).await.unwrap();
        assert_eq!(*engine.provisions.lock().unwrap(), 1);
    }
}
