//! The engine with our own machine, `open-vmm`, in place of Google's emulator.
//!
//! What differs is how it is started, found, saved and stopped. The Android image, the ROM we build from it, adb,
//! and all that goes through adb are the same. The disks are not: a phone from one machine cannot go on in the
//! other. So ours keeps its phones in folders of their own, named like Google's with [`SUFFIX`] behind.
//!
//! Our machine itself sees to it that what was saved is used only once, and only if nothing has changed that it was
//! made of: the ROM, the hardware, the graphics, or the machine.

use super::*;
use crate::process::spawn_detached_to_file;
use crate::sdk::avd_config::square_panel;
use crate::sdk::open_vmm::{self, PROGRAM};

const SUFFIX: &str = "_own";
/// The Androids that our machine can run.
const VERSIONS: &[u32] = &[30, 34];
/// How many GB a new phone has for apps and files. It takes as much of the disk as is used.
const ROOM_GB: u32 = 8;
/// How long a machine that was saved is given to say whether it goes on. It takes about a second. After this it counts
/// as one that does, and gets [`RESTORE_WAIT`] for the rest.
const ANSWER_WAIT: Duration = Duration::from_secs(30);
/// How long a machine is given to save itself. It takes two seconds, or as long as a slow disk needs for a few GB. If
/// it hangs, it gives up by itself long before this.
const SAVE_WAIT: Duration = Duration::from_secs(300);
/// How long the program of a machine takes to end, once the machine has.
const END_WAIT: Duration = Duration::from_secs(5);

/// Whether this is the name of a phone on our own machine.
pub(super) fn is_ours(avd_name: &str) -> bool {
    avd_name.ends_with(SUFFIX)
}

/// The phone of this name on Google's emulator, and the one on our own machine.
pub(super) fn both(avd_name: &str) -> [String; 2] {
    let google = avd_name.trim_end_matches(SUFFIX);
    [google.to_owned(), format!("{google}{SUFFIX}")]
}

/// The command line that starts a phone.
struct Command<'a> {
    image: &'a Path,
    folder: &'a Path,
    graphics: &'a Path,
    name: &'a str,
    adb_port: u16,
    /// The public half of adb's key, for an Android that asks who is calling.
    adb_key: Option<&'a Path>,
    device: &'a DeviceIdentity,
    tuning: &'a GuestTuning,
    /// To start from the beginning, even if it was saved.
    fresh: bool,
}

impl Command<'_> {
    fn arguments(&self) -> Vec<OsString> {
        let mut arguments: Vec<OsString> = Vec::new();
        let mut add = |option: &str, value: &dyn AsRef<std::ffi::OsStr>| arguments.extend([option.into(), value.as_ref().into()]);
        add("--android", &self.image);
        add("--data", &self.folder);
        add("--room", &ROOM_GB.to_string());
        add("--graphics", &self.graphics);
        add("--pictures", &self.name);
        add("--control", &self.name);
        add("--adb-port", &self.adb_port.to_string());
        if let Some(key) = self.adb_key {
            add("--adb-key", &key);
        }
        add("--processors", &self.tuning.cores.to_string());
        add("--memory", &self.tuning.ram_mb.to_string());
        if let (Some(width), Some(height), Some(density)) = (self.device.lcd_width, self.device.lcd_height, self.device.lcd_density) {
            let panel = square_panel(width, height, density);
            add("--screen", &format!("{0}x{0}", panel.edge));
            add("--density", &panel.density.to_string());
        }
        arguments.extend(["--sound".into(), "--clipboard".into()]);
        arguments.extend(self.fresh.then(|| "--fresh".into()));
        arguments
    }
}

