//! The app's one handle: everything the UI can ask for, and the events it listens to.
//!
//! The port of the Electron main process's wiring. Each method is one thing a button or a view
//! needs; each [`CoreEvent`] is one thing the UI should redraw for.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use oe_engine::acceleration::detect_acceleration;
use oe_engine::client::OpenEmuClient;
use oe_engine::defender::{self, ExclusionState};
use oe_engine::download::MessageHandler;
use oe_engine::engine::AndroidEngine;
use oe_engine::env_file::{load_device, load_profile};
use oe_engine::engine::BoxFuture;
use oe_engine::grpc::{EmulatorGrpc, Frame, KeyAction, TouchPoint};
use oe_engine::host::{tune_for_host, HostFacts, TuningOverrides};
use oe_engine::layout::{emulator_root, native_root, SdkLayout};
use oe_engine::mirror::{EngineMirror, DEFAULT_INTERVAL};
use oe_engine::profiles::ProfileId;
use oe_engine::sdk::dependencies::{self, cleanup, OpenLicense};
use oe_engine::sdk::repository::SdkLicense;
use oe_engine::sdk::sdk_engine::{Channel, Performance, SdkEngine, SdkEngineOptions};
use oe_engine::{CommandResult, LogHandler, LogStream};
use oe_store::app_library::InstalledApp;
use oe_store::store::{Store, StoreEvent, StorePaths};
use oe_store::types::{AppDetail, InstallJob, PlayGet, SourceId, StoreApp, StoreShelf, StoreState};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

use crate::account::{Account, AccountState, FillField, FillResult};
use crate::device::{parse_status, DevicePrefsStore, DeviceState, EmuPhase, StatusReport};
use crate::display::{to_png, GuestDisplay};
use crate::input::{Action, Connect, InputPump};
use crate::json_store::JsonStore;
use crate::keymap::{foreground_package, KeyMapper, KeyMaps};
use crate::macros::{Held, Injector, Macro, Macros, Turn, PLAYBACK_FINGERS};
use crate::own::OwnInput;
use crate::settings::{move_download_root, storage_usage, Settings, SettingsStore, StorageUsage};
use crate::setup::{SetupRunner, SetupStepStatus};
use crate::setup_steps::{build_native_steps, needs_download, NativeSetupContext};
use crate::update::{is_installed_copy, schedule_checks, UpdateFeed, UpdateService, UpdateState};
use crate::{err, Result};

#[derive(Debug, Clone, PartialEq)]
pub enum CoreEvent {
    Device(DeviceState),
    SetupStep(SetupStepStatus),
    Log(LogStream, String),
    /// A mirrored frame, as PNG.
    Frame(Vec<u8>),
    /// A new frame of the natively drawn screen is waiting in [`Core::take_frame`]. Only the
    /// newest is kept, so a busy UI skips frames rather than falling behind.
    FrameReady,
    StoreJob(InstallJob),
    /// An install really landed in the guest: the cue to re-read the app list.
    StoreInstalled(String),
    StoreIndexUpdated(StoreState),
    Update(UpdateState),
    /// The setup download's progress, in bytes, both 0 until its size is known. `None` once it has
    /// ended; only until then can it be [stopped](Core::stop_download).
    SetupProgress(Option<(u64, u64)>),
    /// The setup download waits for somebody to [agree](Core::agree_to_licenses) to these licences
    /// of Google's. It can be stopped meanwhile, like the download itself.
    LicensesNeeded(Vec<OpenLicense>),
    /// The macro now playing, or `None` once playback ends or stops.
    MacroPlaying(Option<String>),
}

/// Where the app keeps things.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorePaths {
    /// `%APPDATA%\open-emulator`: settings, the account, the store's caches. The Electron app's
    /// folder, so existing users carry over.
    pub user_data: PathBuf,
    /// The tree holding `profiles/`, `devices/` and `config/`.
    pub android_root: PathBuf,
}

impl CorePaths {
    /// The real locations: the user's roaming profile, and `android/` beside the app, or, in a
    /// development run, in the checkout the app was built from.
    pub fn discover() -> Result<CorePaths> {
        // For development and tests: somewhere other than the real profile.
        if let Some(user_data) = std::env::var_os("OPEN_EMULATOR_USER_DATA") {
            return Ok(CorePaths { user_data: PathBuf::from(user_data), android_root: find_android_root()? });
        }
        let roaming = std::env::var_os("APPDATA").map(PathBuf::from).or_else(|| {
            std::env::var_os("USERPROFILE").map(|home| PathBuf::from(home).join("AppData").join("Roaming"))
        });
        let user_data = roaming.ok_or_else(|| err!("could not find the user's application data folder"))?.join("open-emulator");
        Ok(CorePaths { user_data, android_root: find_android_root()? })
    }
}

fn find_android_root() -> Result<PathBuf> {
    if let Some(root) = std::env::var_os("OPEN_EMULATOR_ANDROID_ROOT") {
        return Ok(PathBuf::from(root));
    }
    let exe = std::env::current_exe().map_err(|error| err!("could not find the app: {error}"))?;
    exe.ancestors()
        .skip(1)
        .take(8)
        .map(|dir| dir.join("android"))
        .find(|candidate| candidate.join("profiles").is_dir())
        .ok_or_else(|| err!("the android/ folder that ships with the app is missing"))
}

