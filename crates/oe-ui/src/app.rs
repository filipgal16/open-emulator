//! The app's state and what each message does to it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use iced::futures::SinkExt;
use iced::widget::image;
use iced::{event, keyboard, time, window, Element, Event, Point, Rectangle, Size, Subscription, Task, Theme};
use oe_core::account::{AccountState, FillField, FillResult};
use oe_core::core::{Core, CoreEvent, DefenderResult, SettingsState};
use oe_core::device::{DeviceState, EmuPhase};
use oe_core::settings::{DeviceId, ThemeChoice};
use oe_core::setup::{SetupStepStatus, StepState};
use oe_core::update::{UpdatePhase, UpdateState};
use oe_engine::acceleration::AccelerationState;
use oe_engine::defender::ExclusionState;
use oe_engine::profiles::ProfileId;
use oe_engine::sdk::dependencies::OpenLicense;
use oe_store::app_library::{AppAction, InstalledApp};
use oe_store::bundle::has_package_extension;
use oe_store::installer::CANCELLED;
use oe_store::types::{AppDetail, InstallJob, InstallState, PlayGet, SourceId, StoreApp, StoreShelf, StoreState};
use oe_win::gamepad::PadWatch;
use oe_win::mouse::MouseGrab;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::mapping::{code_of, MapMessage, MappingUi};
use crate::screen::Picture;
use crate::theme::{self, Tokens};
use crate::views;

/// Said when a Google Play app cannot be installed because this Android version has no Play Store.
pub const NO_PLAY: &str = "This Android version has no Google Play, so it can’t install apps from Google Play. Stop the device and choose “Play Store” in the Android menu. Apps from F-Droid and app files from this PC install on any version.";

/// The core and its event stream, handed from `main` to the app as it boots.
pub static CORE: OnceLock<Arc<Core>> = OnceLock::new();
/// The app of Android's that this program was started to open.
pub static WANTED: Mutex<Option<String>> = Mutex::new(None);
pub static EVENTS: Mutex<Option<UnboundedReceiver<CoreEvent>>> = Mutex::new(None);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Workspace {
    Device,
    Apps,
    Store,
    Settings,
}

impl Workspace {
    pub const ALL: [Workspace; 4] = [Workspace::Device, Workspace::Apps, Workspace::Store, Workspace::Settings];

    pub fn label(self) -> &'static str {
        match self {
            Workspace::Device => "Device",
            Workspace::Apps => "Apps",
            Workspace::Store => "Store",
            Workspace::Settings => "Settings",
        }
    }
}