impl SdkEngine {
    /// Has Android remember our machine's Wi-Fi, which is its only way to the internet. Google's image does so in
    /// its own first setup, but not once our settings say that the setup is done, and not after somebody has reset
    /// the network settings. Not every Android lets us be root, and Android 11 does not ask for it.
    pub(super) async fn join_wifi(&self, serial: &str) {
        const JOIN: &str = "cmd wifi list-networks | grep -q AndroidWifi \
            || su 0 cmd wifi connect-network AndroidWifi open || cmd wifi connect-network AndroidWifi open";
        let joined = self.adb().shell(serial, JOIN, Arc::new(|_, _| {}), Duration::from_secs(20)).await;
        if !joined.is_ok_and(|joined| joined.success()) {
            self.log("Android could not be told to use the machine's Wi-Fi");
        }
    }

    /// Has Android show the PC's time zone, unless somebody has chosen one in Android itself. Phones learn it from
    /// the phone network, which our machine does not have.
    pub(super) async fn set_time_zone(&self, serial: &str) {
        let Some(zone) = time_zone() else { return };
        let command = format!("[ \"$(settings get global auto_time_zone)\" = 0 ] || cmd alarm set-timezone {zone}");
        let set = self.adb().shell(serial, &command, Arc::new(|_, _| {}), Duration::from_secs(20)).await;
        if !set.is_ok_and(|set| set.success()) {
            self.log(&format!("Android could not be told the time zone, {zone}"));
        }
    }

    /// Sets Android's clock after it has gone on: for Android no time has passed since it was saved.
    pub(super) async fn set_clock(&self, serial: &str) {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis();
        let command = format!("[ \"$(settings get global auto_time)\" = 0 ] || cmd alarm set-time {now}");
        let set = self.adb().shell(serial, &command, Arc::new(|_, _| {}), Duration::from_secs(20)).await;
        if !set.is_ok_and(|set| set.success()) {
            self.log("Android could not be told the time");
        }
    }

    /// Has an Android catch up that was already running when this app was opened. Maybe the app was closed while it was
    /// just coming back.
    pub(super) async fn catch_up(&self, avd_name: &str, serial: &str) {
        if open_vmm::find(&self.machine_name(avd_name)).await.is_some_and(|machine| machine.is_saved) {
            self.set_clock(serial).await;
        }
    }

