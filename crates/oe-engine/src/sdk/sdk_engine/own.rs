//! The engine with our own machine, `open-vmm`, in place of Google's emulator.
//!
//! What differs is how it is started, found and stopped, and that it has no snapshots yet. The Android image, the
//! ROM we build from it, adb, and all that goes through adb are the same. The disks are not: a phone from one
//! machine cannot go on in the other. So ours keeps its phones in folders of their own, named like Google's with
//! [`SUFFIX`] behind.

use super::*;
use crate::process::spawn_detached_to_file;
use crate::sdk::avd_config::square_panel;
use crate::sdk::open_vmm::{self, PROGRAM};

const SUFFIX: &str = "_own";
/// The Androids that our machine can run.
const VERSIONS: &[u32] = &[30, 34];
/// How many GB a new phone has for apps and files. It takes as much of the disk as is used.
const ROOM_GB: u32 = 8;

/// Whether this is the name of a phone on our own machine.
pub(super) fn is_ours(avd_name: &str) -> bool {
    avd_name.ends_with(SUFFIX)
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

    /// Has Android show the PC's time, unless somebody has chosen a time zone in Android itself. Phones learn it
    /// from the phone network, which our machine does not have.
    pub(super) async fn set_time_zone(&self, serial: &str) {
        let Some(zone) = time_zone() else { return };
        let command = format!("[ \"$(settings get global auto_time_zone)\" = 0 ] || cmd alarm set-timezone {zone}");
        let set = self.adb().shell(serial, &command, Arc::new(|_, _| {}), Duration::from_secs(20)).await;
        if !set.is_ok_and(|set| set.success()) {
            self.log(&format!("Android could not be told the time zone, {zone}"));
        }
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
        let command = Command {
            image: image.parent().unwrap_or(Path::new("")),
            folder: &folder,
            graphics: &self.layout().sdk_root.join("emulator"),
            name: &self.machine_name(avd_name),
            adb_port,
            adb_key: adb_key.as_deref(),
            device: &self.device()?,
            tuning,
        };
        self.log(&format!("starting our own machine ({} cores, {} MB, adb on port {adb_port})", tuning.cores, tuning.ram_mb));
        self.state_dir(avd_name)?;
        let output = std::fs::File::create(self.machine_log(avd_name))?;
        Ok(Launch {
            began: Instant::now(),
            process: spawn_detached_to_file(program, RunOptions::args(command.arguments()), output)?,
            restoring: false,
            provisioning_due: (!is_ready).then_some("provisioning: this phone has not been prepared for this Android yet"),
            said: Arc::default(),
        })
    }

    /// The last thing that our machine said for itself: why it ended.
    pub(super) fn last_words(&self, avd_name: &str) -> Option<String> {
        let log = std::fs::read(self.machine_log(avd_name)).ok()?;
        String::from_utf8_lossy(&log).lines().rev().find_map(|line| line.strip_prefix("open-vmm: ").filter(|words| !words.starts_with("the rest of the serial")).map(str::to_owned))
    }

    /// Shuts Android down and waits for the machine to end, for as long as `grace`. Then pulls the plug.
    pub(super) async fn stop_own(&self, avd_name: &str, on_log: LogHandler, grace: Duration) {
        let name = self.machine_name(avd_name);
        let Some(machine) = open_vmm::find(&name).await else {
            // Not there, or it hangs. One that this app has started can still be ended.
            self.kill_child();
            return;
        };
        if let Some(serial) = machine.serial() {
            if self.adb().is_device(&serial).await {
                let _ = self.adb().shell(&serial, "reboot -p", on_log, Duration::from_secs(10)).await;
                if wait_for_machine_exit(machine.pid, grace).await {
                    return;
                }
                self.log(&format!("Android has not shut down after {}s; ending it", grace.as_secs()));
            }
        }
        open_vmm::end(&name).await;
        if !wait_for_machine_exit(machine.pid, Duration::from_secs(5)).await && !end_process(machine.pid) {
            self.log(&format!("could not end the process {}", machine.pid));
        }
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
        };
        let arguments: Vec<String> = command.arguments().into_iter().map(|argument| argument.into_string().unwrap()).collect();
        let value = |option: &str| arguments.iter().position(|argument| argument == option).map(|at| arguments[at + 1].as_str());
        assert_eq!(value("--android"), Some("C:/a b/image"));
        assert_eq!((value("--processors"), value("--memory"), value("--adb-port")), (Some("6"), Some("4096"), Some("5557")));
        assert_eq!(value("--adb-key"), Some("C:/me/adbkey.pub"));
        assert_eq!((value("--pictures"), value("--control")), (Some("open-emulator-1"), Some("open-emulator-1")));
        assert!(["--sound", "--clipboard"].iter().all(|option| arguments.iter().any(|argument| argument == option)));
        // Square, so that Android can take the window's shape.
        assert_eq!((value("--screen"), value("--density")), (Some("1280x1280"), Some("427")));
    }

    #[test]
    fn the_reason_for_an_end_is_the_last_thing_it_said() {
        let dir = tempfile::tempdir().unwrap();
        let engine = engine(dir.path(), true);
        assert_eq!(engine.last_words("A_own"), None);
        engine.state_dir("A_own").unwrap();
        std::fs::write(engine.machine_log("A_own"), b"[ 0.1] \xFF Linux\r\nopen-vmm: first\nopen-vmm: the disk is full\r\n[ 0.2] end\n").unwrap();
        assert_eq!(engine.last_words("A_own").as_deref(), Some("the disk is full"));
    }
}