#[derive(Debug, Clone)]
pub enum Message {
    Core(CoreEvent),
    Window(Option<window::Id>),
    Parent(isize),
    Scale(f32),
    Pane(Rectangle),
    Embedded(bool),
    Tick,
    Poll,
    CloseRequested,
    /// The guest's window is back with the emulator, or did not answer in time: quit.
    FinishClose,
    FileDropped(PathBuf),
    /// A key went down: what it means, the modifiers held, where it is on the keyboard (`None` for
    /// a key that cannot be mapped), whether it is a repeat, and the text it types.
    Key(keyboard::Key, keyboard::Modifiers, Option<&'static str>, bool, Option<String>),
    /// A key came up, wherever the keyboard focus was: the key map hears every release.
    KeyUp(Option<&'static str>),
    /// The window lost the keyboard: keys held down are let go.
    Unfocused,
    Focused,
    /// Key mapping and macros.
    Mapping(MapMessage),

    // Setup
    /// Whether to ask which Android to download before setup starts: true on a first launch.
    AndroidChoiceNeeded(bool),
    /// A version picked in the first-launch list, not yet confirmed.
    PickAndroid(ProfileId),
    /// The picked version is the one to download: save it, then run setup.
    ConfirmAndroid,
    /// Leave setup for the version in use before another was asked for.
    SetupBack,
    /// Back to the question which Android to download, on a first launch.
    SetupChoose,
    /// Google's licences on the screen are agreed to: the download may start.
    AgreeToLicenses,
    AndroidChosen(DeviceState),
    /// Which run of setup, and how it ended.
    SetupDone(u32, Vec<SetupStepStatus>),
    SetupRetry,
    SetupContinue,
    SetupDetails,

    // Shell and device
    Select(Workspace),
    ToggleAccount,
    ToggleProfileMenu,
    SetProfile(ProfileId),
    DeviceStart,
    /// Starts it from the beginning, not where it was left.
    DeviceRestart,
    DeviceStop,
    DevicePrepare,
    Device(DeviceState),
    Press(&'static str),
    Rotate,
    Screenshot,
    ScreenshotSaved(Result<PathBuf, String>),
    /// The window was made this small, or not, by minimising it.
    Minimised(bool),
    /// What to do with Android as the window closes, and whether always.
    CloseWith { stop: bool, always: bool },
    CloseAlways(bool),
    StayOpen,
    SetStopOnClose(Option<bool>),
    /// The size of the screen that the window has opened on.
    Monitor(Option<Size>),
    /// Counts what Android has drawn in the last second.
    CountRate,
    SetShowRate(bool),
    SetPictureEdge(Option<u32>),
    /// Asks first, and does it with the second click.
    ErasePhone,
    RemoveVersion(ProfileId),
    KeepIt,
    SendFiles,
    FilesPicked(Vec<PathBuf>),
    FilesSent(Result<(), String>, usize),
    FetchFiles,
    FilesFetched(Result<Option<PathBuf>, String>),
    MakeShortcut(String),
    ShortcutMade(String, Result<(), String>),
    ToggleTheater,
    PointerMoved(Point),
    PointerDown,
    PointerUp,
    PointerLeft,
    /// A button of the mouse other than the left one, by the name key maps have for it.
    MouseButton(&'static str),
    /// A mouse wheel turn over the device, in lines; positive scrolls up.
    Wheel(f32),
    Typed(bool),

    // Apps
    /// `None` when Android did not answer.
    Apps(Option<Vec<InstalledApp>>),
    /// Image files that have been read.
    Images(Vec<(PathBuf, image::Handle)>),
    RefreshApps,
    Launch(String),
    /// Whether an app opened, and its name.
    Launched(bool, String),
    AppsQuery(String),
    /// Enter in the search box: opens the first app found.
    AppsOpenFirst,
    /// Shows what can be done with an app, by its package, or puts that away.
    AppMenu(Option<String>),
    /// Does it to the app shown. What cannot be undone is asked about first.
    AppDo(AppAction),
    AppDone(AppAction, String, Result<(), String>),

    // Store
    StoreQuery(String),
    StoreSearch,
    StoreResults(u64, Result<Vec<StoreApp>, String>),
    /// Google Play's front page, or why it could not be had.
    StoreShelves(Result<Vec<StoreShelf>, String>),
    /// Try again after a search or the front page failed.
    StoreRetry,
    /// Download F-Droid's catalogue again after it failed.
    StoreRefreshIndex,
    StoreIndexRefreshed(StoreState),
    StoreSource(SourceId),
    StoreOpen(SourceId, String),
    StoreDetail(u64, Result<AppDetail, String>),
    StoreBack,
    StoreInstall(SourceId, String, Option<i64>),
    /// Calls off an install, by its id.
    StoreCancel(String),
    /// Takes the installs that have ended off the list.
    StoreClear,
    /// Tries a failed install again.
    StoreAgain(String),
    /// Deletes the app's own copy of an app file.
    StoreForget(String),
    StoreStarted(Option<InstallJob>),
    StoreState(StoreState),
    InstallFromFile,
    FilesChosen(Vec<PathBuf>),
    FilesQueued(Vec<InstallJob>),
    /// What opening a Google Play app's listing on the device came to.
    PlayGot(String, PlayGet),
    /// A toast whose time is up, by its number, cleared if it is still the one showing.
    ToastExpired(u64),

    // Settings
    Settings(SettingsState),
    SetTheme(ThemeChoice),
    SetDevice(DeviceId),
    SetEmulatorWindow(bool),
    SetOwnMachine(bool),
    SliderCores(f64),
    SliderRam(f64),
    SliderDensity(f64),
    CommitSliders,
    AutoCores(bool),
    AutoRam(bool),
    AutoDensity(bool),
    ChooseFolder,
    FolderChosen(Option<PathBuf>),
    FolderMoved(SettingsState),
    FreeSpace,
    RestartApp,
    /// Stops Android and changes to the version that has Google Play.
    SwitchToPlay,
    StoppedForPlay(DeviceState),
    TurnOnAcceleration,
    AccelerationTurnedOn(Result<(), String>),
    /// Opens a file, a folder or a web page outside the app.
    Open(String),
    Defender(ExclusionState),
    SetDefender(bool),
    DefenderDone(DefenderResult),
    UpdateCheck,
    UpdateDownload,
    UpdateInstall,
    Update(UpdateState),

    // Account
    Account(AccountState),
    EmailInput(String),
    SaveEmail,
    NameInput(String),
    SaveName,
    PasswordInput(String),
    SavePassword,
    ClearPassword,
    SetAutoFill(bool),
    SignOut,
    BeginSignIn,
    Fill(FillField),
    FillDone(FillResult),
}

#[derive(Default)]
pub struct SetupUi {
    pub steps: Vec<SetupStepStatus>,
    /// Counts the runs, so one that was given up cannot end the one after it.
    run: u32,
    pub running: bool,
    pub finished: bool,
    pub show_details: bool,
    pub log: Vec<String>,
    /// The download's bytes, done and in all, both 0 until its size is known. `None` when there
    /// is no download, and so nothing to stop.
    pub progress: Option<(u64, u64)>,
    /// Google's licences on screen, which the download waits for somebody to agree to.
    pub licenses: Vec<OpenLicense>,
    /// The first-launch question, which Android to download, is on screen with this version
    /// picked. Setup waits for the answer.
    pub picking: Option<ProfileId>,
    /// How much is free on the drive that all of it goes to.
    pub free: Option<u64>,
    /// What each version offered there would download, in the order of [`ProfileId::ALL`].
    pub sizes: [u64; ProfileId::ALL.len()],
    /// The version in use when another was asked for that has to be downloaded first. The question
    /// above is asked again then, and this is what "Back to the app" goes back to. `None` on a
    /// first launch, which has nothing to go back to.
    pub back_to: Option<ProfileId>,
}

#[derive(Default)]
pub struct AppsUi {
    pub query: String,
    /// The app whose card is open, by package.
    pub open: Option<String>,
    /// What the card asks about before doing it.
    pub asking: Option<AppAction>,
    pub working: bool,
    /// Why the last thing did not work.
    pub note: Option<String>,
}

#[derive(Default)]
pub struct StoreUi {
    pub state: StoreState,
    pub query: String,
    /// Where most of it can be installed on this Android, unless the user picked another.
    pub source: SourceId,
    pub source_picked: bool,
    /// What the shown results are for; `None` on Google Play's front page.
    pub searched: Option<String>,
    pub results: Vec<StoreApp>,
    pub searching: bool,
    pub ticket: u64,
    /// Why the last search failed, shown with Try again.
    pub error: Option<String>,
    /// Google Play's front page: popular apps and popular games.
    pub shelves: Vec<StoreShelf>,
    pub shelves_loading: bool,
    pub shelves_error: Option<String>,
    pub detail: Option<AppDetail>,
    /// The app whose page is on its way, and which request that is.
    pub opening: Option<String>,
    pub detail_ticket: u64,
    pub jobs: Vec<InstallJob>,
    pub installed: Vec<String>,
    pub message: Option<String>,
}

#[derive(Default)]
pub struct SettingsUi {
    pub state: Option<SettingsState>,
    /// Slider positions while dragging; committed on release.
    pub cores: Option<f64>,
    pub ram: Option<f64>,
    pub density: Option<f64>,
    pub defender: Option<ExclusionState>,
    pub defender_message: Option<String>,
    pub working: bool,
    /// The download folder is being moved, and so many percent of it are.
    pub moving: Option<u8>,
    /// What the next click deletes.
    pub deleting: Option<Deleting>,
}

/// Files on their way to or from Android: what is said about them waits for the last one.
#[derive(Default)]
pub struct Copies {
    pub left: usize,
    sent: usize,
    /// Where the files out of Android are now, or that it had none.
    fetched: Option<Option<PathBuf>>,
    failed: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deleting {
    Phone,
    Version(ProfileId),
}

#[derive(Default)]
pub struct AccountUi {
    pub state: Option<AccountState>,
    pub email: String,
    pub name: String,
    pub password: String,
    pub message: Option<String>,
    /// The next click really signs out.
    pub confirm_sign_out: bool,
}

pub struct App {
    pub core: Arc<Core>,
    pub tokens: Tokens,
    pub window: Option<window::Id>,
    pub parent: Option<isize>,
    pub scale: f32,
    pub ready: bool,
    pub setup: SetupUi,
    pub workspace: Workspace,
    pub show_account: bool,
    pub profile_menu: bool,
    pub theater: bool,
    pub device: DeviceState,
    pub busy_since: Option<Instant>,
    pub pane: Option<Rectangle>,
    pub embedded: bool,
    pub mirroring: bool,
    /// Set once a close has been asked for, while the guest's window is handed back and a stop is seen through.
    pub closing: bool,
    /// The app opens again after closing, as the new version when one is ready.
    pub restarting: bool,
    /// Whether Android can run at full speed here, once that is known.
    pub acceleration: Option<AccelerationState>,
    /// Windows is being asked to turn that on.
    pub turning_on: bool,
    pub frame: Option<Picture>,
    pub pointer: Option<Point>,
    pub pressed: Option<(Point, Instant)>,
    /// Whether the mouse is over Android's screen now.
    over_screen: bool,
    /// Whether this window has the keyboard: a gamepad is another program's when it has not.
    focused: bool,
    /// The mouse, while the key map has it, and the gamepad, while Android can.
    grab: Option<MouseGrab>,
    pads: Option<PadWatch>,
    /// When the wheel last pressed a key of the map.
    wheeled: Option<Instant>,
    minimised: bool,
    /// The question what to do with Android is on the screen, as the window is to close.
    pub asking_to_close: bool,
    pub close_always: bool,
    /// The app to open as soon as Android can.
    wanted: Option<String>,
    /// How many pictures Android has drawn since the last count, when that was, and what it said.
    drawn: u32,
    counted: Option<Instant>,
    pub rate: Option<u32>,
    pub copies: Copies,
    /// What the note at the top offers to do.
    pub toast_link: Option<(&'static str, Message)>,
    pub apps: Vec<InstalledApp>,
    pub apps_loaded: bool,
    pub apps_ui: AppsUi,
    pub store: StoreUi,
    pub settings: SettingsUi,
    pub update: UpdateState,
    pub account: AccountUi,
    pub toast: Option<String>,
    /// How many there have been: which one is showing, when two say the same.
    toasts: u64,
    /// Store art, decoded from the cached files' bytes. The cache names files by a hash with no
    /// extension, and iced decides a file's format from its extension, so a path would not load.
    pub icons: HashMap<PathBuf, image::Handle>,
    pub mapping: MappingUi,
}

fn core() -> Arc<Core> {
    CORE.get().expect("main starts the core before the window").clone()
}

impl App {
    pub fn boot() -> (App, Task<Message>) {
        let core = core();
        let app = App {
            tokens: theme::DARK,
            window: None,
            parent: None,
            scale: 1.0,
            ready: false,
            setup: SetupUi { steps: core.setup_steps(), running: true, ..SetupUi::default() },
            workspace: Workspace::Device,
            show_account: false,
            profile_menu: false,
            theater: false,
            device: DeviceState::default(),
            busy_since: None,
            pane: None,
            embedded: false,
            mirroring: false,
            closing: false,
            restarting: false,
            acceleration: None,
            turning_on: false,
            frame: None,
            pointer: None,
            pressed: None,
            apps: Vec::new(),
            apps_loaded: false,
            apps_ui: AppsUi::default(),
            store: StoreUi { state: core.store_state(), jobs: core.store_jobs(), ..StoreUi::default() },
            settings: SettingsUi::default(),
            update: core.update_state(),
            account: AccountUi::default(),
            toast: None,
            toasts: 0,
            over_screen: false,
            focused: true,
            grab: None,
            pads: None,
            wheeled: None,
            minimised: false,
            asking_to_close: false,
            close_always: false,
            wanted: WANTED.lock().unwrap_or_else(|p| p.into_inner()).take(),
            drawn: 0,
            counted: None,
            rate: None,
            copies: Copies::default(),
            toast_link: None,
            icons: HashMap::new(),
            mapping: MappingUi { maps: core.keymaps(), macros: core.macros(), ..MappingUi::default() },
            core: core.clone(),
        };
        let account = core.account_state();
        // `OPEN_EMULATOR_SETUP=check` only checks, and `skip` goes straight to the app: for
        // development runs that must not start a multi-gigabyte download.
        let mode = std::env::var("OPEN_EMULATOR_SETUP").unwrap_or_default();
        // A first launch asks which Android to download before setup fetches one.
        let setup = match mode.as_str() {
            "check" | "skip" => perform(&core, |core| async move { core.run_setup_checks().await }, |results| Message::SetupDone(0, results)),
            _ => perform(&core, |core| async move { core.android_choice_needed().await }, Message::AndroidChoiceNeeded),
        };
        let mut app = app;
        app.ready = mode == "skip";
        // Google Play's front page is read now, so the Store has it ready when it is opened.
        app.store.shelves_loading = true;
        let shelves = perform(&core, |core| async move { core.store_browse(false).await }, Message::StoreShelves);
        // `OPEN_EMULATOR_VIEW` opens on one screen, for checking a screen without clicking to it.
        let opening = match std::env::var("OPEN_EMULATOR_VIEW").unwrap_or_default().as_str() {
            "apps" => app.select(Workspace::Apps),
            "store" => app.select(Workspace::Store),
            "settings" => app.select(Workspace::Settings),
            "account" => {
                app.show_account = true;
                Task::none()
            }
            "setup" => {
                app.ready = false;
                Task::none()
            }
            "android" => {
                app.ready = false;
                app.ask_android(ProfileId::Openemu);
                Task::none()
            }
            "switch" => {
                app.ready = false;
                app.ask_android(ProfileId::Play);
                app.setup.back_to = Some(app.device.profile);
                Task::none()
            }
            "menu" => {
                app.profile_menu = true;
                Task::none()
            }
            _ => Task::none(),
        };
        let tasks = Task::batch([
            opening,
            shelves,
            window::oldest().map(Message::Window),
            setup,
            perform(&core, |core| async move { core.settings_state().await }, Message::Settings),
            perform(&core, |core| async move { core.device_state().await }, Message::Device),
            Task::done(Message::Account(account)),
        ]);
        (app, tasks)
    }

    pub fn theme(&self) -> Theme {
        theme::iced_theme(self.tokens)
    }

    pub fn view(&self) -> Element<'_, Message> {
        views::view(self)
    }

    pub fn subscription(&self) -> Subscription<Message> {
        let mut subscriptions = vec![
            Subscription::run(core_events),
            event::listen_with(|event, status, _window| match event {
                Event::Window(window::Event::CloseRequested) => Some(Message::CloseRequested),
                Event::Window(window::Event::Rescaled(scale)) => Some(Message::Scale(scale)),
                Event::Window(window::Event::FileDropped(path)) => Some(Message::FileDropped(path)),
                // iced drops the releases Windows makes up for keys held as focus leaves: let go now.
                Event::Window(window::Event::Unfocused) => Some(Message::Unfocused),
                Event::Window(window::Event::Focused) => Some(Message::Focused),
                // How Windows says that a window has been minimised.
                Event::Window(window::Event::Resized(size)) => Some(Message::Minimised(size.width < 1.0 || size.height < 1.0)),
                Event::Keyboard(keyboard::Event::KeyPressed { key, physical_key, modifiers, repeat, text, .. }) if status == event::Status::Ignored => {
                    Some(Message::Key(key, modifiers, code_of(&physical_key), repeat, text.map(|text| text.to_string())))
                }
                // Every release, whoever had the focus, so no finger stays down.
                Event::Keyboard(keyboard::Event::KeyReleased { physical_key, .. }) => Some(Message::KeyUp(code_of(&physical_key))),
                // The mouse let go anywhere: off the screen too, where the screen never hears it.
                Event::Mouse(iced::mouse::Event::ButtonReleased(iced::mouse::Button::Left)) => Some(Message::PointerUp),
                Event::Mouse(iced::mouse::Event::ButtonPressed(button)) => mouse_key(button).map(Message::MouseButton),
                Event::Mouse(iced::mouse::Event::ButtonReleased(button)) => mouse_key(button).map(|code| Message::KeyUp(Some(code))),
                _ => None,
            }),
            // The device bar re-reads the guest every ten seconds, as it did.
            time::every(Duration::from_secs(10)).map(|_| Message::Poll),
        ];
        if self.device.busy {
            subscriptions.push(time::every(Duration::from_secs(1)).map(|_| Message::Tick));
        }
        // Which app is on the screen decides which map is in force: asked only while there is a map
        // to choose, or the editor is open.
        let maps_matter = self.mapping.panel.is_some() || (self.mapping.maps.enabled && !self.mapping.maps.apps.is_empty());
        if self.shows_rate() && self.visible() && self.mirroring {
            subscriptions.push(time::every(Duration::from_secs(1)).map(|_| Message::CountRate));
        }
        if maps_matter && self.visible() && self.device.phase == EmuPhase::Running {
            subscriptions.push(time::every(Duration::from_secs(3)).map(|_| Message::Mapping(MapMessage::PollForeground)));
        }
        Subscription::batch(subscriptions)
    }

    /// Puts the question on screen which Android to use, with `picked` picked, and what each of
    /// them would still download.
    fn ask_android(&mut self, picked: ProfileId) {
        self.setup.running = false;
        self.setup.sizes = ProfileId::ALL.map(|profile| self.core.download_size(profile));
        self.setup.free = self.core.free_room();
        self.setup.picking = Some(picked);
    }

    /// Checks this PC, and downloads and builds what the version in use still needs.
    fn run_setup(&mut self) -> Task<Message> {
        self.setup.running = true;
        self.setup.finished = false;
        self.setup.licenses.clear();
        self.setup.run += 1;
        let run = self.setup.run;
        perform(&self.core, |core| async move { core.run_setup_auto().await }, move |results| Message::SetupDone(run, results))
    }

    /// Gives up the setup that is running, if one is. What it downloaded is kept.
    fn give_up_setup(&mut self) {
        self.core.stop_download();
        self.setup.run += 1;
        self.setup.running = false;
        self.setup.licenses.clear();
    }

    /// Says something in the strip at the top, for as long as it takes to read.
    pub(crate) fn say(&mut self, note: impl Into<String>, seconds: u64) -> Task<Message> {
        self.toast = Some(note.into());
        self.toast_link = None;
        self.toasts += 1;
        let number = self.toasts;
        Task::perform(tokio::time::sleep(Duration::from_secs(seconds)), move |()| Message::ToastExpired(number))
    }

    pub fn shows_rate(&self) -> bool {
        self.settings.state.as_ref().is_some_and(|state| state.settings.show_rate)
    }

    /// Opens the app that a shortcut was made for, or first the Android that it is in.
    fn open_wanted(&mut self) -> Task<Message> {
        if !self.ready || self.wanted.is_none() || self.device.busy {
            return Task::none();
        }
        match self.device.phase {
            EmuPhase::Running if self.device.boot_completed => match self.wanted.take() {
                Some(app) => self.update(Message::Launch(app)),
                None => Task::none(),
            },
            EmuPhase::Stopped if self.device.error.is_none() => self.update(Message::DeviceStart),
            // It says what is wrong. The app is not opened behind the user's back once that is mended.
            EmuPhase::Stopped => {
                self.wanted = None;
                Task::none()
            }
            _ => Task::none(),
        }
    }

    /// One copy to or from Android is over. After the last one, says how they went: first what did not work.
    fn copied(&mut self) -> Task<Message> {
        self.copies.left = self.copies.left.saturating_sub(1);
        if self.copies.left > 0 {
            return Task::none();
        }
        let Copies { sent, fetched, failed, .. } = std::mem::take(&mut self.copies);
        if let Some(why) = failed {
            return self.say(why, 15);
        }
        let arrived = match sent {
            0 => "",
            1 => "The file is in Android's Downloads. ",
            _ => "The files are in Android's Downloads. ",
        };
        match fetched {
            Some(Some(folder)) => {
                let said = self.say(format!("{arrived}Android's files are in your Downloads, in the folder open-emulator."), 15);
                self.toast_link = Some(("Open it", Message::Open(folder.display().to_string())));
                said
            }
            Some(None) => self.say(format!("{arrived}Android has no files in Downloads, Pictures or its other folders."), 10),
            None => self.say(arrived.trim_end(), 10),
        }
    }

    /// The window where the user sees it: not minimised, and before the others.
    fn come_forward(&self) -> Task<Message> {
        self.window.map_or_else(Task::none, |id| Task::batch([window::minimize(id, false), window::gain_focus(id)]))
    }

    /// To the device's screen, because something has just happened there.
    fn show_device(&mut self) -> Task<Message> {
        self.workspace = Workspace::Device;
        self.show_account = false;
        self.report_viewport()
    }

    pub(crate) fn visible(&self) -> bool {
        self.ready && self.workspace == Workspace::Device && !self.show_account && !self.minimised
    }

    /// The device pane changed: the app draws Android there itself, so what follows is whether the
    /// screen stream should run, and Android's display taking the pane's shape.
    fn report_viewport(&mut self) -> Task<Message> {
        self.embedded = false;
        self.follow_pane();
        self.sync_mirror()
    }

    /// Android's display takes the pane's shape, in device pixels; with the emulator's own window
    /// it has its whole panel. Not while the key or macro panel is open beside the pane: that
    /// narrows the pane only while it is open, and a game laid out again under it would move its
    /// buttons away from the keys being put on them.
    fn follow_pane(&self) {
        if self.own_window() {
            self.core.follow_pane(None);
            return;
        }
        if self.mapping.panel.is_some() {
            return;
        }
        if let Some(pane) = self.pane.filter(|pane| pane.width >= 1.0 && pane.height >= 1.0) {
            self.core.follow_pane(Some(((pane.width * self.scale).round() as u32, (pane.height * self.scale).round() as u32)));
        }
    }

    /// Whether the user asked for the emulator's own window instead of Android inside the pane. Our own machine
    /// has none.
    pub fn own_window(&self) -> bool {
        !self.device.own_machine && self.settings.state.as_ref().is_some_and(|state| state.settings.emulator_window)
    }

    /// Mirrors only when the guest runs but its own window could not be shown in the pane, and
    /// never while the emulator is showing that window by itself.
    fn sync_mirror(&mut self) -> Task<Message> {
        let want = self.device.phase == EmuPhase::Running && self.visible() && !self.own_window();
        if want && !self.mirroring {
            self.core.start_mirror();
        } else if !want && self.mirroring {
            self.core.stop_mirror();
            self.frame = None;
        }
        self.mirroring = want;
        Task::none()
    }

    fn set_device(&mut self, device: DeviceState) -> Task<Message> {
        if device.busy && self.busy_since.is_none() {
            self.busy_since = Some(Instant::now());
        } else if !device.busy {
            self.busy_since = None;
        }
        let became_live = device.phase != self.device.phase;
        let answers = |device: &DeviceState| (device.phase == EmuPhase::Running && device.boot_completed, device.profile);
        let another = answers(&device) != answers(&self.device);
        let switched = device.profile != self.device.profile;
        self.device = device;
        // Google Play's apps are installed by the Play Store, which only one version has.
        let source = if self.device.profile.spec().play_store { SourceId::Play } else { SourceId::Fdroid };
        if !self.store.source_picked && self.store.source != source {
            self.store.source = source;
            self.store.results.clear();
            self.store.searched = None;
        }
        let mut tasks = Vec::new();
        if became_live {
            tasks.push(self.report_viewport());
        }
        tasks.push(self.sync_mirror());
        if another {
            tasks.push(self.ask_device_again());
        }
        if switched {
            // Another Android, with apps of its own.
            self.apps.clear();
            self.apps_loaded = false;
            self.store.installed.clear();
            self.core.store_clear_finished();
            self.store.jobs.retain(|job| !job.state.is_finished());
            // Each version has an amount of memory of its own, and the start screen says how much.
            tasks.push(perform(&self.core, |core| async move { core.settings_state().await }, Message::Settings));
        }
        tasks.push(self.open_wanted());
        Task::batch(tasks)
    }

    /// Android came up, went away or was switched for another: what the Store, the apps and the
    /// account page say about it was about another one.
    fn ask_device_again(&self) -> Task<Message> {
        Task::batch([
            perform(&self.core, |core| async move { core.store_probe_guest(true).await }, Message::StoreState),
            perform(&self.core, |core| async move { core.list_apps().await }, Message::Apps),
            perform(&self.core, |core| async move { core.account_refresh(true).await }, Message::Account),
        ])
    }

    fn select(&mut self, workspace: Workspace) -> Task<Message> {
        self.show_account = false;
        self.profile_menu = false;
        let windowed = if workspace != Workspace::Device && self.theater { self.update(Message::ToggleTheater) } else { Task::none() };
        self.workspace = workspace;
        let load = match workspace {
            Workspace::Apps => perform(&self.core, |core| async move { core.list_apps().await }, Message::Apps),
            // The installed list too: an app installed through Play since then reads "Installed".
            Workspace::Store => Task::batch([
                self.load_store(),
                perform(&self.core, |core| async move { core.store_probe_guest(false).await }, Message::StoreState),
                perform(&self.core, |core| async move { core.list_apps().await }, Message::Apps),
            ]),
            Workspace::Settings => Task::batch([
                perform(&self.core, |core| async move { core.settings_state().await }, Message::Settings),
                perform(&self.core, |core| async move { core.defender_state().await }, Message::Defender),
            ]),
            _ => Task::none(),
        };
        Task::batch([windowed, load, self.report_viewport()])
    }

    /// What the store shows on opening: what it already has, or what it still needs.
    fn load_store(&mut self) -> Task<Message> {
        if self.store.source == SourceId::Play && self.store.searched.is_none() {
            return if self.store.shelves.is_empty() { self.load_shelves(false) } else { Task::none() };
        }
        if self.store.results.is_empty() && !self.store.searching { self.search() } else { Task::none() }
    }

    fn load_shelves(&mut self, force: bool) -> Task<Message> {
        if self.store.shelves_loading {
            return Task::none();
        }
        self.store.shelves_loading = true;
        self.store.shelves_error = None;
        perform(&self.core, move |core| async move { core.store_browse(force).await }, Message::StoreShelves)
    }

    /// Searches the chosen source. Google Play with nothing typed is its front page instead.
    fn search(&mut self) -> Task<Message> {
        self.store.ticket += 1;
        self.store.error = None;
        self.store.message = None;
        let (ticket, query, source) = (self.store.ticket, self.store.query.clone(), self.store.source);
        if source == SourceId::Play && query.trim().is_empty() {
            self.store.searching = false;
            self.store.searched = None;
            self.store.results.clear();
            return if self.store.shelves.is_empty() { self.load_shelves(false) } else { Task::none() };
        }
        self.store.searching = true;
        self.store.searched = Some(query.clone());
        perform(&self.core, move |core| async move { (ticket, core.store_search(&query, source, None).await) }, |(t, r)| {
            Message::StoreResults(t, r)
        })
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        let task = self.handle(message);
        match self.follow_controls() {
            Some(note) => Task::batch([task, self.say(note, 5)]),
            None => task,
        }
    }

    /// Whether the mouse belongs to the game.
    pub fn aiming(&self) -> bool {
        self.grab.is_some()
    }

    /// Takes the mouse when the key map wants it, and listens to a gamepad while Android's screen is
    /// what the user is looking at; lets go of both otherwise. A note for the user, if there is one.
    fn follow_controls(&mut self) -> Option<String> {
        let playing = self.focused && self.visible() && self.device.phase == EmuPhase::Running && !self.asking_to_close;
        if playing != self.pads.is_some() {
            self.pads = None;
            if playing {
                let core = self.core.clone();
                self.pads = PadWatch::start(move |pad, since| core.pad(pad, since));
            } else {
                self.core.pad_rest();
            }
        }
        self.core.pad_to_editor(self.mapping.panel == Some(crate::mapping::Panel::Keys));
        if !playing && self.core.is_aiming() {
            self.core.stop_aiming();
        }
        if self.core.is_aiming() == self.grab.is_some() {
            return None;
        }
        if self.grab.take().is_some() {
            return None;
        }
        let middle = self.pane.map(|pane| ((pane.center_x() * self.scale) as i32, (pane.center_y() * self.scale) as i32));
        self.grab = self.parent.zip(middle).and_then(|(window, (x, y))| {
            let core = self.core.clone();
            MouseGrab::start(oe_win::Hwnd(window), x, y, move |dx, dy| core.aim(dx, dy))
        });
        if self.grab.is_none() {
            self.core.stop_aiming();
            return Some("Windows did not let the mouse be taken.".to_owned());
        }
        let key = self.mapping.controls().iter().find_map(|control| match control {
            oe_core::keymap::Control::Aim { key, .. } => Some(key.label.clone()),
            _ => None,
        });
        Some(format!("The mouse looks around now. {} or Esc gives it back.", key.unwrap_or_default()))
    }

    /// Closes the app, and Android first if it is to `stop`.
    fn close(&mut self, stop: bool) -> Task<Message> {
        if self.closing {
            return Task::none();
        }
        self.closing = true;
        self.wanted = None;
        crate::only_one::closing(true);
        self.core.stop_mirror();
        // Handed back off this thread, which keeps answering messages meanwhile. Giving the
        // emulator its window back is a conversation with the emulator's own UI thread, and
        // with the guest-window watchdog that holds the same lock; blocking this thread in
        // the middle of it is how closing used to hang, window frozen, for good. A guest
        // that has not answered in three seconds is left to the exit.
        let core = self.core.clone();
        let (done, finished) = tokio::sync::oneshot::channel::<()>();
        std::thread::spawn(move || {
            core.release_guest_window();
            let _ = done.send(());
        });
        let core = self.core.clone();
        let close = Task::perform(
            async move {
                // Every finger up before the app goes: a key held as the window closes would
                // otherwise stay down in Android.
                let _ = tokio::time::timeout(Duration::from_secs(1), core.release_input()).await;
                let _ = tokio::time::timeout(Duration::from_secs(3), finished).await;
                // Cut off halfway, a stop would leave Android running with nothing to show for
                // it. It takes a few seconds, and has its own limits.
                if stop {
                    core.device_stop().await;
                }
                core.stopped().await;
            },
            |()| Message::FinishClose,
        );
        // Nobody has to watch that.
        match self.window {
            Some(id) if stop || self.core.is_stopping() => Task::batch([window::set_mode(id, window::Mode::Hidden), close]),
            _ => close,
        }
    }

    fn handle(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Core(event) => self.on_core_event(event),
            Message::Window(Some(id)) => {
                self.window = Some(id);
                let monitor = window::monitor_size(id).map(Message::Monitor);
                let parent = window::run(id, |w| {
                    use raw_window_handle::RawWindowHandle;
                    match w.window_handle().map(|h| h.as_raw()) {
                        Ok(RawWindowHandle::Win32(handle)) => handle.hwnd.get(),
                        _ => 0,
                    }
                });
                Task::batch([parent.map(Message::Parent), window::scale_factor(id).map(Message::Scale), monitor])
            }
            Message::Window(None) => Task::none(),
            Message::Parent(hwnd) => {
                self.parent = (hwnd != 0).then_some(hwnd);
                self.tint_frame();
                self.report_viewport()
            }
            Message::Scale(scale) => {
                self.scale = scale;
                self.report_viewport()
            }
            Message::Pane(bounds) => {
                self.pane = Some(bounds);
                self.report_viewport()
            }
            Message::Embedded(embedded) => {
                self.embedded = embedded;
                self.sync_mirror()
            }
            Message::Tick => Task::none(),
            Message::Poll => {
                // Windows may have been switched between light and dark.
                if self.settings.state.as_ref().is_some_and(|state| state.settings.theme == ThemeChoice::System) {
                    let tokens = theme::resolve(ThemeChoice::System);
                    if tokens != self.tokens {
                        self.tokens = tokens;
                        self.tint_frame();
                    }
                }
                perform(&self.core, |core| async move { core.device_state().await }, Message::Device)
            }
            Message::CloseAlways(always) => {
                self.close_always = always;
                Task::none()
            }
            Message::StayOpen => {
                self.asking_to_close = false;
                Task::none()
            }
            Message::CloseWith { stop, always } => {
                self.asking_to_close = false;
                let remember = if always { self.change_settings(move |s| s.stop_on_close = Some(stop)) } else { Task::none() };
                Task::batch([remember, self.close(stop)])
            }
            Message::SetStopOnClose(choice) => self.change_settings(move |s| s.stop_on_close = choice),
            Message::CloseRequested => {
                let runs = matches!(self.device.phase, EmuPhase::Running | EmuPhase::Starting) && !self.core.is_stopping();
                let stop = self.settings.state.as_ref().and_then(|state| state.settings.stop_on_close);
                if runs && stop.is_none() && !self.restarting && !self.closing {
                    // Closed once more, the question is answered: just go.
                    if !std::mem::replace(&mut self.asking_to_close, true) {
                        return self.come_forward();
                    }
                }
                self.close(runs && stop == Some(true) && !self.restarting)
            }
            Message::FinishClose => {
                crate::direct3d::leave_no_trace();
                let next = match self.core.update_ready_installer() {
                    Some(installer) => oe_core::update::run_installer(&installer, self.restarting).map_err(|error| error.0),
                    None if self.restarting => std::env::current_exe()
                        .and_then(|exe| std::process::Command::new(exe).spawn())
                        .map(|_| ())
                        .map_err(|error| format!("Could not start open-emulator again: {error}")),
                    None => Ok(()),
                };
                if let (Err(why), true) = (next, self.restarting) {
                    (self.closing, self.restarting, self.mirroring) = (false, false, false);
                    crate::only_one::closing(false);
                    return Task::batch([self.say(why, 20), self.report_viewport()]);
                }
                // Ended here rather than through `iced::exit`. Everything worth keeping is already
                // on disk, and the toolkit's shutdown waits for any background work still inside a
                // blocking call, an adb read or a guest preparation, which can take minutes. That
                // wait was the app freezing on close, window and all.
                std::process::exit(0)
            }
            // Anything but an app is for Android's own apps to open.
            Message::FileDropped(path) if !has_package_extension(&path.to_string_lossy()) => self.update(Message::FilesPicked(vec![path])),
            Message::FileDropped(path) => {
                let shown = self.select(Workspace::Store);
                Task::batch([shown, perform(&self.core, move |core| async move { core.store_install_files(&[path]).await }, Message::FilesQueued)])
            }
            // The question over the page comes before the game and everything else.
            Message::Key(key, modifiers, ..) if self.asking_to_close => match &key {
                keyboard::Key::Named(keyboard::key::Named::Enter | keyboard::key::Named::Escape) => self.on_key(key, modifiers, None, false),
                _ => Task::none(),
            },
            Message::Key(key, modifiers, code, repeat, text) => match self.mapping_key(code, modifiers, repeat) {
                Some(task) => task,
                None => self.on_key(key, modifiers, text.as_deref(), repeat),
            },
            Message::KeyUp(code) => {
                if let Some(code) = code {
                    self.core.key_event(code, false);
                }
                Task::none()
            }
            Message::Minimised(minimised) => {
                if minimised == self.minimised {
                    return Task::none();
                }
                // Nobody sees the picture, and drawing it costs a game's worth of work.
                self.minimised = minimised;
                self.sync_mirror()
            }
            Message::Focused => {
                self.focused = true;
                Task::none()
            }
            Message::PointerLeft => {
                self.over_screen = false;
                Task::none()
            }
            Message::MouseButton(code) => {
                let editing = self.mapping.panel == Some(crate::mapping::Panel::Keys);
                if (!self.over_screen && !editing && !self.aiming()) || self.mapping_button(code) {
                    return Task::none();
                }
                // Nothing of the map's: it goes back, as it does in most programs that show a phone.
                if code == "MouseRight" && self.over_screen && !editing && !self.aiming() && !self.mapping.active() {
                    return self.handle(Message::Press("KEYCODE_BACK"));
                }
                Task::none()
            }
            Message::Unfocused => {
                self.focused = false;
                self.core.release_keys();
                if self.pressed.is_some() {
                    return self.update(Message::PointerUp);
                }
                Task::none()
            }
            Message::Mapping(message) => self.on_mapping(message),

            Message::AndroidChoiceNeeded(needed) => {
                if needed || self.setup.picking.is_some() {
                    // The default, open-emulator's own build, is picked to begin with.
                    self.ask_android(self.setup.picking.unwrap_or(ProfileId::Openemu));
                    return Task::none();
                }
                self.run_setup()
            }
            Message::Monitor(size) => match (size, self.window) {
                // On a small or much enlarged screen it would reach below the edge.
                (Some(size), Some(id)) if size.width < 1100.0 || size.height < 840.0 => window::maximize(id, true),
                _ => Task::none(),
            },
            Message::CountRate => {
                let drawn = std::mem::take(&mut self.drawn);
                // Nobody counted for a while, and this is what has been drawn in all of it.
                let since = self.counted.replace(Instant::now()).map(|last| last.elapsed().as_secs_f32()).filter(|since| (0.3..3.0).contains(since));
                self.rate = since.map(|since| (drawn as f32 / since).round() as u32);
                Task::none()
            }
            Message::SendFiles => Task::perform(
                async {
                    let files = rfd::AsyncFileDialog::new().set_title("Which files should go to Android?").pick_files().await;
                    files.unwrap_or_default().iter().map(|file| file.path().to_owned()).collect()
                },
                Message::FilesPicked,
            ),
            Message::FilesPicked(files) if files.is_empty() => Task::none(),
            Message::FilesPicked(_) if self.device.phase != EmuPhase::Running => {
                self.say("Start Android first. Then the files can go there.", 10)
            }
            Message::FilesPicked(files) => {
                self.copies.left += 1;
                let count = files.len();
                let said = self.say("Copying to Android…", 60 * 60);
                Task::batch([
                    said,
                    perform(&self.core, move |core| async move { core.send_files(&files).await }, move |sent| Message::FilesSent(sent, count)),
                ])
            }
            Message::FilesSent(sent, count) => {
                match sent {
                    Ok(()) => self.copies.sent += count,
                    Err(why) => {
                        self.copies.failed.get_or_insert(why);
                    }
                }
                self.copied()
            }
            Message::FetchFiles => {
                self.copies.left += 1;
                let said = self.say("Copying from Android…", 60 * 60);
                Task::batch([said, perform(&self.core, |core| async move { core.fetch_files().await }, Message::FilesFetched)])
            }
            Message::FilesFetched(fetched) => {
                match fetched {
                    Ok(folder) => self.copies.fetched = Some(folder),
                    Err(why) => {
                        self.copies.failed.get_or_insert(why);
                    }
                }
                self.copied()
            }
            Message::MakeShortcut(package) => {
                let Some(installed) = self.apps.iter().find(|app| app.package_name == package).cloned() else { return Task::none() };
                let name = installed.label.clone();
                perform(&self.core, move |core| async move { core.make_shortcut(installed).await }, move |made| Message::ShortcutMade(name.clone(), made))
            }
            Message::ShortcutMade(name, made) => {
                self.apps_ui.note = Some(match made {
                    Ok(()) => format!("{name} is on your desktop now. Its icon starts Android too."),
                    Err(why) => why,
                });
                Task::none()
            }
            Message::SetShowRate(on) => {
                self.rate = None;
                self.change_settings(move |s| s.show_rate = on)
            }
            Message::SetPictureEdge(edge) => self.change_settings(move |s| s.picture_edge = edge),
            Message::KeepIt => {
                self.settings.deleting = None;
                Task::none()
            }
            Message::ErasePhone if self.settings.deleting != Some(Deleting::Phone) => {
                self.settings.deleting = Some(Deleting::Phone);
                Task::none()
            }
            Message::ErasePhone => {
                self.settings.deleting = None;
                self.settings.working = true;
                perform(&self.core, |core| async move { core.erase_phone().await }, Message::Settings)
            }
            Message::RemoveVersion(profile) if self.settings.deleting != Some(Deleting::Version(profile)) => {
                self.settings.deleting = Some(Deleting::Version(profile));
                Task::none()
            }
            Message::RemoveVersion(profile) => {
                self.settings.deleting = None;
                self.settings.working = true;
                perform(&self.core, move |core| async move { core.remove_version(profile).await }, Message::Settings)
            }
            Message::PickAndroid(profile) => {
                if self.setup.picking.is_some() {
                    self.setup.picking = Some(profile);
                }
                Task::none()
            }
            Message::ConfirmAndroid => {
                let Some(profile) = self.setup.picking.take() else {
                    return Task::none();
                };
                // From the top: an earlier run's results are about another version.
                self.setup.steps = self.core.setup_steps();
                self.setup.progress = None;
                self.setup.running = true;
                self.setup.finished = false;
                perform(&self.core, move |core| async move { core.device_set_profile(profile).await }, Message::AndroidChosen)
            }
            Message::SetupBack => {
                let Some(previous) = self.setup.back_to.take() else {
                    return Task::none();
                };
                self.give_up_setup();
                self.setup.picking = None;
                self.ready = true;
                let shown = self.report_viewport();
                if previous == self.device.profile {
                    return shown;
                }
                // The switch was made, and the download failed or is not wanted after all: the
                // version before it is still here.
                Task::batch([shown, perform(&self.core, move |core| async move { core.device_set_profile(previous).await }, Message::Device)])
            }
            Message::SetupChoose => {
                self.give_up_setup();
                self.ask_android(self.device.profile);
                Task::none()
            }
            Message::AgreeToLicenses => {
                let shown = std::mem::take(&mut self.setup.licenses);
                self.core.agree_to_licenses(shown.into_iter().map(|open| open.license).collect());
                Task::none()
            }
            Message::AndroidChosen(device) => {
                let shown = self.set_device(device);
                Task::batch([shown, self.run_setup()])
            }
            Message::SetupDone(run, _) if run != self.setup.run => Task::none(),
            Message::SetupDone(_, results) => {
                self.setup.running = false;
                self.setup.finished = true;
                for status in results {
                    if let Some(step) = self.setup.steps.iter_mut().find(|s| s.id == status.id) {
                        *step = status;
                    }
                }
                // The question is still open, which happens only with `OPEN_EMULATOR_VIEW=android`
                // and the checks it runs beside it: setup has not started, so nothing to hand over.
                if self.setup_passed() && self.setup.picking.is_none() {
                    self.ready = true;
                    self.setup.back_to = None;
                }
                Task::batch([self.report_viewport(), self.open_wanted()])
            }
            Message::SetupRetry => self.run_setup(),
            Message::SetupContinue => {
                self.ready = true;
                self.report_viewport()
            }
            Message::SetupDetails => {
                self.setup.show_details = !self.setup.show_details;
                Task::none()
            }

            Message::Select(workspace) => self.select(workspace),
            Message::ToggleAccount => {
                self.show_account = !self.show_account;
                self.profile_menu = false;
                // Asked afresh: the last thing done may have been signing in on the device.
                let refresh = if self.show_account {
                    perform(&self.core, |core| async move { core.account_refresh(true).await }, Message::Account)
                } else {
                    Task::none()
                };
                Task::batch([refresh, self.report_viewport()])
            }
            Message::ToggleProfileMenu => {
                self.profile_menu = !self.profile_menu;
                Task::none()
            }
            Message::SetProfile(profile) => {
                self.profile_menu = false;
                if profile == self.device.profile {
                    return Task::none();
                }
                if let Some(why) = self.core.files_elsewhere() {
                    return self.say(why, 12);
                }
                if self.device.busy || self.device.phase == EmuPhase::Running {
                    return self.say(format!("Stop Android first, then choose “{}” again.", profile.spec().label), 12);
                }
                // A version that is not on this PC is a download of a gigabyte or more, so it is
                // asked about first, on the screen the first launch asks on.
                if self.core.download_needed(profile) {
                    self.ask_android(profile);
                    self.setup.back_to = Some(self.device.profile);
                    self.ready = false;
                    return self.report_viewport();
                }
                perform(&self.core, move |core| async move { core.device_set_profile(profile).await }, Message::Device)
            }
            Message::SwitchToPlay => {
                self.wanted = None;
                perform(&self.core, |core| async move { core.device_stop().await }, Message::StoppedForPlay)
            }
            Message::StoppedForPlay(device) => {
                let shown = self.set_device(device);
                Task::batch([shown, self.update(Message::SetProfile(ProfileId::Play))])
            }
            Message::DeviceStart => perform(&self.core, |core| async move { core.device_start(false).await }, Message::Device),
            Message::DeviceRestart => perform(&self.core, |core| async move { core.device_start(true).await }, Message::Device),
            Message::DeviceStop => {
                // Not started again for an app that a shortcut asked for.
                self.wanted = None;
                perform(&self.core, |core| async move { core.device_stop().await }, Message::Device)
            }
            Message::DevicePrepare => perform(&self.core, |core| async move { core.device_prepare().await }, Message::Device),
            Message::Device(device) => self.set_device(device),
            Message::Press(keycode) => {
                if self.core.button(keycode) {
                    return Task::none();
                }
                perform(&self.core, move |core| async move { core.key(keycode).await }, |_| Message::Tick)
            }
            Message::Rotate => perform(&self.core, |core| async move { core.rotate_device().await }, |_| Message::Tick),
            Message::Screenshot => perform(
                &self.core,
                |core| async move {
                    let png = core.screenshot().await.ok_or("Android gave no picture. Try again once its screen is showing.")?;
                    let folder = oe_win::folders::pictures().ok_or("Windows does not say where your pictures are.")?.join("open-emulator");
                    let failed = |error: std::io::Error| format!("The screenshot could not be saved in {}: {error}", folder.display());
                    std::fs::create_dir_all(&folder).map_err(failed)?;
                    let name = oe_win::folders::time_for_a_name();
                    let path = (1..)
                        .map(|number| folder.join(if number == 1 { format!("Screenshot {name}.png") } else { format!("Screenshot {name} ({number}).png") }))
                        .find(|path| !path.exists())
                        .unwrap_or_default();
                    std::fs::write(&path, png).map_err(failed)?;
                    Ok(path)
                },
                Message::ScreenshotSaved,
            ),
            Message::ScreenshotSaved(Ok(path)) => {
                let told = self.say("Screenshot saved in Pictures, in the folder open-emulator.", 10);
                self.toast_link = Some(("Look at it", Message::Open(path.display().to_string())));
                told
            }
            Message::ScreenshotSaved(Err(why)) => self.say(why, 10),
            Message::ToggleTheater => {
                self.theater = !self.theater;
                match self.window {
                    Some(id) => window::set_mode(id, if self.theater { window::Mode::Fullscreen } else { window::Mode::Windowed }),
                    None => Task::none(),
                }
            }
            Message::PointerMoved(point) => {
                self.pointer = Some(point);
                self.over_screen = true;
                if self.pressed.is_some() && self.core.has_native_input() {
                    self.send_pointer(point, true);
                }
                Task::none()
            }
            Message::PointerDown if self.aiming() => {
                self.core.key_event(oe_core::keymap::FIRE, true);
                Task::none()
            }
            Message::PointerDown => {
                // A press on the bars beside the picture is no touch: it would land on the edge
                // of the screen, where a game's buttons or the back gesture can be.
                self.pressed = self.pointer.filter(|point| self.on_screen(*point)).map(|point| (point, Instant::now()));
                if let Some((point, _)) = self.pressed.filter(|_| self.core.has_native_input()) {
                    self.send_pointer(point, true);
                }
                Task::none()
            }
            Message::PointerUp => {
                // Heard twice over the screen (there and window-wide), and window-wide for every
                // click elsewhere: only a press on the screen has a release to send.
                if self.core.key_event(oe_core::keymap::FIRE, false) || self.pressed.is_none() {
                    return Task::none();
                }
                if self.core.has_native_input() {
                    self.pressed = None;
                    if !self.pointer.is_some_and(|point| self.send_pointer(point, false)) {
                        self.core.lift_pointer();
                    }
                    return Task::none();
                }
                self.on_pointer_up()
            }
            Message::Wheel(lines) => {
                let code = if lines > 0.0 { "WheelUp" } else { "WheelDown" };
                if self.wheeled.is_some_and(|at| at.elapsed() < Duration::from_millis(100)) {
                    // Each press of the map's lasts a moment: a fast turn would leave a queue of them.
                    return Task::none();
                }
                if lines != 0.0 && self.mapping_button(code) {
                    self.core.key_event(code, false);
                    self.wheeled = Some(Instant::now());
                    return Task::none();
                }
                if self.aiming() || self.mapping.panel == Some(crate::mapping::Panel::Keys) {
                    return Task::none();
                }
                let dy = (lines * 120.0).round() as i32;
                let Some((x, y)) = self.pointer.filter(|point| self.on_screen(*point)).and_then(|point| self.to_picture(point)) else {
                    return Task::none();
                };
                self.core.wheel(dy, x, y);
                Task::none()
            }
            Message::Typed(_) => Task::none(),

            // No answer says nothing about the apps: what was known stands.
            Message::Apps(None) => Task::none(),
            Message::Apps(Some(apps)) => {
                let icons: Vec<PathBuf> = apps.iter().filter_map(|app| app.icon.clone()).collect();
                self.apps = apps;
                self.apps_loaded = true;
                self.store.installed.clear();
                self.remember_images(&icons)
            }
            Message::Images(images) => {
                self.icons.extend(images);
                self.forget_images();
                Task::none()
            }
            Message::RefreshApps => perform(&self.core, |core| async move { core.list_apps().await }, Message::Apps),
            Message::Launch(package) => {
                self.workspace = Workspace::Device;
                (self.show_account, self.profile_menu) = (false, false);
                self.apps_ui = AppsUi::default();
                let name = self.apps.iter().find(|app| app.package_name == package).map_or_else(|| package.clone(), |app| app.label.clone());
                Task::batch([
                    perform(&self.core, move |core| async move { (core.launch_app(&package).await, name) }, |(opened, name)| Message::Launched(opened, name)),
                    self.report_viewport(),
                ])
            }
            Message::Launched(true, _) => Task::none(),
            Message::Launched(false, name) => self.say(format!("{name} could not be opened. It may have no screen of its own."), 10),
            Message::AppsQuery(query) => {
                self.apps_ui.query = query;
                Task::none()
            }
            Message::AppsOpenFirst => {
                let wanted = self.apps_ui.query.trim().to_lowercase();
                let first = self.apps_found(&wanted).next().map(|app| app.package_name.clone());
                first.filter(|_| !wanted.is_empty()).map_or_else(Task::none, |package| self.update(Message::Launch(package)))
            }
            Message::AppMenu(package) => {
                self.apps_ui = AppsUi { query: std::mem::take(&mut self.apps_ui.query), open: package, ..AppsUi::default() };
                Task::none()
            }
            Message::AppDo(action) => {
                let Some(package) = self.apps_ui.open.clone().filter(|_| !self.apps_ui.working) else { return Task::none() };
                if matches!(action, AppAction::ClearData | AppAction::Uninstall) && self.apps_ui.asking != Some(action) {
                    self.apps_ui.asking = Some(action);
                    self.apps_ui.note = None;
                    return Task::none();
                }
                self.apps_ui.working = true;
                perform(
                    &self.core,
                    move |core| async move {
                        let done = core.act_on_app(action, &package).await;
                        (package, done)
                    },
                    move |(package, done)| Message::AppDone(action, package, done),
                )
            }
            Message::AppDone(action, package, done) => {
                let name = self.apps.iter().find(|app| app.package_name == package).map_or_else(|| package.clone(), |app| app.label.clone());
                // Its card may be closed by now, and another app's open.
                let is_open = self.apps_ui.open.as_ref() == Some(&package);
                if is_open {
                    self.apps_ui.working = false;
                }
                if let Err(why) = done {
                    if !is_open {
                        return self.say(format!("{name}: that did not work. Android says: {why}"), 15);
                    }
                    self.apps_ui.asking = None;
                    self.apps_ui.note = Some(format!("That did not work. Android says: {why}"));
                    return Task::none();
                }
                let closed = if is_open { self.update(Message::AppMenu(None)) } else { Task::none() };
                let after = match action {
                    AppAction::Info => self.show_device(),
                    AppAction::Stop => self.say(format!("{name} is stopped."), 6),
                    AppAction::ClearData => self.say(format!("Everything {name} had saved is deleted."), 8),
                    AppAction::Uninstall => {
                        // Gone from the Store's list of what is installed too.
                        self.store.installed.retain(|installed| *installed != package);
                        self.store.jobs.retain(|job| job.state != InstallState::Done || (job.package_name != package && job.resolved_package.as_deref() != Some(&package)));
                        self.apps.retain(|app| app.package_name != package);
                        let list = self.update(Message::RefreshApps);
                        Task::batch([self.say(format!("{name} is uninstalled."), 6), list])
                    }
                };
                Task::batch([closed, after])
            }

            Message::StoreQuery(query) => {
                self.store.query = query;
                self.store.detail = None;
                self.store.opening = None;
                // Google Play is searched over the network, so when Enter is pressed rather than at
                // every key; emptying the box goes back to its front page.
                if self.store.source == SourceId::Play && !self.store.query.trim().is_empty() {
                    return Task::none();
                }
                self.search()
            }
            Message::StoreSearch => {
                self.store.detail = None;
                self.store.opening = None;
                self.search()
            }
            Message::StoreResults(ticket, results) => {
                if ticket == self.store.ticket {
                    self.store.searching = false;
                    match results {
                        Ok(results) => {
                            let icons: Vec<PathBuf> = results.iter().filter_map(|app| app.icon.clone()).collect();
                            self.store.results = results;
                            return self.remember_images(&icons);
                        }
                        Err(error) => {
                            self.store.results.clear();
                            self.store.error = Some(error);
                        }
                    }
                }
                Task::none()
            }
            Message::StoreShelves(shelves) => {
                self.store.shelves_loading = false;
                match shelves {
                    Ok(shelves) => {
                        let icons: Vec<PathBuf> = shelves.iter().flat_map(|shelf| &shelf.apps).filter_map(|app| app.icon.clone()).collect();
                        self.store.shelves = shelves;
                        self.store.shelves_error = None;
                        return self.remember_images(&icons);
                    }
                    Err(error) => self.store.shelves_error = Some(error),
                }
                Task::none()
            }
            Message::StoreRetry => {
                if self.store.source == SourceId::Play && self.store.searched.is_none() { self.load_shelves(true) } else { self.search() }
            }
            Message::StoreRefreshIndex => {
                // Back to "Fetching the catalogue" while it tries again.
                self.store.state.index_error = None;
                perform(&self.core, |core| async move { core.store_refresh_index(true).await }, Message::StoreIndexRefreshed)
            }
            Message::StoreIndexRefreshed(state) => {
                self.store.state = state;
                if self.store.source == SourceId::Fdroid { self.search() } else { Task::none() }
            }
            Message::StoreSource(source) => {
                self.store.source_picked = true;
                self.store.source = source;
                self.store.detail = None;
                self.store.opening = None;
                self.store.results.clear();
                self.search()
            }
            Message::StoreOpen(source, package) => {
                self.store.detail_ticket += 1;
                self.store.opening = Some(package.clone());
                self.store.message = None;
                let ticket = self.store.detail_ticket;
                perform(&self.core, move |core| async move { (ticket, core.store_detail(source, &package).await) }, |(t, d)| {
                    Message::StoreDetail(t, d)
                })
            }
            Message::StoreDetail(ticket, detail) => {
                // A page that arrives after Back, or after another app was opened, is not shown.
                if ticket != self.store.detail_ticket || self.store.opening.is_none() {
                    return Task::none();
                }
                self.store.opening = None;
                match detail {
                    Ok(detail) => {
                        let images: Vec<PathBuf> = detail.app.icon.iter().chain(&detail.screenshots).cloned().collect();
                        self.store.detail = Some(detail);
                        return self.remember_images(&images);
                    }
                    Err(error) => self.store.message = Some(format!("That app’s page could not be opened. {error}")),
                }
                Task::none()
            }
            Message::StoreBack => {
                self.store.detail = None;
                self.store.opening = None;
                Task::none()
            }
            Message::StoreInstall(SourceId::Play, package, _) => {
                self.store.message = None;
                perform(
                    &self.core,
                    move |core| async move {
                        let outcome = core.play_get(&package).await;
                        (package, outcome)
                    },
                    |(package, outcome)| Message::PlayGot(package, outcome),
                )
            }
            Message::PlayGot(_, outcome) => match outcome {
                PlayGet::Opened => Task::batch([
                    self.show_device(),
                    self.say("Google Play is open on the device: press Install there. If Play asks, sign in to Google first.", 15),
                ]),
                PlayGet::NoPlay => {
                    self.store.message = Some(NO_PLAY.to_owned());
                    Task::none()
                }
                PlayGet::NotRunning => {
                    self.store.message = Some("Start the device first: apps from Google Play are installed by the Play Store inside Android.".to_owned());
                    Task::none()
                }
                PlayGet::Failed => {
                    self.store.message = Some("Google Play didn’t open on the device. Try again.".to_owned());
                    Task::none()
                }
            },
            Message::ToastExpired(number) => {
                if number == self.toasts {
                    self.toast = None;
                }
                Task::none()
            }
            Message::StoreCancel(job) => {
                self.core.store_cancel(&job);
                Task::none()
            }
            Message::StoreClear => {
                self.core.store_clear_finished();
                self.store.jobs.retain(|job| !job.state.is_finished());
                Task::none()
            }
            Message::StoreAgain(id) => {
                let Some(place) = self.store.jobs.iter().position(|job| job.id == id) else { return Task::none() };
                let job = self.store.jobs.remove(place);
                self.update(Message::StoreInstall(job.source, job.package_name, None))
            }
            Message::StoreForget(file) => {
                self.store.detail = None;
                perform(&self.core, move |core| async move { core.store_forget_file(file).await }, |_| Message::StoreRetry)
            }
            Message::StoreInstall(source, package, version) => {
                perform(&self.core, move |core| async move { core.store_install(source, &package, version).await }, Message::StoreStarted)
            }
            Message::StoreStarted(job) => {
                if let Some(job) = job {
                    self.upsert_job(job);
                } else {
                    self.store.message = Some("That app could not be found in the catalogue.".into());
                }
                Task::none()
            }
            Message::StoreState(state) => {
                self.store.state = state;
                Task::none()
            }
            Message::InstallFromFile => Task::perform(
                async {
                    rfd::AsyncFileDialog::new()
                        .set_title("Choose an app to install")
                        .add_filter("Android apps", &["apk", "xapk", "apks"])
                        .pick_files()
                        .await
                        .map(|files| files.into_iter().map(|file| file.path().to_owned()).collect())
                        .unwrap_or_default()
                },
                Message::FilesChosen,
            ),
            Message::FilesChosen(paths) if paths.is_empty() => Task::none(),
            Message::FilesChosen(paths) => {
                perform(&self.core, move |core| async move { core.store_install_files(&paths).await }, Message::FilesQueued)
            }
            Message::FilesQueued(jobs) => {
                for job in jobs {
                    self.upsert_job(job);
                }
                Task::none()
            }
            Message::Settings(state) => {
                let edge = |state: &SettingsState| state.settings.picture_edge;
                let resized = self.settings.state.as_ref().is_some_and(|before| edge(before) != edge(&state));
                self.tokens = theme::resolve(state.settings.theme);
                self.tint_frame();
                self.settings.cores = None;
                self.settings.ram = None;
                self.settings.density = None;
                self.settings.working = false;
                self.settings.state = Some(state);
                if resized { self.report_viewport() } else { Task::none() }
            }
            Message::SetTheme(choice) => self.change_settings(move |s| s.theme = choice),
            Message::SetDevice(device) => self.change_settings(move |s| s.device = device),
            Message::SetEmulatorWindow(on) => self.change_settings(move |s| s.emulator_window = on),
            Message::SetOwnMachine(on) => self.change_settings(move |s| s.own_machine = on),
            Message::SliderCores(value) => {
                self.settings.cores = Some(value);
                Task::none()
            }
            Message::SliderRam(value) => {
                self.settings.ram = Some(value);
                Task::none()
            }
            Message::SliderDensity(value) => {
                self.settings.density = Some(value);
                Task::none()
            }
            Message::CommitSliders => {
                let (cores, ram, density) = (self.settings.cores, self.settings.ram, self.settings.density);
                self.change_settings(move |s| {
                    if let Some(cores) = cores {
                        s.cores = Some(cores.round() as u32);
                    }
                    if let Some(ram) = ram {
                        s.ram_mb = Some(ram.round() as u32);
                    }
                    if let Some(density) = density {
                        s.density = Some(density.round() as u32);
                    }
                })
            }
            Message::AutoCores(auto) => {
                let value = self.settings.state.as_ref().map(|s| s.tuning.auto_cores);
                self.change_settings(move |s| s.cores = if auto { None } else { value })
            }
            Message::AutoRam(auto) => {
                let value = self.settings.state.as_ref().map(|s| s.tuning.auto_ram_mb);
                self.change_settings(move |s| s.ram_mb = if auto { None } else { value })
            }
            Message::AutoDensity(auto) => {
                let value = self.settings.state.as_ref().map(|s| s.tuning.auto_density);
                self.change_settings(move |s| s.density = if auto { None } else { value })
            }
            Message::ChooseFolder if self.settings.moving.is_some() => Task::none(),
            Message::ChooseFolder => Task::perform(
                async {
                    rfd::AsyncFileDialog::new().set_title("Where should Android be downloaded?").pick_folder().await.map(|f| f.path().to_owned())
                },
                Message::FolderChosen,
            ),
            Message::FolderChosen(None) => Task::none(),
            // Two of these windows can be open at once.
            Message::FolderChosen(_) if self.settings.moving.is_some() => Task::none(),
            Message::FolderChosen(Some(folder)) => {
                self.settings.moving = Some(0);
                perform(&self.core, move |core| async move { core.settings_move_download_folder(&folder).await }, Message::FolderMoved)
            }
            Message::FolderMoved(state) => {
                self.settings.moving = None;
                // Nothing to look at first when Android is not set up yet.
                if !self.ready && self.core.files_elsewhere().is_some() {
                    return self.update(Message::RestartApp);
                }
                self.update(Message::Settings(state))
            }
            Message::FreeSpace => {
                self.settings.working = true;
                perform(&self.core, |core| async move { core.settings_free_space().await }, Message::Settings)
            }
            Message::TurnOnAcceleration => {
                self.turning_on = true;
                perform(&self.core, |core| async move { core.turn_on_acceleration().await }, Message::AccelerationTurnedOn)
            }
            Message::AccelerationTurnedOn(done) => {
                self.turning_on = false;
                match done {
                    Ok(()) => perform(&self.core, |core| async move { core.settings_state().await }, Message::Settings),
                    Err(why) => self.say(format!("Hardware acceleration was not turned on: {why}"), 10),
                }
            }
            Message::Open(target) => {
                if self.core.open_outside(&target) { Task::none() } else { self.say("Windows could not open that.", 6) }
            }
            // The same way out as closing the window: it waits for what must not be cut off.
            Message::RestartApp => {
                self.restarting = true;
                self.update(Message::CloseRequested)
            }
            Message::Defender(state) => {
                self.settings.defender = Some(state);
                Task::none()
            }
            Message::SetDefender(enabled) => {
                self.settings.defender_message = None;
                perform(&self.core, move |core| async move { core.defender_set_excluded(enabled).await }, Message::DefenderDone)
            }
            Message::DefenderDone(result) => {
                self.settings.defender = Some(result.state);
                self.settings.defender_message = Some(match (result.error, result.state) {
                    (Some(why), _) => format!("Nothing was changed: {why}"),
                    // Defender does not tell an ordinary user what it leaves out.
                    (None, ExclusionState::Unknown) => "Windows took the change.".to_owned(),
                    (None, _) => String::new(),
                })
                .filter(|said| !said.is_empty());
                Task::none()
            }
            Message::UpdateCheck => perform(&self.core, |core| async move { core.update_check().await }, Message::Update),
            Message::UpdateDownload => perform(&self.core, |core| async move { core.update_download().await }, Message::Update),
            Message::UpdateInstall => self.update(Message::RestartApp),
            Message::Update(state) => {
                self.update = state;
                Task::none()
            }

            Message::Account(state) => {
                // A field someone is typing in keeps what they typed. This arrives by itself too,
                // when Android starts or stops.
                let fields = |state: &AccountState| (state.profile.email.clone().unwrap_or_default(), state.profile.display_name.clone());
                let (old, new) = (self.account.state.as_ref().map(fields).unwrap_or_default(), fields(&state));
                if self.account.email == old.0 {
                    self.account.email = new.0;
                }
                if self.account.name == old.1 {
                    self.account.name = new.1;
                }
                self.account.state = Some(state);
                Task::none()
            }
            Message::EmailInput(value) => {
                self.account.email = value;
                Task::none()
            }
            Message::SaveEmail => {
                let state = self.core.account_set_email(Some(&self.account.email));
                self.account.email = state.profile.email.clone().unwrap_or_default();
                self.update(Message::Account(state))
            }
            Message::NameInput(value) => {
                self.account.name = value;
                Task::none()
            }
            Message::SaveName => {
                let state = self.core.account_set_display_name(&self.account.name);
                self.account.name = state.profile.display_name.clone();
                self.update(Message::Account(state))
            }
            Message::PasswordInput(value) => {
                self.account.password = value;
                Task::none()
            }
            Message::SavePassword => {
                let password = std::mem::take(&mut self.account.password);
                let state = self.core.account_set_password(Some(&password));
                self.account.message = Some(if state.profile.has_stored_password {
                    "Password saved in the Windows keychain.".into()
                } else {
                    "The password could not be stored on this PC.".into()
                });
                self.update(Message::Account(state))
            }
            Message::ClearPassword => {
                let state = self.core.account_set_password(None);
                self.update(Message::Account(state))
            }
            Message::SetAutoFill(enabled) => {
                let state = self.core.account_set_auto_fill(enabled);
                self.update(Message::Account(state))
            }
            Message::SignOut if !self.account.confirm_sign_out => {
                self.account.confirm_sign_out = true;
                Task::none()
            }
            Message::SignOut => {
                self.account.confirm_sign_out = false;
                let state = self.core.account_sign_out();
                self.account.email.clear();
                self.account.name.clear();
                self.update(Message::Account(state))
            }
            Message::BeginSignIn => perform(&self.core, |core| async move { core.account_begin_sign_in().await }, Message::FillDone),
            Message::Fill(field) => {
                // The address in the field is the one meant, saved or not yet.
                let meant = field == FillField::Email && !self.account.email.trim().is_empty();
                let saved = if meant { self.update(Message::SaveEmail) } else { Task::none() };
                Task::batch([saved, perform(&self.core, move |core| async move { core.account_fill(field).await }, Message::FillDone)])
            }
            // It happened on the device, so that is what is shown; what went wrong is said here.
            Message::FillDone(result) if result.ok => {
                self.account.message = None;
                Task::batch([self.show_device(), self.say(result.message, 15)])
            }
            Message::FillDone(result) => {
                self.account.message = Some(result.message);
                Task::none()
            }
        }
    }

    /// Reads image files not read yet, away from the window's own thread, so drawing never waits
    /// for the disk.
    fn remember_images(&mut self, paths: &[PathBuf]) -> Task<Message> {
        let wanted: Vec<PathBuf> = paths.iter().filter(|path| !self.icons.contains_key(*path)).cloned().collect();
        if wanted.is_empty() {
            return Task::none();
        }
        let read = tokio::task::spawn_blocking(move || {
            wanted.into_iter().filter_map(|path| Some((path.clone(), image::Handle::from_bytes(std::fs::read(path).ok()?)))).collect::<Vec<_>>()
        });
        Task::perform(async move { read.await.unwrap_or_default() }, Message::Images)
    }

    /// Lets go of pictures of pages long left, once there are many.
    fn forget_images(&mut self) {
        if self.icons.len() <= 400 {
            return;
        }
        let store = &self.store;
        let shown: std::collections::HashSet<&PathBuf> = (self.apps.iter().filter_map(|app| app.icon.as_ref()))
            .chain(store.results.iter().filter_map(|app| app.icon.as_ref()))
            .chain(store.shelves.iter().flat_map(|shelf| &shelf.apps).filter_map(|app| app.icon.as_ref()))
            .chain(store.detail.iter().flat_map(|detail| detail.app.icon.iter().chain(&detail.screenshots)))
            .collect();
        self.icons.retain(|path, _| shown.contains(path));
    }

    pub fn image_for(&self, path: &Path) -> Option<&image::Handle> {
        self.icons.get(path)
    }

    pub fn setup_passed(&self) -> bool {
        self.setup.steps.iter().filter(|s| s.blocking).all(|s| s.status == StepState::Pass)
    }

    fn change_settings(&mut self, change: impl FnOnce(&mut oe_core::settings::Settings) + Send + 'static) -> Task<Message> {
        perform(&self.core, move |core| async move { core.settings_set(change).await }, Message::Settings)
    }

    fn upsert_job(&mut self, job: InstallJob) {
        if job.error.as_deref() == Some(CANCELLED) {
            self.store.jobs.retain(|known| known.id != job.id);
            return;
        }
        match self.store.jobs.iter_mut().find(|known| known.id == job.id) {
            Some(known) => *known = job,
            None => self.store.jobs.insert(0, job),
        }
    }

    fn on_core_event(&mut self, event: CoreEvent) -> Task<Message> {
        match event {
            CoreEvent::Device(device) => self.set_device(device),
            CoreEvent::SetupStep(status) => {
                if let Some(step) = self.setup.steps.iter_mut().find(|s| s.id == status.id) {
                    *step = status;
                }
                Task::none()
            }
            CoreEvent::Called(app) => {
                if app.is_some() {
                    self.wanted = app;
                    // What went wrong before is no reason not to start now.
                    self.device.error = None;
                }
                let shown = self.come_forward();
                let opened = self.open_wanted();
                Task::batch([shown, opened])
            }
            CoreEvent::Acceleration(state) => {
                self.acceleration = Some(state);
                Task::none()
            }
            CoreEvent::Log(_, line) => {
                if !self.ready {
                    self.setup.log.push(line);
                    let excess = self.setup.log.len().saturating_sub(400);
                    self.setup.log.drain(..excess);
                }
                Task::none()
            }
            CoreEvent::FrameReady => {
                if let Some(frame) = self.core.take_frame() {
                    self.drawn += 1;
                    self.frame = Some(Picture::of(frame));
                }
                Task::none()
            }
            CoreEvent::Frame(png) => {
                let size = png_size(&png);
                if let Some((width, height)) = size {
                    self.frame = Some(Picture::screenshot(png, width, height));
                }
                Task::none()
            }
            CoreEvent::StoreJob(job) => {
                self.upsert_job(job);
                Task::none()
            }
            CoreEvent::StoreInstalled(package) => {
                if !self.store.installed.contains(&package) {
                    self.store.installed.push(package);
                }
                perform(&self.core, |core| async move { core.list_apps().await }, Message::Apps)
            }
            CoreEvent::AppsChanged => perform(&self.core, |core| async move { core.list_apps().await }, Message::Apps),
            CoreEvent::PicturesArrived => {
                if self.workspace == Workspace::Store && self.store.source == SourceId::Fdroid { self.search() } else { Task::none() }
            }
            CoreEvent::StoreIndexUpdated(state) => {
                self.store.state = state;
                if self.workspace == Workspace::Store { self.search() } else { Task::none() }
            }
            CoreEvent::Update(state) => {
                self.update = state;
                Task::none()
            }
            CoreEvent::SetupProgress(progress) => {
                let ended = progress.is_none() && self.setup.progress.is_some();
                self.setup.progress = progress;
                // What is left of the step takes a minute or two and has no bar of its own.
                if let Some(step) = self.setup.steps.iter_mut().find(|step| ended && step.status == StepState::Running) {
                    step.detail = "Everything is downloaded. Unpacking it and putting it together takes a minute or two.".into();
                }
                Task::none()
            }
            CoreEvent::LicensesNeeded(open) => {
                // Not the question of a setup that was given up as it asked.
                if self.setup.running {
                    self.setup.licenses = open;
                }
                Task::none()
            }
            CoreEvent::MoveProgress(percent) => {
                self.settings.moving = self.settings.moving.map(|_| percent);
                Task::none()
            }
            CoreEvent::Gamepad(true) => {
                self.say("Gamepad connected. Games that know gamepads can use it, and Key mapping can put its buttons on the screen.", 7)
            }
            CoreEvent::Gamepad(false) => self.say("The gamepad is gone.", 4),
            CoreEvent::PadButton(code) => {
                self.mapping_button(code);
                Task::none()
            }
            CoreEvent::MacroPlaying(id) => self.on_mapping(MapMessage::Playing(id)),
        }
    }

    /// Windows' own title bar and edge in the strip's colour, so the window's top reads as one
    /// band, the way Graphite's page begins.
    fn tint_frame(&self) {
        #[cfg(windows)]
        if let Some(hwnd) = self.parent {
            let t = self.tokens;
            let windows_colour = |color: iced::Color| {
                let [r, g, b, _] = color.into_rgba8();
                oe_win::window::colorref(r, g, b)
            };
            oe_win::window::tint_frame(oe_win::Hwnd(hwnd), windows_colour(t.raised), windows_colour(t.text_dim), windows_colour(t.border_subtle), t.dark);
        }
    }

    /// A key that is not the key map's. `text` is what it types, with Shift, Caps Lock and AltGr.
    fn on_key(&mut self, key: keyboard::Key, modifiers: keyboard::Modifiers, text: Option<&str>, repeat: bool) -> Task<Message> {
        use keyboard::key::Named;
        let types = text.filter(|text| !text.is_empty() && !text.contains(char::is_control));
        let into_android = self.visible() && self.core.has_native_input();
        // AltGr comes as Ctrl and Alt together.
        let alone = modifiers.control() == modifiers.alt() && !modifiers.logo();
        match key.as_ref() {
            keyboard::Key::Named(Named::Enter) if self.asking_to_close => {
                self.update(Message::CloseWith { stop: true, always: self.close_always })
            }
            keyboard::Key::Named(named @ (Named::Enter | Named::ArrowDown | Named::ArrowUp)) if !self.ready => self.setup_key(named, modifiers.alt()),
            keyboard::Key::Named(Named::Escape) => {
                if self.asking_to_close {
                    self.asking_to_close = false;
                    return Task::none();
                }
                if self.workspace == Workspace::Apps && self.apps_ui.open.is_some() {
                    return self.update(Message::AppMenu(None));
                }
                if !self.ready && self.setup.picking.is_some() && self.setup.back_to.is_some() {
                    return self.update(Message::SetupBack);
                }
                if self.theater {
                    return self.update(Message::ToggleTheater);
                }
                if self.profile_menu {
                    self.profile_menu = false;
                    return Task::none();
                }
                if self.show_account {
                    return self.update(Message::ToggleAccount);
                }
                if self.apps_ui.open.is_some() {
                    return self.update(Message::AppMenu(None));
                }
                Task::none()
            }
            keyboard::Key::Named(Named::ArrowLeft) if modifiers.alt() && !modifiers.control() => self.update(Message::Press("KEYCODE_BACK")),
            keyboard::Key::Named(Named::F11) if self.ready && !repeat && self.workspace == Workspace::Device => self.update(Message::ToggleTheater),
            _ if into_android && alone => {
                let name = match key.as_ref() {
                    keyboard::Key::Named(Named::Enter) => Some("Enter"),
                    keyboard::Key::Named(Named::Backspace) => Some("Backspace"),
                    keyboard::Key::Named(Named::Delete) => Some("Delete"),
                    keyboard::Key::Named(Named::Tab) => Some("Tab"),
                    keyboard::Key::Named(Named::ArrowLeft) => Some("ArrowLeft"),
                    keyboard::Key::Named(Named::ArrowRight) => Some("ArrowRight"),
                    keyboard::Key::Named(Named::ArrowUp) => Some("ArrowUp"),
                    keyboard::Key::Named(Named::ArrowDown) => Some("ArrowDown"),
                    keyboard::Key::Named(Named::Home) => Some("Home"),
                    keyboard::Key::Named(Named::End) => Some("End"),
                    keyboard::Key::Named(Named::PageUp) => Some("PageUp"),
                    keyboard::Key::Named(Named::PageDown) => Some("PageDown"),
                    _ => None,
                };
                match (name, types) {
                    (Some(name), _) if !modifiers.control() => self.core.key_name(name),
                    (None, Some(text)) => self.core.type_text(text),
                    _ => {}
                }
                Task::none()
            }
            // What a text field does with Ctrl, and Android's own names for it.
            keyboard::Key::Character(c) if into_android && modifiers.control() && !modifiers.alt() => {
                let keycode = match c {
                    "c" | "C" => "KEYCODE_COPY",
                    "x" | "X" => "KEYCODE_CUT",
                    "v" | "V" => "KEYCODE_PASTE",
                    "a" | "A" => "KEYCODE_CTRL_LEFT KEYCODE_A",
                    "z" | "Z" => "KEYCODE_CTRL_LEFT KEYCODE_Z",
                    _ => return Task::none(),
                };
                self.core.button(keycode);
                Task::none()
            }
            keyboard::Key::Character(c) if modifiers.alt() && !modifiers.control() && self.ready => match c {
                "1" => self.select(Workspace::Device),
                "2" => self.select(Workspace::Apps),
                "3" => self.select(Workspace::Store),
                "4" => self.select(Workspace::Settings),
                "a" | "A" => self.update(Message::ToggleAccount),
                "h" | "H" if self.device.phase == EmuPhase::Running => self.update(Message::Press("KEYCODE_HOME")),
                "r" | "R" if self.device.phase == EmuPhase::Running => self.update(Message::Press("KEYCODE_APP_SWITCH")),
                "p" | "P" if self.device.phase == EmuPhase::Running => self.update(Message::Screenshot),
                "s" | "S" if !self.device.busy => {
                    self.update(if self.device.phase == EmuPhase::Running { Message::DeviceStop } else { Message::DeviceStart })
                }
                "s" | "S" if self.device.phase == EmuPhase::Starting => self.update(Message::DeviceStop),
                _ => Task::none(),
            },
            _ => Task::none(),
        }
    }

    /// The keys of the pages before the app itself: each has one thing to do next.
    fn setup_key(&mut self, key: keyboard::key::Named, alt: bool) -> Task<Message> {
        use keyboard::key::Named;
        if let Some(picked) = self.setup.picking {
            let at = ProfileId::ALL.iter().position(|profile| *profile == picked).unwrap_or(0);
            let next = match key {
                Named::ArrowDown => (at + 1).min(ProfileId::ALL.len() - 1),
                Named::ArrowUp => at.saturating_sub(1),
                _ => return self.update(Message::ConfirmAndroid),
            };
            return self.update(Message::PickAndroid(ProfileId::ALL[next]));
        }
        if key != Named::Enter {
            return Task::none();
        }
        if !self.setup.licenses.is_empty() {
            // Nobody agrees to these by pressing Enter once too often.
            return if alt { self.update(Message::AgreeToLicenses) } else { Task::none() };
        }
        if self.setup.finished && !self.setup.running && !self.setup_passed() {
            return self.update(Message::SetupRetry);
        }
        Task::none()
    }

    /// Whether a point of the pane is on the picture of Android's screen.
    fn on_screen(&self, point: Point) -> bool {
        let (Some(picture), Some(pane)) = (self.frame.as_ref(), self.pane) else { return false };
        fitted(pane.width, pane.height, picture.width as f32, picture.height as f32).contains(point)
    }

    /// Where a point of the pane is on the picture, in its pixels.
    fn to_picture(&self, point: Point) -> Option<(i32, i32)> {
        let (picture, pane) = (self.frame.as_ref()?, self.pane?);
        let (width, height) = (picture.width as f32, picture.height as f32);
        let fit = fitted(pane.width, pane.height, width, height);
        let x = ((point.x - fit.x) / fit.width * width).clamp(0.0, width - 1.0) as i32;
        let y = ((point.y - fit.y) / fit.height * height).clamp(0.0, height - 1.0) as i32;
        Some((x, y))
    }

    /// The pointer as a finger on Android's own display, sent as it happens.
    /// False when there is no picture to point at.
    fn send_pointer(&self, point: Point, pressed: bool) -> bool {
        let Some((x, y)) = self.to_picture(point) else { return false };
        self.core.pointer(x, y, pressed);
        true
    }

    /// A press and release on the mirrored screen: a tap if it barely moved, a swipe otherwise.
    fn on_pointer_up(&mut self) -> Task<Message> {
        let (Some((start, at)), Some(end), Some((width, height)), Some(pane)) =
            (self.pressed.take(), self.pointer, self.frame.as_ref().map(|picture| (picture.width, picture.height)), self.pane)
        else {
            return Task::none();
        };
        let fit = fitted(pane.width, pane.height, width as f32, height as f32);
        let to_guest = |p: Point| ((p.x - fit.x) / fit.width * width as f32, (p.y - fit.y) / fit.height * height as f32);
        let ((x1, y1), (x2, y2)) = (to_guest(start), to_guest(end));
        let moved = (end.x - start.x).hypot(end.y - start.y);
        let held = at.elapsed().as_millis().clamp(60, 1500) as f64;
        if moved < 12.0 {
            perform(&self.core, move |core| async move { core.tap(f64::from(x1), f64::from(y1)).await }, |_| Message::Tick)
        } else {
            perform(&self.core, move |core| async move { core.swipe(f64::from(x1), f64::from(y1), f64::from(x2), f64::from(y2), held).await }, |_| {
                Message::Tick
            })
        }
    }

    /// The installed apps whose name, or whose package's, has these letters in it.
    pub fn apps_found(&self, wanted: &str) -> impl Iterator<Item = &InstalledApp> {
        let wanted = wanted.to_owned();
        self.apps.iter().filter(move |app| app.label.to_lowercase().contains(&wanted) || app.package_name.to_lowercase().contains(&wanted))
    }

    pub fn job_for(&self, source: SourceId, package: &str) -> Option<&InstallJob> {
        self.store.jobs.iter().find(|job| job.source == source && job.package_name == package)
    }

    /// Whether a file on this PC is known to be installed: what it holds is known once it has been.
    pub fn is_file_installed(&self, file: &str) -> bool {
        self.job_for(SourceId::Local, file).and_then(|job| job.resolved_package.as_deref()).is_some_and(|package| self.is_installed(package))
    }

    pub fn is_installed(&self, package: &str) -> bool {
        self.store.installed.iter().any(|p| p == package) || self.apps.iter().any(|app| app.package_name == package)
    }

    pub fn update_phase(&self) -> UpdatePhase {
        self.update.phase
    }
}

/// The name key maps have for a button of the mouse. The left one is a finger, not a key.
fn mouse_key(button: iced::mouse::Button) -> Option<&'static str> {
    use iced::mouse::Button;
    match button {
        Button::Right => Some("MouseRight"),
        Button::Middle => Some("MouseMiddle"),
        Button::Back => Some("MouseBack"),
        Button::Forward => Some("MouseForward"),
        _ => None,
    }
}

/// The largest rectangle of the image's shape inside the pane, centred: where the mirror draws.
///
/// Android's display is the pane's shape, but in whole even pixels, so it is a hair off: fitted,
/// it would leave a line of the pane's black along one edge. When the line would be that thin it
/// covers the pane instead, losing as little of Android off the other edge, where nobody can see
/// it. Anything thicker is a different shape, and is fitted.
pub fn fitted(pane_width: f32, pane_height: f32, width: f32, height: f32) -> Rectangle {
    const SLIVER: f32 = 2.0;
    let (fit, cover) = ((pane_width / width).min(pane_height / height), (pane_width / width).max(pane_height / height));
    let scale = if pane_width - width * fit <= SLIVER && pane_height - height * fit <= SLIVER { cover } else { fit };
    let (w, h) = (width * scale, height * scale);
    Rectangle { x: (pane_width - w) / 2.0, y: (pane_height - h) / 2.0, width: w, height: h }
}

/// A PNG's dimensions, from its header.
fn png_size(png: &[u8]) -> Option<(u32, u32)> {
    if png.len() < 24 || &png[1..4] != b"PNG" {
        return None;
    }
    let width = u32::from_be_bytes(png[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(png[20..24].try_into().ok()?);
    (width > 0 && height > 0).then_some((width, height))
}

/// Runs `work` against the core and turns its answer into a message.
pub fn perform<T, F>(core: &Arc<Core>, work: impl FnOnce(Arc<Core>) -> F, to_message: impl Fn(T) -> Message + Send + 'static) -> Task<Message>
where
    F: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    Task::perform(work(core.clone()), to_message)
}

/// The core's events, for as long as the window is open.
fn core_events() -> impl iced::futures::Stream<Item = Message> {
    iced::stream::channel(256, async |mut output| {
        let receiver = EVENTS.lock().unwrap_or_else(|p| p.into_inner()).take();
        let Some(mut receiver) = receiver else { return };
        while let Some(event) = receiver.recv().await {
            if output.send(Message::Core(event)).await.is_err() {
                return;
            }
        }
    })
}