    /// Waits for a machine that is just saving itself, because the app was closed meanwhile and opened again. Either it
    /// ends, and the next one goes on from there, or it cannot be saved and is still there.
    pub(super) async fn wait_until_saved(&self, avd_name: &str) {
        let (name, deadline) = (self.machine_name(avd_name), Instant::now() + SAVE_WAIT);
        while Instant::now() < deadline && open_vmm::find(&name).await.is_some_and(|machine| machine.is_saving) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Whether our machine ended for a reason that lies with this PC, and may go on the next time. It throws away by
    /// itself what is damaged or does not fit any more. After a crash nobody knows.
    pub(super) fn can_go_on_later(&self, avd_name: &str) -> bool {
        const GAVE_A_REASON: i32 = 1;
        let ended = self.state().emulator.as_mut().and_then(|machine| machine.try_wait().ok()?);
        is_ours(avd_name) && self.has_snapshot(avd_name) && ended.is_some_and(|status| status.code() == Some(GAVE_A_REASON))
    }

    /// The name of this profile's phone, on the machine where it is running now, else on the one chosen in
    /// Settings. So a change of that setting leaves a running phone where it is.
    pub(super) fn phone_name(&self, profile: &GuestProfile) -> String {
        let (google, ours) = (profile.avd_name.clone(), format!("{}{SUFFIX}", profile.avd_name));
        if !VERSIONS.contains(&profile.api_level) {
            return google;
        }
        let wanted = self.shared.options.own_machine.as_ref().is_some_and(|own| own());
        let elsewhere = if wanted { self.recorded_pid(&google).is_some() } else { open_vmm::is_running(&self.machine_name(&ours)) };
        if wanted != elsewhere { ours } else { google }
    }

    /// Whether the phone of the same profile on the machine that this one is not on is running.
    pub(super) fn other_machine_runs(&self, avd_name: &str) -> bool {
        match avd_name.strip_suffix(SUFFIX) {
            Some(google) => self.recorded_pid(google).is_some(),
            None => open_vmm::is_running(&self.machine_name(&format!("{avd_name}{SUFFIX}"))),
        }
    }

    /// The name that a phone on our own machine listens under.
    pub(super) fn machine_name(&self, avd_name: &str) -> String {
        open_vmm::name_of(&avd_dir(self.layout(), avd_name))
    }

    fn machine_log(&self, avd_name: &str) -> PathBuf {
        avd_state(self.layout(), avd_name).join("open-vmm.log")
    }

    pub(super) async fn launch_own(
        &self,
        profile: &GuestProfile,
        recipe: Option<&RomRecipe>,
        tuning: &GuestTuning,
        cold: bool,
        on_log: LogHandler,
    ) -> Result<Launch> {
        let avd_name = &profile.avd_name;
        let program = std::env::current_exe()?.with_file_name(PROGRAM);
        if !program.exists() {
            fail!("{PROGRAM} is missing beside the app: install the app again");
        }
        let Some(adb_port) = open_vmm::free_adb_port() else {
            fail!("every port where adb looks for a phone is taken: close another emulator first");
        };
        self.forget_deleted_device(avd_name)?;
        let folder = avd_dir(self.layout(), avd_name);
        std::fs::create_dir_all(&folder)?;
        // A phone keeps its data when the ROM changes, and is prepared again.
        let is_ready = self.state().provisioning || self.is_provisioned(profile, recipe).is_some();
        let image = system_image_path(self.layout(), &profile.image_tag, profile.api_level);
        // adb makes its key when it runs for the first time. Android 11 takes it only while the phone is new: without
        // it, one from the Play Store image would never let the app in.
        self.adb().start_server(on_log).await;
        let adb_key = adb_key().filter(|key| key.is_file());
        if adb_key.is_none() {
            self.log("Android may refuse adb: its key was not found");
        }
        let name = self.machine_name(avd_name);
        let was_saved = !cold && self.has_snapshot(avd_name);
        let command = Command {
            image: image.parent().unwrap_or(Path::new("")),
            folder: &folder,
            graphics: &self.layout().sdk_root.join("emulator"),
            name: &name,
            adb_port,
            adb_key: adb_key.as_deref(),
            device: &self.device()?,
            tuning,
            fresh: cold,
        };
        let how = if was_saved { "saved" } else { "new" };
        self.log(&format!("starting our own machine ({how}, {} cores, {} MB, adb on port {adb_port})", tuning.cores, tuning.ram_mb));
        self.state_dir(avd_name)?;
        let output = std::fs::File::create(self.machine_log(avd_name))?;
        let began = Instant::now();
        let mut machine = Unwatched(Some(spawn_detached_to_file(program, RunOptions::args(command.arguments()), output)?));
        let restoring = was_saved && goes_on(&name, machine.0.as_mut().expect("it was just put there")).await;
        let process = machine.0.take().expect("nobody else takes it");
        Ok(Launch {
            began,
            process,
            restoring,
            provisioning_due: (!is_ready).then_some("provisioning: this phone has not been prepared for this Android yet"),
            said: Arc::default(),
        })
    }

    /// The last thing that went wrong with our machine: why it ended.
    pub(super) fn last_words(&self, avd_name: &str) -> Option<String> {
        let log = std::fs::read(self.machine_log(avd_name)).ok()?;
        String::from_utf8_lossy(&log).lines().rev().find_map(|line| line.strip_prefix("open-vmm: ").map(str::to_owned))
    }

    /// Why the last machine is not there any more, unless it ended as it should.
    pub(super) fn why_it_ended(&self, avd_name: &str) -> Option<String> {
        let log = std::fs::read(self.machine_log(avd_name)).ok()?;
        let log = String::from_utf8_lossy(&log);
        let last = log.lines().rev().find(|line| line.starts_with("open-vmm"))?;
        if let Some(why) = last.strip_prefix("open-vmm: ") {
            return Some(why.to_owned());
        }
        // It says so whenever it ends as it should.
        let is_over = ["it is switched off", "it is saved"].iter().any(|end| last.ends_with(end));
        (!is_over).then(|| "its virtual PC crashed".to_owned())
    }

    /// Has the machine save itself. If that does not work, shuts Android down and waits for the machine to end, for as
    /// long as `grace`. Then pulls the plug.
    pub(super) async fn stop_own(&self, avd_name: &str, on_log: LogHandler, grace: Duration) {
        let name = self.machine_name(avd_name);
        let Some(machine) = open_vmm::find(&name).await else {
            // Not there, or it hangs. One that this app has started can still be ended.
            self.kill_child();
            return;
        };
        if let Some(serial) = machine.serial() {
            // One that has only just gone on is well, but adb takes a moment to find it. Ended before that, it could not
            // go on from there again.
            if machine.is_saved && !machine.is_saving {
                self.wait_for_own_serial(avd_name, END_WAIT).await;
            }
            // One that is saving itself already does not answer adb.
            if machine.is_saving || self.adb().is_device(&serial).await {
                if machine.is_saving || machine.can_save && self.is_worth_saving(&serial).await {
                    if let Some(refusal) = open_vmm::save(&name, SAVE_WAIT).await {
                        self.log(&format!("our machine cannot be saved, so Android is shut down: {refusal}"));
                    } else if wait_for_machine_exit(machine.pid, END_WAIT).await {
                        if !self.has_snapshot(avd_name) {
                            self.log(&self.last_words(avd_name).unwrap_or("our machine was not saved".to_owned()));
                        }
                        return;
                    }
                }
                let _ = self.adb().shell(&serial, "reboot -p", on_log, Duration::from_secs(10)).await;
                if wait_for_machine_exit(machine.pid, grace).await {
                    return;
                }
                self.log(&format!("Android has not shut down after {}s; ending it", grace.as_secs()));
            }
        }
        open_vmm::end(&name).await;
        if !wait_for_machine_exit(machine.pid, END_WAIT).await && !end_process(machine.pid) {
            self.log(&format!("could not end the process {}", machine.pid));
        }
    }

    /// Whether Android is well enough to come back to. One that has not finished booting, or hangs, would be no better
    /// the next time. Its disks have to be right by themselves too, in case nobody ever goes on from here.
    async fn is_worth_saving(&self, serial: &str) -> bool {
        if self.adb().booted(serial).await != Some(true) {
            return false;
        }
        let written = self.adb().shell(serial, "sync", crate::no_log(), Duration::from_secs(10)).await;
        written.is_ok_and(|written| written.success())
    }
}

/// The PC's time zone, as Android names it.
fn time_zone() -> Option<String> {
    #[cfg(windows)]
    {
        oe_win::system::time_zone()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// A machine that has just been started. Called off now, it would run on without anybody knowing of it, so it ends
/// with this. What it was to go on from stays for the next time.
struct Unwatched(Option<DetachedProcess>);

impl Drop for Unwatched {
    fn drop(&mut self) {
        if let Some(process) = &mut self.0 {
            let _ = process.child.start_kill();
        }
    }
}

/// Whether a machine that has just been started goes on from where it was saved. It can tell as soon as it has
/// everything together. One that ends before that has failed to.
async fn goes_on(name: &str, process: &mut DetachedProcess) -> bool {
    let deadline = Instant::now() + ANSWER_WAIT;
    while Instant::now() < deadline && matches!(process.child.try_wait(), Ok(None)) {
        if let Some(machine) = open_vmm::find(name).await {
            return machine.is_saved;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    true
}

async fn wait_for_machine_exit(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while is_running(pid) {
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    true
}

fn is_running(pid: u32) -> bool {
    #[cfg(windows)]
    {
        oe_win::process::is_running(pid)
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{Settings, android_root, compat, options_in};
    use super::*;

    fn engine(dir: &Path, own: bool) -> SdkEngine {
        let options = options_in(dir, Settings::default());
        SdkEngine::new(SdkEngineOptions { profile: Some("openemu-compat".into()), own_machine: Some(Arc::new(move || own)), ..options })
    }

    #[test]
    fn a_phone_on_our_machine_has_a_name_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(engine(dir.path(), false).profile().unwrap().avd_name, compat().avd_name);
        let ours = engine(dir.path(), true);
        let name = ours.profile().unwrap().avd_name;
        assert!(is_ours(&name) && !is_ours(&compat().avd_name));
        assert!(name.starts_with(&compat().avd_name));

        // Android 11 too.
        ours.set_profile(Some("play".into()));
        let play = load_profile(&android_root(), "play").unwrap().avd_name;
        assert_eq!(ours.profile().unwrap().avd_name, format!("{play}{SUFFIX}"));
    }

    /// Changing the setting while Android runs must not start a second one, nor lose the first.
    #[cfg(windows)]
    #[test]
    fn a_running_phone_stays_on_its_machine() {
        let dir = tempfile::tempdir().unwrap();
        let chosen = engine(dir.path(), true);
        let ours = chosen.profile().unwrap().avd_name;
        let machine = oe_win::pipe::Listener::new(&chosen.machine_name(&ours)).unwrap();
        let other = engine(dir.path(), false);
        assert_eq!(other.profile().unwrap().avd_name, ours);
        drop(machine);
        assert_eq!(other.profile().unwrap().avd_name, compat().avd_name);
    }

    #[test]
    fn a_phone_is_started_with_what_was_chosen_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path(), true);
        let tuning = GuestTuning { cores: 6, ram_mb: 4096, ..engine.guest_tuning(&compat()) };
        let command = Command {
            image: Path::new("C:/a b/image"),
            folder: Path::new("C:/phone"),
            graphics: Path::new("C:/emulator"),
            name: "open-emulator-1",
            adb_port: 5557,
            adb_key: Some(Path::new("C:/me/adbkey.pub")),
            device: &engine.device().unwrap(),
            tuning: &tuning,
            fresh: true,
        };
        let arguments: Vec<String> = command.arguments().into_iter().map(|argument| argument.into_string().unwrap()).collect();
        let value = |option: &str| arguments.iter().position(|argument| argument == option).map(|at| arguments[at + 1].as_str());
        assert_eq!(value("--android"), Some("C:/a b/image"));
        assert_eq!((value("--processors"), value("--memory"), value("--adb-port")), (Some("6"), Some("4096"), Some("5557")));
        assert_eq!(value("--adb-key"), Some("C:/me/adbkey.pub"));
        assert_eq!((value("--pictures"), value("--control")), (Some("open-emulator-1"), Some("open-emulator-1")));
        assert!(["--sound", "--clipboard", "--fresh"].iter().all(|option| arguments.iter().any(|argument| argument == option)));
        // Square, so that Android can take the window's shape.
        assert_eq!((value("--screen"), value("--density")), (Some("1280x1280"), Some("427")));
    }

    #[test]
    fn the_reason_for_an_end_is_the_last_thing_it_said() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path(), true);
        assert_eq!(engine.last_words("A_own"), None);
        engine.state_dir("A_own").unwrap();
        std::fs::write(engine.machine_log("A_own"), b"[ 0.1] \xFF Linux\r\nopen-vmm: first\nopen-vmm: the disk is full\r\nopen-vmm after 0.2 s: Android has started\n").unwrap();
        assert_eq!(engine.last_words("A_own").as_deref(), Some("the disk is full"));
        let ended = |log: &str| {
            std::fs::write(engine.machine_log("A_own"), log).unwrap();
            engine.why_it_ended("A_own")
        };
        let started = "[ 0.1] Linux\r\nopen-vmm after 0.2 s: Android has started\n";
        assert_eq!(ended(&format!("{started}open-vmm: the disk is full\n[ 9.1] more of Linux\n")).as_deref(), Some("the disk is full"));
        assert_eq!(ended(started).as_deref(), Some("its virtual PC crashed"));
        assert_eq!(ended(&format!("open-vmm: the disk is slow\n{started}open-vmm after 9.0 s: it is switched off\n")), None);
        assert_eq!(ended(&format!("{started}open-vmm after 9.0 s: it is saved\n")), None);
        assert_eq!(ended(""), None);
    }
}