/// What a start will give the guest, beside what "Automatic" would.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuningPreview {
    pub cores: u32,
    pub ram_mb: u32,
    pub density: u32,
    pub auto_cores: u32,
    pub auto_ram_mb: u32,
    pub auto_density: u32,
    pub gpu_mode: String,
    pub accelerated: bool,
    /// Plain-language acceleration status, suitable to show directly.
    pub acceleration_detail: String,
    pub host_cpus: u32,
    pub host_ram_mb: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsState {
    pub settings: Settings,
    pub tuning: TuningPreview,
    pub storage: StorageUsage,
    /// Which runtime is driving, so the UI can be honest about it.
    pub engine: String,
    /// What the last action had to say: moving the download folder, say.
    pub last_message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefenderResult {
    pub state: ExclusionState,
    /// Why the change did not go through: the UAC prompt was declined, say.
    pub error: Option<String>,
}

/// Whether a version is saved as the choice the moment it is picked.
///
/// One that has to be downloaded first is not, as long as the saved one works: closing the app
/// halfway, or a download that fails, then leaves the next launch an Android that starts. With
/// nothing that works, on a first launch say, the next launch goes on with the download instead.
fn saves_at_once(saved: Option<ProfileId>, picked: ProfileId, missing: impl Fn(ProfileId) -> bool) -> bool {
    !missing(picked) || saved.is_none_or(missing)
}

#[derive(Default)]
struct DeviceRuntime {
    last: StatusReport,
    busy: Option<EmuPhase>,
    error: Option<String>,
}

pub struct Core {
    paths: CorePaths,
    /// The data folder by its own name, for Settings and Defender. `layout` has it the way the
    /// emulator needs it, which can be another name for the same folder.
    root: PathBuf,
    layout: SdkLayout,
    settings: Arc<SettingsStore>,
    engine: Arc<SdkEngine>,
    client: OpenEmuClient,
    setup: SetupRunner,
    /// One setup run at a time: one that was told to stop may still be unpacking.
    setup_turn: tokio::sync::Mutex<()>,
    /// How many setup runs were given up: see [`Core::stop_download`].
    stop_download: Arc<tokio::sync::watch::Sender<u64>>,
    /// The licences somebody agreed to last: see [`Core::agree_to_licenses`].
    agreed: Arc<tokio::sync::watch::Sender<Vec<SdkLicense>>>,
    store: Arc<Store>,
    account: Account,
    updates: Arc<UpdateService>,
    device_prefs: DevicePrefsStore,
    /// Keeps Android's display the pane's shape, and says where on the panel it is: see
    /// [`GuestDisplay`].
    display: GuestDisplay,
    /// Every input sent to the guest, in order, over a connection of its own: see [`InputPump`].
    input: InputPump,
    keymaps: JsonStore<KeyMaps>,
    mapper: Mutex<KeyMapper>,
    /// The app on the screen, by package: whose key map is in force.
    foreground: Mutex<Option<String>>,
    macros: JsonStore<Macros>,
    /// The macro playing, and the task playing it.
    player: Mutex<Option<(String, tokio::task::JoinHandle<()>)>>,
    mirror: Mutex<Option<EngineMirror>>,
    /// The emulator's screen over gRPC, drawn by the app itself: see [`Core::start_mirror`].
    native: Arc<Mutex<Option<NativeDisplay>>>,
    /// The frame waiting to be drawn, as the emulator sent it: the whole panel. It is cut down to
    /// Android as it is taken, so it is cut where Android is by then.
    latest_frame: Arc<Mutex<Option<Frame>>>,
    /// The newest frame, kept to be drawn again when Android moves on the panel. A view of the same
    /// bytes as the frame itself.
    last_frame: Arc<Mutex<Option<Frame>>>,
    frame_pending: Arc<AtomicBool>,
    /// Frames drawn since `drawn_since`, for a frame rate in the log every ten seconds.
    drawn: Mutex<(u64, std::time::Instant)>,
    device: Mutex<DeviceRuntime>,
    /// Whether this machine can accelerate Android; `None` until it has been asked.
    accelerated: tokio::sync::watch::Sender<Option<bool>>,
    provisioning_started: AtomicBool,
    events: UnboundedSender<CoreEvent>,
    #[cfg(windows)]
    guest: Arc<Mutex<oe_win::guest_window::GuestWindow<oe_win::window::Win32Embed>>>,
}

impl Core {
    /// Builds the app and starts its background work. Call from inside a Tokio runtime.
    pub fn start(paths: CorePaths, version: &str) -> (Arc<Core>, UnboundedReceiver<CoreEvent>) {
        let (events, receiver) = unbounded_channel();
        let log: MessageHandler = {
            let events = events.clone();
            Arc::new(move |line: &str| {
                println!("{line}");
                let _ = events.send(CoreEvent::Log(LogStream::Stdout, line.to_owned()));
            })
        };

        let settings = Arc::new(SettingsStore::new(paths.user_data.join("settings.json")));
        let root = native_root(settings.get().download_root.as_deref());
        let layout = SdkLayout::new(emulator_root(&root));
        let device_prefs = DevicePrefsStore::new(paths.user_data.join("device.json"), ProfileId::Openemu);
        let (accelerated, _) = tokio::sync::watch::channel(None);

        let engine = Arc::new(SdkEngine::new(SdkEngineOptions {
            layout: layout.clone(),
            android_root: paths.android_root.clone(),
            profile: Some(device_prefs.get().id().to_owned()),
            device: Some({
                let settings = settings.clone();
                Arc::new(move || settings.get().device.id().to_owned())
            }),
            performance: Some({
                let settings = settings.clone();
                Arc::new(move || {
                    let current = settings.get();
                    Performance { cores: current.cores.map(f64::from), ram_mb: current.ram_mb.map(f64::from) }
                })
            }),
            density: Some({
                let settings = settings.clone();
                Arc::new(move || settings.get().density)
            }),
            accelerated: {
                let accelerated = accelerated.subscribe();
                Arc::new(move || *accelerated.borrow() == Some(true))
            },
            acceleration_known: Some({
                let accelerated = accelerated.subscribe();
                Arc::new(move || {
                    let mut accelerated = accelerated.clone();
                    Box::pin(async move {
                        let _ = accelerated.wait_for(Option::is_some).await;
                    })
                })
            }),
            windowed: true,
            own_window: Some({
                let settings = settings.clone();
                Arc::new(move || settings.get().emulator_window)
            }),
            own_machine: Some({
                let settings = settings.clone();
                Arc::new(move || settings.get().own_machine)
            }),
            on_log: Some(log.clone()),
        }));
        let client = OpenEmuClient::new(engine.clone() as Arc<dyn AndroidEngine>);

        let stop_download = Arc::new(tokio::sync::watch::Sender::new(0));
        let agreed = Arc::new(tokio::sync::watch::Sender::new(Vec::new()));
        let setup = SetupRunner::new(build_native_steps(NativeSetupContext {
            layout: layout.clone(),
            client: client.clone(),
            profile: {
                let engine = engine.clone();
                Arc::new(move || engine.profile())
            },
            tuning: Some({
                let (engine, accelerated) = (engine.clone(), accelerated.subscribe());
                Arc::new(move |profile| {
                    let (engine, profile, mut accelerated) = (engine.clone(), profile.clone(), accelerated.clone());
                    // With nothing to download, setup was here before the answer, and a ROM was
                    // built for two processors and, at the first start, again for six.
                    Box::pin(async move {
                        let _ = accelerated.wait_for(Option::is_some).await;
                        engine.guest_tuning(&profile)
                    })
                })
            }),
            on_progress: Some({
                let events = events.clone();
                Arc::new(move |progress| {
                    let _ = events.send(CoreEvent::SetupProgress(progress));
                })
            }),
            on_licenses: {
                let events = events.clone();
                Arc::new(move |open| {
                    let _ = events.send(CoreEvent::LicensesNeeded(open));
                })
            },
            agreed: agreed.clone(),
            stop_download: stop_download.clone(),
        }));

        let store = Store::new(
            client.clone(),
            &StorePaths {
                user_data: paths.user_data.clone(),
                repo_apps: paths.android_root.join("apps"),
                scratch: layout.root.join("downloads"),
            },
            log.clone(),
            {
                let events = events.clone();
                Arc::new(move |event| {
                    let _ = events.send(match event {
                        StoreEvent::Job(job) => CoreEvent::StoreJob(job),
                        StoreEvent::Installed(package) => CoreEvent::StoreInstalled(package),
                        StoreEvent::IndexUpdated(state) => CoreEvent::StoreIndexUpdated(state),
                    });
                })
            },
        );
        let account = Account::new(client.clone(), &paths.user_data, log.clone());

        let feed = is_installed_copy().then(|| {
            let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
            UpdateFeed::github(local.join("open-emulator-updater"))
        });
        let updates = Arc::new(UpdateService::new(version, feed, {
            let events = events.clone();
            move |state: &UpdateState| {
                let _ = events.send(CoreEvent::Update(state.clone()));
            }
        }));

        let (latest_frame, last_frame, frame_pending) = (Arc::<Mutex<Option<Frame>>>::default(), Arc::<Mutex<Option<Frame>>>::default(), Arc::<AtomicBool>::default());
        // When Android moves on the panel, or has finished showing a change of display, the screen
        // may stay still and send nothing new: the newest frame is drawn again, cut where Android
        // is now.
        let redraw = {
            let (latest, last, pending, events) = (latest_frame.clone(), last_frame.clone(), frame_pending.clone(), events.clone());
            Arc::new(move || {
                let Some(frame) = last.lock().unwrap_or_else(|p| p.into_inner()).clone() else { return };
                latest.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert(frame);
                if !pending.swap(true, Ordering::AcqRel) {
                    let _ = events.send(CoreEvent::FrameReady);
                }
            })
        };
        let display = GuestDisplay::new(client.clone()).with_log(log.clone()).with_on_change(redraw);
        // Input reaches the guest over a connection of its own, found the way the screen's is.
        let input = {
            let (engine, adb, display) = (engine.clone(), client.clone(), display.clone());
            let connect: Connect = Arc::new(move || {
                // Where Android runs now: the profile can change while the app is open.
                let (channel, adb, display) = (engine.channel(), adb.clone(), display.clone());
                Box::pin(async move {
                    Some(match channel? {
                        Channel::Grpc { port, token } => {
                            let grpc = EmulatorGrpc::connect(port, token).await.ok()?;
                            Arc::new(GuestInput { grpc, adb, display }) as Arc<dyn Injector>
                        }
                        Channel::Own(name) => Arc::new(OwnInput::open(&name, adb, display).await?),
                    })
                })
            });
            InputPump::start(connect)
        };
        let keymaps = JsonStore::new(paths.user_data.join("keymaps.json"));
        let macros = JsonStore::new(paths.user_data.join("macros.json"));

        let core = Arc::new(Core {
            display,
            input,
            keymaps,
            mapper: Mutex::default(),
            foreground: Mutex::default(),
            macros,
            player: Mutex::default(),
            #[cfg(windows)]
            guest: Arc::new(Mutex::new(
                oe_win::guest_window::GuestWindow::new(oe_win::window::Win32Embed).with_log(|line| println!("[guest-window] {line}")),
            )),
            paths,
            root,
            layout,
            settings,
            engine,
            client,
            setup,
            setup_turn: tokio::sync::Mutex::default(),
            stop_download,
            agreed,
            store,
            account,
            updates,
            device_prefs,
            mirror: Mutex::new(None),
            native: Arc::default(),
            latest_frame,
            last_frame,
            frame_pending,
            drawn: Mutex::new((0, std::time::Instant::now())),
            device: Mutex::default(),
            accelerated,
            provisioning_started: AtomicBool::new(false),
            events,
        });

        // Probed once at launch, and read live by every start, so a hypervisor enabled
        // mid-session counts once the probe has answered.
        let probe = core.clone();
        tokio::spawn(async move {
            let state = detect_acceleration().await;
            probe.accelerated.send_replace(Some(state.available));
            probe.log(&format!("[engine] acceleration: {}", state.detail));
        });
        core.store.start();
        schedule_checks(core.updates.clone());
        (core, receiver)
    }

    fn emit(&self, event: CoreEvent) {
        let _ = self.events.send(event);
    }

    fn log(&self, line: &str) {
        println!("{line}");
        self.emit(CoreEvent::Log(LogStream::Stdout, line.to_owned()));
    }

    fn log_handler(&self) -> LogHandler {
        let events = self.events.clone();
        Arc::new(move |stream, line| {
            let _ = events.send(CoreEvent::Log(stream, line.to_owned()));
        })
    }

    pub fn paths(&self) -> &CorePaths {
        &self.paths
    }

    pub fn client(&self) -> &OpenEmuClient {
        &self.client
    }

    pub async fn run_status(&self) -> CommandResult {
        self.client.status(self.log_handler()).await
    }

    // ── Setup ────────────────────────────────────────────────────────────────────────────────

    pub fn setup_steps(&self) -> Vec<SetupStepStatus> {
        self.setup.list()
    }

    pub async fn run_setup_checks(&self) -> Vec<SetupStepStatus> {
        self.setup.run_all(|status| self.emit(CoreEvent::SetupStep(status.clone()))).await
    }

    /// Checks everything and repairs what it can, unattended: the first-run path. Once every
    /// blocking step passes, the one-time first boot starts in the background.
    pub async fn run_setup_auto(self: &Arc<Self>) -> Vec<SetupStepStatus> {
        let stops = self.stop_download.subscribe();
        let given_up = || stops.has_changed().unwrap_or(false);
        let _turn = self.setup_turn.lock().await;
        if given_up() {
            return self.setup.list();
        }
        let results = self
            .setup
            .run_auto(
                |status| {
                    if status.status != crate::setup::StepState::Running {
                        self.log(&format!("[setup] {}: {:?}: {}", status.id, status.status, status.detail));
                    }
                    self.emit(CoreEvent::SetupStep(status.clone()));
                },
                self.log_handler(),
            )
            .await;
        // Given up too late to stop it, it has only put a version on this PC that is not wanted now.
        if !given_up() && results.iter().filter(|r| r.blocking).all(|r| r.status == crate::setup::StepState::Pass) {
            // The version it was for is here and works: the next launch opens with it too.
            self.device_prefs.keep();
            let core = self.clone();
            tokio::spawn(async move { core.start_background_provisioning().await });
        }
        results
    }

    /// Gives up the setup that is running, if one is, and stops its download. What has arrived is
    /// kept, and the next download goes on from there. Past the download it runs to its end, but the
    /// version it was for is neither saved as the one to open with nor started.
    pub fn stop_download(&self) {
        self.stop_download.send_modify(|times| *times += 1);
    }

    /// The person at this PC agreed to these licences of Google's, which were on the screen. Setup
    /// notes it down, and the download that waited for it starts.
    pub fn agree_to_licenses(&self, licenses: Vec<SdkLicense>) {
        self.agreed.send_replace(licenses);
    }

    pub async fn run_setup_fix(&self, id: &str) -> Result<SetupStepStatus> {
        self.setup.run_fix(id, self.log_handler(), |status| self.emit(CoreEvent::SetupStep(status.clone()))).await
    }

    /// Whether first-run setup should ask which Android to download before it starts.
    ///
    /// Only on a first launch: nobody has picked a version, and the one setup would fetch is not on
    /// this PC. Someone updating from a release that never asked already has Android, so they are
    /// not asked; the version they have is saved as their choice instead.
    pub async fn android_choice_needed(&self) -> bool {
        if self.device_prefs.saved().is_some() {
            return false;
        }
        let present = match self.setup.steps().iter().find(|step| step.id == "sdk") {
            Some(step) => (step.check)().await.is_ok_and(|result| result.pass),
            None => true,
        };
        if present {
            self.device_prefs.set(self.device_prefs.get());
        }
        !present
    }

    // ── Device ───────────────────────────────────────────────────────────────────────────────

    fn device_runtime(&self) -> std::sync::MutexGuard<'_, DeviceRuntime> {
        self.device.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn current_device_state(&self) -> DeviceState {
        let runtime = self.device_runtime();
        let mut state = DeviceState { profile: self.device_prefs.get(), ..DeviceState::default() }.with_report(&runtime.last);
        if let Some(busy) = runtime.busy {
            state.phase = busy;
        }
        state.busy = runtime.busy.is_some();
        state.error = runtime.error.clone();
        state
    }

    pub async fn device_state(&self) -> DeviceState {
        if self.device_runtime().busy.is_none() {
            let result = self.client.status(oe_engine::no_log()).await;
            if result.success() {
                self.device_runtime().last = parse_status(&result.stdout);
            }
        }
        let state = self.current_device_state();
        // Whatever shows a booted guest, the pane or the emulator's own window, its display is the
        // shape that one wants; this also catches a guest that was already running when the app
        // opened, and one that had not booted yet when the pane was last reported. One that boots
        // again by itself, restarted from its power menu, can come up with another display.
        if state.phase == EmuPhase::Running && !state.busy {
            if state.boot_completed { self.display.ensure() } else { self.display.booting() };
        }
        state
    }

    /// Runs one start, stop or prepare, refusing a second while one is in flight. The UI disables
    /// its buttons on `busy`; this is what stands behind that.
    async fn run_device_action<F>(self: &Arc<Self>, phase: EmuPhase, action: impl FnOnce(LogHandler) -> F) -> DeviceState
    where
        F: std::future::Future<Output = Result<()>>,
    {
        {
            let mut runtime = self.device_runtime();
            if runtime.busy.is_some() {
                drop(runtime);
                return self.current_device_state();
            }
            runtime.busy = Some(phase);
            runtime.error = None;
        }
        self.emit(CoreEvent::Device(self.current_device_state()));
        let outcome = action(self.log_handler()).await;
        {
            let mut runtime = self.device_runtime();
            runtime.busy = None;
            if let Err(error) = outcome {
                runtime.error = Some(error.0);
            }
        }
        let state = self.device_state().await;
        self.emit(CoreEvent::Device(state.clone()));
        state
    }

    fn detach_guest(&self) {
        #[cfg(windows)]
        self.guest.lock().unwrap_or_else(|p| p.into_inner()).detach();
    }

    /// A guest is starting or stopping: nothing about the last one carries over to the next.
    fn forget_guest(&self) {
        self.macro_stop();
        // Its fingers went with it; the next guest starts with none down.
        let _ = self.mapper.lock().unwrap_or_else(|p| p.into_inner()).release_all();
        self.input.reset();
        *self.foreground.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// Starts Android where it was left, or `from_the_beginning`: for when something there is stuck.
    pub async fn device_start(self: &Arc<Self>, from_the_beginning: bool) -> DeviceState {
        let core = self.clone();
        self.run_device_action(EmuPhase::Starting, |on_log| async move {
            core.display.forget();
            core.forget_guest();
            core.detach_guest();
            let started = core.client.start(on_log, from_the_beginning).await;
            core.client.key("KEYCODE_WAKEUP").await;
            if started.success() { Ok(()) } else { Err(err!("{}", started.stderr.join(" "))) }
        })
        .await
    }

    pub async fn device_stop(self: &Arc<Self>) -> DeviceState {
        let core = self.clone();
        self.run_device_action(EmuPhase::Stopping, |on_log| async move {
            core.display.leave();
            core.forget_guest();
            core.detach_guest();
            core.client.stop(on_log).await;
            Ok(())
        })
        .await
    }

    /// Whether Android is being stopped right now.
    pub fn is_stopping(&self) -> bool {
        self.device_runtime().busy == Some(EmuPhase::Stopping)
    }

    /// Resolves once Android is no longer being stopped.
    pub async fn stopped(&self) {
        while self.is_stopping() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// First boot and snapshot, so later launches are quick. Safe to re-run.
    pub async fn device_prepare(self: &Arc<Self>) -> DeviceState {
        let core = self.clone();
        self.run_device_action(EmuPhase::Starting, |on_log| async move {
            // A first boot is a new guest, whatever was checked before it.
            core.display.forget();
            core.forget_guest();
            let status = core.setup.run_fix("provisioned", on_log, |_| {}).await?;
            match status.status {
                crate::setup::StepState::Fail => Err(err!("{}", status.detail)),
                _ => Ok(()),
            }
        })
        .await
    }

    /// The one-time cold boot, started without anyone watching once setup has banked the download.
    async fn start_background_provisioning(self: &Arc<Self>) {
        if self.provisioning_started.load(Ordering::SeqCst) || self.device_runtime().busy.is_some() {
            return;
        }
        let status = self.client.status(oe_engine::no_log()).await;
        if status.stdout.iter().any(|line| line.starts_with("provisioned_at=")) || !detect_acceleration().await.available {
            return;
        }
        if self.provisioning_started.swap(true, Ordering::SeqCst) {
            return;
        }
        self.log("[provision] starting in the background: the user is already in the app");
        self.device_prepare().await;
    }

    /// Whether switching to `profile` means downloading it first, which only setup does.
    pub fn download_needed(&self, profile: ProfileId) -> bool {
        load_profile(&self.paths.android_root, profile.id()).is_ok_and(|profile| needs_download(&self.layout, &profile))
    }

    /// About how many bytes setup would download for `profile`: 0 when it is on this PC.
    pub fn download_size(&self, profile: ProfileId) -> u64 {
        load_profile(&self.paths.android_root, profile.id())
            .ok()
            .filter(|profile| needs_download(&self.layout, profile))
            .map_or(0, |profile| dependencies::download_size(&self.layout, &profile))
    }

    /// Refused while the emulator is running; the returned state carries the reason.
    pub async fn device_set_profile(&self, profile: ProfileId) -> DeviceState {
        let running = self.current_device_state();
        if running.busy || running.phase == EmuPhase::Running {
            self.device_runtime().error = Some("Stop the device before switching to a different Android version.".into());
            return self.current_device_state();
        }
        self.device_runtime().error = None;
        self.engine.set_profile(Some(profile.id().to_owned()));
        if saves_at_once(self.device_prefs.saved(), profile, |profile| self.download_needed(profile)) {
            self.device_prefs.set(profile);
        } else {
            self.device_prefs.try_out(profile);
        }
        // Another device, with a one-time first boot of its own: setup starts it in the background
        // once the version is downloaded, as it did for the first one.
        self.provisioning_started.store(false, Ordering::SeqCst);
        self.device_runtime().last = StatusReport::default();
        self.device_state().await
    }

    // ── The screen ───────────────────────────────────────────────────────────────────────────

    /// Where the device pane is, in real pixels within `parent`, and whether it should show.
    ///
    /// True when the guest's own window is embedded there, painting at the emulator's own frame
    /// rate, so the caller must not also mirror. False means mirror: the window could not be
    /// embedded, or there is none yet.
    #[cfg(windows)]
    pub async fn report_viewport(self: &Arc<Self>, parent: oe_win::Hwnd, rect: oe_win::Rect, visible: bool) -> bool {
        {
            let mut guest = self.guest.lock().unwrap_or_else(|p| p.into_inner());
            if !visible {
                guest.set_visible(false);
                return guest.is_attached();
            }
            if guest.is_attached() {
                guest.set_bounds(rect);
                guest.set_visible(true);
                return true;
            }
        }
        // Our own machine has no window, and the user may have asked for the emulator's to stay where it is: there
        // is nothing to take into the pane.
        if matches!(self.engine.channel(), Some(Channel::Own(_))) {
            self.display.ensure();
            return false;
        }
        if self.settings.get().emulator_window {
            return false;
        }
        if let Some(window) = self.wait_for_guest_window().await {
            let attached = self.guest.lock().unwrap_or_else(|p| p.into_inner()).attach(window, parent, rect);
            if attached {
                // The emulator's window shows the whole panel, with nothing to cut it down to Android.
                self.display.follow(None);
                let core = self.clone();
                tokio::spawn(async move {
                    core.client.key("KEYCODE_WAKEUP").await;
                });
                self.watch_guest();
                return true;
            }
        }
        // Mirrored instead, which draws Android cut out of the panel, like the native path.
        self.display.ensure();
        false
    }

    /// The emulator's window, waited for while a start is under way and the window may yet appear.
    #[cfg(windows)]
    async fn wait_for_guest_window(&self) -> Option<oe_win::Hwnd> {
        let deadline = std::time::Instant::now() + oe_win::guest_window::ATTACH_TIMEOUT;
        loop {
            if let Some(pid) = self.client.display_pid().await {
                let found = tokio::task::spawn_blocking(move || oe_win::window::find_main_window_for_process_tree(pid)).await.ok().flatten();
                if found.is_some() {
                    return found;
                }
            }
            let starting = self.device_runtime().busy == Some(EmuPhase::Starting);
            if !starting || std::time::Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(oe_win::guest_window::ATTACH_POLL.max(Duration::from_millis(200))).await;
        }
    }

    /// Keeps the embedded window honest every 200 ms: re-placed if it moved, forgotten if it died.
    #[cfg(windows)]
    fn watch_guest(&self) {
        let guest = self.guest.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(oe_win::guest_window::WATCH_INTERVAL).await;
                let mut guest = guest.lock().unwrap_or_else(|p| p.into_inner());
                guest.check();
                if !guest.is_attached() {
                    return;
                }
            }
        });
    }

    /// Gives the emulator's window back to the desktop, before this app's window goes, or Windows
    /// destroys the guest's window with it.
    pub fn release_guest_window(&self) {
        self.detach_guest();
    }

    /// The device pane is `width` by `height` device pixels, and Android's display takes its shape:
    /// see [`GuestDisplay`]. `None` when the emulator's own window shows the guest, which gets its
    /// whole panel back. Cheap to call on every layout.
    pub fn follow_pane(&self, pane: Option<(u32, u32)>) {
        self.display.follow(pane.map(|(width, height)| crate::display::Size { width, height }));
    }

    /// Shows the guest in the device pane.
    ///
    /// Natively when it can: the emulator runs with no window of its own and serves its screen
    /// over gRPC, a frame each time the display changes, which the app draws itself. Only when no
    /// gRPC service turns up (the user chose the emulator's own window, or an emulator from before
    /// this app adopted) does it fall back to PNG screenshots over adb, a few frames a second.
    pub fn start_mirror(self: &Arc<Self>) {
        // Each frame is the whole panel, and is cut down to where Android is on it, which the
        // display finds out once the guest answers.
        self.display.ensure();
        if self.native.lock().unwrap_or_else(|p| p.into_inner()).is_some() {
            return;
        }
        if self.mirror.lock().unwrap_or_else(|p| p.into_inner()).as_ref().is_some_and(EngineMirror::is_active) {
            return;
        }
        let core = self.clone();
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = stopped.clone();
        // Held until the task is in there, which then notes that it has found the screen.
        let mut native = self.native.lock().unwrap_or_else(|p| p.into_inner());
        let task = tokio::spawn(async move {
            let screen = Screen {
                latest: core.latest_frame.clone(),
                last: core.last_frame.clone(),
                pending: core.frame_pending.clone(),
                events: core.events.clone(),
                stop,
            };
            // It appears a moment after the emulator starts.
            let mut found = None;
            for _ in 0..40 {
                match core.engine.channel() {
                    Some(Channel::Grpc { port, token }) => {
                        found = Some((port, token));
                        break;
                    }
                    Some(Channel::Own(name)) => {
                        if core.watch_own_machine(name, screen.clone()).await {
                            return;
                        }
                    }
                    None => {}
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            let connected = match found {
                Some((port, token)) => EmulatorGrpc::connect(port, token).await.ok(),
                None => None,
            };
            let Some(client) = connected else {
                core.native.lock().unwrap_or_else(|p| p.into_inner()).take();
                core.log("[display] no gRPC screen to draw; mirroring screenshots instead");
                core.start_png_mirror();
                return;
            };
            core.screen_found("the emulator's gRPC screen stream");
            let result = client.stream_screenshots(0, 0, move |frame| screen.show(frame)).await;
            if let Err(error) = result {
                core.log(&format!("[display] the screen stream ended: {}", error.0));
            }
        });
        *native = Some(NativeDisplay { task, connected: false, stop: stopped });
    }

    fn screen_found(&self, where_from: &str) {
        if let Some(native) = self.native.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
            native.connected = true;
        }
        self.log(&format!("[display] drawing Android natively from {where_from}"));
        // Input has a connection of its own; opened now, the first tap does not wait for it.
        self.input.replay(Action::Connect);
    }

    /// Shows the pictures of our own machine until it ends. False if it does not make any yet.
    async fn watch_own_machine(self: &Arc<Self>, name: String, screen: Screen) -> bool {
        #[cfg(windows)]
        {
            let core = self.clone();
            let watching = tokio::task::spawn_blocking(move || {
                let stop = screen.stop.clone();
                let found = || core.screen_found("our own machine's pictures");
                crate::own::watch(&name, &stop, found, |frame| {
                    screen.show(frame);
                })
            });
            watching.await.unwrap_or(false)
        }
        #[cfg(not(windows))]
        {
            let _ = (name, screen);
            false
        }
    }

    fn start_png_mirror(&self) {
        let mut mirror = self.mirror.lock().unwrap_or_else(|p| p.into_inner());
        if mirror.as_ref().is_some_and(EngineMirror::is_active) {
            return;
        }
        let events = self.events.clone();
        *mirror = Some(EngineMirror::start(
            self.engine.clone() as Arc<dyn AndroidEngine>,
            DEFAULT_INTERVAL,
            move |png| {
                let _ = events.send(CoreEvent::Frame(png));
            },
            self.log_handler(),
        ));
    }

    pub fn stop_mirror(&self) {
        if let Some(native) = self.native.lock().unwrap_or_else(|p| p.into_inner()).take() {
            native.task.abort();
            // Under this lock, so that no frame comes after they are thrown away below.
            let _last = self.last_frame.lock().unwrap_or_else(|p| p.into_inner());
            native.stop.store(true, Ordering::Release);
        }
        self.latest_frame.lock().unwrap_or_else(|p| p.into_inner()).take();
        self.last_frame.lock().unwrap_or_else(|p| p.into_inner()).take();
        self.frame_pending.store(false, Ordering::Release);
        if let Some(mirror) = self.mirror.lock().unwrap_or_else(|p| p.into_inner()).take() {
            mirror.stop();
        }
    }

    /// The newest natively drawn frame, once per [`CoreEvent::FrameReady`]: Android, cut out of
    /// the panel where it is now.
    pub fn take_frame(&self) -> Option<Frame> {
        let frame = self.latest_frame.lock().unwrap_or_else(|p| p.into_inner()).take();
        self.frame_pending.store(false, Ordering::Release);
        // While Android shows a change of display, its frames are a snapshot of the old picture
        // stretched to the new shape: the picture drawn last stands, at its own shape, and the
        // newest frame is drawn once the change is over.
        if self.display.holding() {
            return None;
        }
        let frame = frame.map(|frame| self.display.crop(frame));
        if let Some(frame) = &frame {
            // What the app draws is what touches are given on, and what recorded ones are fractions of.
            if self.input.size() != Some((frame.width, frame.height)) {
                self.input.set_size((frame.width, frame.height));
            }
            let mut drawn = self.drawn.lock().unwrap_or_else(|p| p.into_inner());
            drawn.0 += 1;
            let elapsed = drawn.1.elapsed().as_secs_f64();
            if elapsed >= 10.0 {
                let line = format!("[display] {:.1} fps drawn over the last {elapsed:.0} s", drawn.0 as f64 / elapsed);
                *drawn = (0, std::time::Instant::now());
                drop(drawn);
                self.log(&line);
            }
        }
        frame
    }

    /// Whether input can go straight to the emulator: a finger down, held, dragged and lifted as
    /// it happens, rather than a tap or swipe replayed afterwards through adb.
    pub fn has_native_input(&self) -> bool {
        self.native.lock().unwrap_or_else(|p| p.into_inner()).as_ref().is_some_and(|native| native.connected) || self.input.is_connected()
    }

    /// The mouse at a display pixel, pressed or not: a finger on the screen while pressed. It is a
    /// touch like the key map's fingers, so the emulator never gives two of them the same slot.
    pub async fn pointer(&self, x: i32, y: i32, pressed: bool) -> bool {
        self.input.send(Action::Touch(vec![TouchPoint { id: MOUSE_FINGER, x, y, pressure: if pressed { crate::keymap::PRESSURE } else { 0 } }]));
        true
    }

    /// A mouse wheel turn with the pointer at a display pixel, 120 units a click; positive scrolls up.
    pub async fn wheel(&self, dy: i32, x: i32, y: i32) -> bool {
        self.input.send(Action::Wheel(dy, (x, y)));
        true
    }

    /// A key typed on this PC's keyboard into Android, by its W3C name ("Enter", "Backspace").
    pub async fn key_name(&self, key: &str) -> bool {
        self.input.send(Action::Key(key.to_owned()));
        true
    }

    /// One PNG of Android as the app draws it. Where the app draws nothing, as with the emulator's
    /// own window, it is Android's own `screencap`, whose first picture after a start from the
    /// snapshot is empty on Android 11.
    pub async fn screenshot(&self) -> Option<Vec<u8>> {
        // Not in the middle of a change of display: see [`GuestDisplay::holding`].
        while self.display.holding() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let frame = self.last_frame.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if let Some(frame) = frame {
            let frame = self.display.crop(frame);
            return tokio::task::spawn_blocking(move || to_png(&frame)).await.ok().flatten();
        }
        self.engine.screencap().await.ok().filter(|png| !png.is_empty())
    }

    /// Turns Android from lying to upright, or back: apps lay themselves out again. In the pane its
    /// display takes the other shape. The emulator's own window shows the whole panel, and there
    /// Android itself is turned a quarter.
    pub async fn rotate_device(&self) -> bool {
        if self.display.turn() {
            return true;
        }
        let current = self.client.shell("settings get system user_rotation", oe_engine::no_log(), None).await;
        let parsed: Option<u8> = current.stdout.join("").trim().parse().ok();
        let next = parsed.map_or(1, |rotation| (rotation + 1) % 4);
        let command = format!("settings put system accelerometer_rotation 0 && settings put system user_rotation {next}");
        self.client.shell(&command, oe_engine::no_log(), None).await.success()
    }

    pub async fn tap(&self, x: f64, y: f64) -> bool {
        self.client.tap(x, y).await
    }

    pub async fn swipe(&self, x1: f64, y1: f64, x2: f64, y2: f64, duration_ms: f64) -> bool {
        self.client.swipe(x1, y1, x2, y2, duration_ms).await
    }

    /// One of the device's buttons: through the input queue, in order with everything else and
    /// into a recording; over adb when there is no gRPC input.
    pub async fn key(&self, keycode: &str) -> bool {
        if self.has_native_input() {
            self.input.send(Action::Button(keycode.to_owned()));
            return true;
        }
        self.client.key(keycode).await
    }

    pub async fn type_text(&self, value: &str) -> bool {
        if self.has_native_input() {
            self.input.send(Action::Text(value.to_owned()));
            return true;
        }
        self.client.text(value).await
    }

    // ── Key mapping ──────────────────────────────────────────────────────────────────────────

    pub fn keymaps(&self) -> KeyMaps {
        self.keymaps.get()
    }

    /// Changes the maps. Fingers held under the old ones come off first.
    pub fn keymaps_update(&self, change: impl FnOnce(&mut KeyMaps)) -> KeyMaps {
        self.release_keys();
        self.keymaps.update(change)
    }

    /// The app on the screen, as last seen.
    pub fn foreground(&self) -> Option<String> {
        self.foreground.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Asks the guest which app is on the screen. When it changed, what the last app's map held
    /// comes off.
    pub async fn refresh_foreground(&self) -> Option<String> {
        let answer = self.client.shell("dumpsys activity activities | grep -E -m1 'ResumedActivity'", oe_engine::no_log(), None).await;
        let Some(package) = foreground_package(&answer.stdout.join("\n")) else { return self.foreground() };
        let changed = self.foreground.lock().unwrap_or_else(|p| p.into_inner()).replace(package.clone()).as_ref() != Some(&package);
        if changed {
            self.release_keys();
        }
        Some(package)
    }

    /// A key on this PC went down or up while the screen shows. True when it is the key map's (its
    /// touches are on their way), false when it is Android's to type. A release always reaches the
    /// map, so a finger never stays down because the map was turned off mid-press.
    pub fn key_event(&self, code: &str, down: bool) -> bool {
        let maps = self.keymaps.get();
        if down && !maps.enabled {
            return false;
        }
        let Some(size) = self.input.size() else { return false };
        let foreground = self.foreground();
        let steps = self.mapper.lock().unwrap_or_else(|p| p.into_inner()).key(maps.controls(foreground.as_deref()), code, down, size);
        let Some(steps) = steps else { return false };
        let mut sent_at = 0;
        for step in steps {
            if step.after_ms > sent_at {
                self.input.send(Action::Pause(Duration::from_millis(step.after_ms - sent_at)));
                sent_at = step.after_ms;
            }
            self.input.send(Action::Touch(step.touches));
        }
        true
    }

    /// Lifts every finger the key map holds: the window lost the keyboard, the screen went away, the
    /// app changed.
    pub fn release_keys(&self) {
        let lifted = self.mapper.lock().unwrap_or_else(|p| p.into_inner()).release_all();
        if !lifted.is_empty() {
            self.input.send(Action::Touch(lifted));
        }
    }

    // ── Macros ───────────────────────────────────────────────────────────────────────────────

    pub fn macros(&self) -> Macros {
        self.macros.get()
    }

    pub fn is_recording(&self) -> bool {
        self.input.is_recording()
    }

    /// Starts recording what is sent to the guest. False while a macro plays, while one records, or
    /// without the gRPC input a recording is made from.
    pub fn macro_record(&self) -> bool {
        if self.macro_playing().is_some() || !self.has_native_input() {
            return false;
        }
        self.input.start_recording()
    }

    /// Stops recording, and keeps what was recorded as a new macro.
    pub fn macro_stop_recording(&self) -> Option<Macro> {
        let id = format!("m{}", crate::now_ms());
        let recorded = self.input.stop_recording(id, self.macros.get().next_name())?;
        self.macros.update(|all| all.macros.push(recorded.clone()));
        Some(recorded)
    }

    pub fn macro_update(&self, id: &str, change: impl FnOnce(&mut Macro)) -> Macros {
        self.macros.update(|all| {
            if let Some(found) = all.macros.iter_mut().find(|recorded| recorded.id == id) {
                change(found);
            }
        })
    }

    pub fn macro_delete(&self, id: &str) -> Macros {
        if self.macro_playing().as_deref() == Some(id) {
            self.macro_stop();
        }
        self.macros.update(|all| all.macros.retain(|recorded| recorded.id != id))
    }

    pub fn macro_playing(&self) -> Option<String> {
        self.player.lock().unwrap_or_else(|p| p.into_inner()).as_ref().filter(|(_, task)| !task.is_finished()).map(|(id, _)| id.clone())
    }

    /// Plays a macro, stopping the one playing. False while recording, before the screen has shown,
    /// or for a macro that is gone.
    pub fn macro_play(self: &Arc<Self>, id: &str) -> bool {
        if self.is_recording() {
            return false;
        }
        let (Some(recorded), Some(size)) = (self.macros.get().get(id).cloned(), self.input.size()) else { return false };
        self.macro_stop();
        self.emit(CoreEvent::MacroPlaying(Some(recorded.id.clone())));
        let core = self.clone();
        let playing = recorded.id.clone();
        let task = tokio::spawn(async move {
            crate::macros::play(&recorded, size, &core.input, &Held::default()).await;
            let mut player = core.player.lock().unwrap_or_else(|p| p.into_inner());
            if player.as_ref().is_some_and(|(of, _)| *of == recorded.id) {
                player.take();
            }
            drop(player);
            core.emit(CoreEvent::MacroPlaying(None));
        });
        *self.player.lock().unwrap_or_else(|p| p.into_inner()) = Some((playing, task));
        true
    }

    /// Stops the macro playing, and lifts every finger it had down: a stopped task cannot.
    pub fn macro_stop(&self) {
        let stopped = self.player.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some((_, task)) = stopped {
            task.abort();
            self.input.replay(Action::Lift(PLAYBACK_FINGERS, PLAYBACK_FINGERS + 79));
            self.emit(CoreEvent::MacroPlaying(None));
        }
    }

    /// Lifts every finger, the mouse's included, and waits a moment for that to reach the guest:
    /// before the app closes.
    pub async fn release_input(&self) {
        self.macro_stop();
        self.release_keys();
        self.input.replay(Action::Lift(MOUSE_FINGER, MOUSE_FINGER));
        let _ = tokio::time::timeout(Duration::from_millis(500), self.input.flush()).await;
    }

    pub async fn list_apps(&self) -> Vec<InstalledApp> {
        self.store.library().list().await
    }

    pub async fn launch_app(&self, package_name: &str) -> bool {
        self.store.library().launch(package_name).await
    }

    // ── Store ────────────────────────────────────────────────────────────────────────────────

    pub fn store_state(&self) -> StoreState {
        self.store.state()
    }

    pub async fn store_probe_guest(&self, force: bool) -> StoreState {
        self.store.probe_guest(force).await
    }

    pub async fn store_refresh_index(&self, force: bool) -> StoreState {
        self.store.refresh_index(force).await
    }

    /// Google Play's front page, popular apps and popular games, or why it could not be had.
    pub async fn store_browse(&self, force: bool) -> std::result::Result<Vec<StoreShelf>, String> {
        self.store.browse(force).await.map_err(|error| error.0)
    }

    /// One source's matches, or why it could not answer.
    pub async fn store_search(&self, query: &str, source: SourceId, limit: Option<usize>) -> std::result::Result<Vec<StoreApp>, String> {
        self.store.search(query, source, limit).await.map_err(|error| error.0)
    }

    pub async fn store_detail(&self, source: SourceId, package_name: &str) -> std::result::Result<AppDetail, String> {
        self.store.detail(source, package_name).await.map_err(|error| error.0)
    }

    /// Opens a Google Play app's listing in the Play Store on the device, where the user installs it.
    pub async fn play_get(&self, package_name: &str) -> PlayGet {
        self.store.play_get(package_name).await
    }

    pub async fn store_install(&self, source: SourceId, package_name: &str, version_code: Option<i64>) -> Option<InstallJob> {
        self.store.install(source, package_name, version_code).await
    }

    pub fn store_jobs(&self) -> Vec<InstallJob> {
        self.store.jobs()
    }

    /// App files already on this PC: dropped on the window, or chosen. One job per file.
    pub async fn store_install_files(&self, paths: &[PathBuf]) -> Vec<InstallJob> {
        self.store.install_files(paths).await
    }

    // ── Account ──────────────────────────────────────────────────────────────────────────────

    pub fn account_state(&self) -> AccountState {
        self.account.state()
    }

    pub async fn account_refresh(&self, force: bool) -> AccountState {
        self.account.refresh(self.store.avd_name(), force).await
    }

    pub fn account_set_email(&self, email: Option<&str>) -> AccountState {
        self.account.set_email(email)
    }

    pub fn account_set_display_name(&self, name: &str) -> AccountState {
        self.account.set_display_name(name)
    }

    /// Stores or clears the password. One-way: nothing ever reads it back out to the UI.
    pub fn account_set_password(&self, password: Option<&str>) -> AccountState {
        self.account.set_password(password)
    }

    pub fn account_set_auto_fill(&self, enabled: bool) -> AccountState {
        self.account.set_auto_fill(enabled)
    }

    pub fn account_sign_out(&self) -> AccountState {
        self.account.sign_out()
    }

    pub async fn account_begin_sign_in(&self) -> FillResult {
        self.account.begin_sign_in().await
    }

    pub async fn account_fill(&self, field: FillField) -> FillResult {
        self.account.fill(field).await
    }

    // ── Settings ─────────────────────────────────────────────────────────────────────────────

    /// Whether Android is to run on our own machine from the next start on.
    pub fn wants_own_machine(&self) -> bool {
        self.settings.get().own_machine
    }

    pub async fn settings_state(&self) -> SettingsState {
        self.settings_state_with(None).await
    }

    async fn settings_state_with(&self, last_message: Option<String>) -> SettingsState {
        let current = self.settings.get();
        let acceleration = detect_acceleration().await;
        // The engine's own figures below go by the same answer, which the check made at launch may
        // not have given yet: the first screen then said two cores on any PC.
        self.accelerated.send_replace(Some(acceleration.available));
        let host_cpus = std::thread::available_parallelism().map_or(1, |n| n.get() as u32);
        let host_ram_mb = total_ram_mb();
        let facts = HostFacts { cpus: host_cpus, total_ram_mb: host_ram_mb, accelerated: acceleration.available, has_window: true };
        let profile = self.engine.profile().ok();
        let automatic = profile.as_ref().map_or_else(|| tune_for_host(&facts, TuningOverrides::default()), |p| self.engine.automatic_tuning(p));
        let tuning = profile.as_ref().map_or_else(
            || tune_for_host(&facts, TuningOverrides { cores: current.cores.map(f64::from), ram_mb: current.ram_mb.map(f64::from), gpu_mode: None }),
            |p| self.engine.guest_tuning(p),
        );
        let auto_density = load_device(&self.paths.android_root, current.device.id()).ok().and_then(|d| d.lcd_density).unwrap_or(240);
        SettingsState {
            tuning: TuningPreview {
                cores: tuning.cores,
                ram_mb: tuning.ram_mb,
                density: current.density.unwrap_or(auto_density),
                auto_cores: automatic.cores,
                auto_ram_mb: automatic.ram_mb,
                auto_density,
                gpu_mode: tuning.gpu_mode.name().to_owned(),
                accelerated: acceleration.available,
                acceleration_detail: acceleration.detail,
                host_cpus,
                host_ram_mb,
            },
            storage: storage_usage(
                &self.root,
                &[self.layout.root.join("downloads"), self.layout.sdk_root.join(".temp"), self.layout.sdk_root.join(".downloadIntermediates")],
            ),
            settings: current,
            engine: "sdk".to_owned(),
            last_message,
        }
    }

    /// Applies a change; out-of-range values are clamped rather than stored.
    pub async fn settings_set(&self, change: impl FnOnce(&mut Settings)) -> SettingsState {
        self.settings.update(change);
        self.settings_state().await
    }

    /// Deletes archives and scratch. Never touches the extracted SDK or a guest.
    pub async fn settings_free_space(&self) -> SettingsState {
        let freed = cleanup(&self.layout, false);
        self.log(&format!("[settings] freed {} bytes across {} paths", freed.bytes_freed, freed.removed.len()));
        self.settings_state().await
    }

    /// Moves any existing download into `<chosen>\open-emulator`. Takes effect at the next launch.
    /// Not while Android runs: it is writing to these files.
    pub async fn settings_move_download_folder(&self, chosen: &Path) -> SettingsState {
        let device = self.device_state().await;
        if device.busy || !matches!(device.phase, EmuPhase::Stopped | EmuPhase::Unknown) {
            return self.settings_state_with(Some("Stop the device before moving its files.".into())).await;
        }
        let target = chosen.join("open-emulator");
        let (from, to) = (self.root.clone(), target.clone());
        let moved = tokio::task::spawn_blocking(move || move_download_root(&from, &to)).await;
        let moved = match moved {
            Ok(moved) => moved,
            Err(error) => return self.settings_state_with(Some(format!("Could not move the files: {error}"))).await,
        };
        self.log(&format!("[settings] download folder: {}", moved.message));
        if !moved.ok {
            return self.settings_state_with(Some(moved.message)).await;
        }
        self.settings.update(|settings| settings.download_root = Some(target));
        self.settings_state_with(Some(format!("{} The change takes effect when open-emulator restarts.", moved.message))).await
    }

    pub async fn defender_state(&self) -> ExclusionState {
        defender::exclusion_state(&self.root).await
    }

    /// Adds or removes the exclusion, via a UAC prompt. Only ever called from an explicit request.
    pub async fn defender_set_excluded(&self, enabled: bool) -> DefenderResult {
        let changed = if enabled { defender::add_exclusion(&self.root).await } else { defender::remove_exclusion(&self.root).await };
        DefenderResult { state: self.defender_state().await, error: changed.err().map(|error| error.0) }
    }

    // ── Updates ──────────────────────────────────────────────────────────────────────────────

    pub fn update_state(&self) -> UpdateState {
        self.updates.get()
    }

    /// Looks for a newer version. Never downloads one.
    pub async fn update_check(&self) -> UpdateState {
        self.updates.check().await
    }

    pub async fn update_download(&self) -> UpdateState {
        self.updates.download().await
    }

    /// The downloaded installer, to run as the app quits.
    pub fn update_ready_installer(&self) -> Option<PathBuf> {
        self.updates.ready_installer()
    }
}

fn total_ram_mb() -> u64 {
    #[cfg(windows)]
    let bytes = oe_win::system::total_memory_bytes().unwrap_or(8 << 30);
    #[cfg(not(windows))]
    let bytes: u64 = 8 << 30;
    (bytes + (1 << 19)) >> 20
}

/// The profile file for an id, for the profile picker, which shows each image's description.
pub fn profile_exists(android_root: &Path, profile: ProfileId) -> bool {
    load_profile(android_root, profile.id()).is_ok()
}

/// The natively drawn screen: the task streaming it, and whether it has found it yet.
struct NativeDisplay {
    task: tokio::task::JoinHandle<()>,
    connected: bool,
    stop: Arc<AtomicBool>,
}

/// Where the frames of a natively drawn screen go.
#[derive(Clone)]
struct Screen {
    latest: Arc<Mutex<Option<Frame>>>,
    last: Arc<Mutex<Option<Frame>>>,
    pending: Arc<AtomicBool>,
    events: UnboundedSender<CoreEvent>,
    stop: Arc<AtomicBool>,
}

impl Screen {
    /// False once nobody wants frames any more.
    fn show(&self, frame: Frame) -> bool {
        let mut last = self.last.lock().unwrap_or_else(|p| p.into_inner());
        if self.stop.load(Ordering::Acquire) {
            return false;
        }
        *last = Some(frame.clone());
        *self.latest.lock().unwrap_or_else(|p| p.into_inner()) = Some(frame);
        if !self.pending.swap(true, Ordering::AcqRel) {
            let _ = self.events.send(CoreEvent::FrameReady);
        }
        true
    }
}

/// The mouse's finger. The key map's are 1 to 10, played-back ones from [`PLAYBACK_FINGERS`].
const MOUSE_FINGER: i32 = 0;

/// Input to the guest over its gRPC service. A device button gRPC has no name for goes over adb.
struct GuestInput {
    grpc: EmulatorGrpc,
    adb: OpenEmuClient,
    /// Touches come in pixels of the picture the app draws, which is only where Android is on the
    /// panel; the emulator takes them on the panel.
    display: GuestDisplay,
}

impl Injector for GuestInput {
    fn touch(&self, touches: Vec<TouchPoint>) -> BoxFuture<'_, bool> {
        let touches: Vec<TouchPoint> = touches
            .into_iter()
            .map(|touch| {
                let (x, y) = self.display.to_panel(touch.x, touch.y);
                TouchPoint { x, y, ..touch }
            })
            .collect();
        Box::pin(async move { self.grpc.send_touch(&touches).await.is_ok() })
    }

    fn key(&self, name: String) -> BoxFuture<'_, bool> {
        Box::pin(async move { self.grpc.send_key(&name, KeyAction::Press).await.is_ok() })
    }

    fn text(&self, text: String) -> BoxFuture<'_, bool> {
        Box::pin(async move { self.grpc.send_text(&text).await.is_ok() })
    }

    fn button(&self, code: String) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            match grpc_key_name(&code) {
                Some(name) => self.grpc.send_key(name, KeyAction::Press).await.is_ok(),
                None => self.adb.key(&code).await,
            }
        })
    }

    fn wheel(&self, turn: Turn) -> BoxFuture<'_, bool> {
        Box::pin(async move { self.grpc.send_wheel(turn.dy).await.is_ok() })
    }
}

/// The name that the emulator, and our own machine, have for an Android keycode the toolbar sends.
pub(crate) fn grpc_key_name(keycode: &str) -> Option<&'static str> {
    Some(match keycode {
        "KEYCODE_HOME" => "GoHome",
        "KEYCODE_BACK" => "GoBack",
        "KEYCODE_APP_SWITCH" => "AppSwitch",
        "KEYCODE_POWER" => "Power",
        "KEYCODE_VOLUME_UP" => "AudioVolumeUp",
        "KEYCODE_VOLUME_DOWN" => "AudioVolumeDown",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_still_to_be_downloaded_is_saved_at_once_only_when_nothing_else_works() {
        use ProfileId::{Fast, Full, Openemu, Play};
        let here = [Full, Openemu];
        let missing = |profile: ProfileId| !here.contains(&profile);
        assert!(saves_at_once(Some(Full), Openemu, missing), "on this PC already");
        assert!(!saves_at_once(Some(Full), Play, missing), "the next launch can open Full");
        assert!(saves_at_once(None, Play, missing), "a first launch");
        assert!(saves_at_once(Some(Fast), Play, missing), "a first launch that picked again");
    }
}
