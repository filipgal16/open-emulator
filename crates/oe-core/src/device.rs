//! The device as the UI shows it: which Android version, and whether it is running.

use std::path::PathBuf;

use oe_engine::profiles::ProfileId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EmuPhase {
    #[default]
    Unknown,
    Stopped,
    Starting,
    Running,
    Stopping,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceState {
    pub profile: ProfileId,
    pub phase: EmuPhase,
    pub avd: Option<String>,
    /// e.g. "11".
    pub android_version: Option<String>,
    pub api: Option<u32>,
    pub boot_completed: bool,
    /// Whether this profile's AVD has been prepared, and so can boot from a snapshot.
    pub provisioned: bool,
    pub snapshot: bool,
    /// Whether it is on our own machine, which has no window, not on Google's emulator.
    pub own_machine: bool,
    /// Set while Android runs from a drive with hardly any room left: this many bytes.
    pub low_room: Option<u64>,
    /// True while a start, stop or prepare is in flight: the UI disables its buttons on this.
    pub busy: bool,
    /// Set when the last action failed, so the UI can say what went wrong.
    pub error: Option<String>,
}

impl Default for DeviceState {
    fn default() -> Self {
        DeviceState {
            profile: ProfileId::Openemu,
            phase: EmuPhase::Unknown,
            avd: None,
            android_version: None,
            api: None,
            boot_completed: false,
            provisioned: false,
            snapshot: false,
            own_machine: false,
            low_room: None,
            busy: false,
            error: None,
        }
    }
}

/// How the message about an Android that ended without being asked to begins.
pub const CLOSED: &str = "Android closed by itself: ";

/// What went wrong with a start, for somebody who has never heard of any of its parts: what it
/// means, and what to do about it. The log has the engine's own words.
pub fn explain(error: &str) -> String {
    let lower = error.to_lowercase();
    let says = |words: &[&str]| words.iter().any(|word| lower.contains(word));
    let plain = if says(&["system image is not downloaded", "emulator not installed"]) {
        "This Android version is not all on this PC. Pick it again under Android at the top, and the rest is downloaded."
    } else if says(&["not enough space", "no space left", "disk is full", "disk full", "os error 112"]) {
        "The drive that Android is on is full. Make some room on it, or move Android to another drive in Settings."
    } else if says(&["paging file", "os error 1455", "out of memory", "not enough memory", "insufficient system resources", "os error 1450", "os error 8)"]) {
        "This PC has not enough free memory for Android now. Close some programs, or give Android less memory in Settings."
    } else if says(&["did not finish booting", "no adb device appeared"]) {
        "Android did not come up in time. Try again; if it happens every time, restart this PC, or choose Restart Android."
    } else if says(&["is already running but does not answer"]) {
        "Android is running already, but it does not answer. Stop it, then start it again."
    } else if says(&["refused to boot"]) {
        "Android would not start. Restart this PC and try again."
    } else {
        let why = error.split_once("the emulator closed before ").map(|(_, rest)| rest.split_once(": ").map_or("", |(_, why)| why).trim_end_matches('.'));
        return match why {
            Some("") => "Android closed while it was starting. Try again, or choose Restart Android if it happens every time.".to_owned(),
            Some(why) => format!("Android closed while it was starting: {why}. Try again, or choose Restart Android if it happens every time."),
            None => error.to_owned(),
        };
    };
    plain.to_owned()
}

/// What a status report said. A line that is absent leaves its field unknown rather than
/// reporting "not provisioned" for a guest that was merely quiet; that would send someone through
/// a re-provision they did not need.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StatusReport {
    pub avd: Option<String>,
    pub phase: Option<EmuPhase>,
    pub android_version: Option<String>,
    pub api: Option<u32>,
    pub boot_completed: bool,
    pub snapshot: Option<bool>,
    pub own_machine: bool,
    /// Why it is not running any more, if it ended by itself.
    pub ended: Option<String>,
    pub provisioned: bool,
}

/// Reads the engine's `key=value` status lines. The first occurrence of a key wins.
pub fn parse_status(lines: &[String]) -> StatusReport {
    let mut fields: Vec<(&str, &str)> = Vec::new();
    for line in lines {
        let line = line.trim();
        if let Some(eq) = line.find('=').filter(|&eq| eq > 0) {
            let key = &line[..eq];
            if !fields.iter().any(|(known, _)| *known == key) {
                fields.push((key, line[eq + 1..].trim()));
            }
        }
    }
    let get = |key: &str| fields.iter().find(|(known, _)| *known == key).map(|(_, value)| *value);
    let mut report = StatusReport {
        avd: get("avd").filter(|avd| !avd.is_empty()).map(str::to_owned),
        phase: match get("emulator") {
            Some("running") => Some(EmuPhase::Running),
            Some("stopped") => Some(EmuPhase::Stopped),
            _ => None,
        },
        boot_completed: get("boot_completed") == Some("1"),
        snapshot: get("snapshot").filter(|s| !s.is_empty()).map(|s| s.contains("present=yes")),
        own_machine: get("machine") == Some("own"),
        ended: get("ended").map(str::to_owned),
        provisioned: get("provisioned_at").is_some(),
        ..StatusReport::default()
    };
    if let Some(android) = get("android").filter(|a| !a.is_empty()) {
        let mut parts = android.split_whitespace();
        if let Some(version) = parts.next().filter(|v| *v != "unknown") {
            report.android_version = Some(version.to_owned());
        }
        let api = parts.next().unwrap_or("").replacen("api=", "", 1);
        let digits: String = api.chars().take_while(char::is_ascii_digit).collect();
        report.api = digits.parse().ok();
    }
    report
}

impl DeviceState {
    /// This state with what a status report knows laid over it.
    pub fn with_report(mut self, report: &StatusReport) -> DeviceState {
        if let Some(avd) = &report.avd {
            self.avd = Some(avd.clone());
        }
        if let Some(phase) = report.phase {
            self.phase = phase;
        }
        if let Some(version) = &report.android_version {
            self.android_version = Some(version.clone());
        }
        if let Some(api) = report.api {
            self.api = Some(api);
        }
        if let Some(snapshot) = report.snapshot {
            self.snapshot = snapshot;
        }
        self.boot_completed = report.boot_completed;
        self.provisioned = report.provisioned;
        self.own_machine = report.own_machine;
        self
    }
}

/// Which Android version the user chose, kept in `device.json` as the Electron app kept it.
pub struct DevicePrefsStore {
    file: PathBuf,
    /// The version in use, which a version being [tried out](Self::try_out) already is.
    profile: std::sync::Mutex<ProfileId>,
    /// The version `device.json` names: one was picked, on this launch or an earlier one. Until
    /// then the one in use is only the fallback, and first-run setup asks before downloading.
    saved: std::sync::Mutex<Option<ProfileId>>,
}

impl DevicePrefsStore {
    pub fn new(file: impl Into<PathBuf>, fallback: ProfileId) -> DevicePrefsStore {
        let file = file.into();
        let stored = std::fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .and_then(|raw| raw.get("profile").and_then(|p| p.as_str()).and_then(ProfileId::parse));
        DevicePrefsStore {
            file,
            profile: std::sync::Mutex::new(stored.unwrap_or(fallback)),
            saved: std::sync::Mutex::new(stored),
        }
    }

    pub fn get(&self) -> ProfileId {
        *self.profile.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The version picked and saved, the one the next launch opens with. `None` before anyone has
    /// picked one.
    pub fn saved(&self) -> Option<ProfileId> {
        *self.saved.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Uses a version without saving it as the choice yet: until [`Self::keep`], the next launch
    /// opens with the one before it.
    pub fn try_out(&self, profile: ProfileId) {
        *self.profile.lock().unwrap_or_else(|p| p.into_inner()) = profile;
    }

    /// The version in use is the choice from now on.
    pub fn keep(&self) {
        if self.saved() != Some(self.get()) {
            self.set(self.get());
        }
    }

    pub fn set(&self, profile: ProfileId) -> ProfileId {
        self.try_out(profile);
        *self.saved.lock().unwrap_or_else(|p| p.into_inner()) = Some(profile);
        if let Some(dir) = self.file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = self.file.with_extension("json.tmp");
        if std::fs::write(&tmp, format!("{{\"profile\":\"{}\"}}", profile.id())).is_ok() {
            let _ = std::fs::rename(&tmp, &self.file);
        }
        profile
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_failed_start_is_explained_and_an_unknown_reason_is_passed_on() {
        assert!(super::explain("the open-emulator (Android 11) system image is not downloaded yet").contains("downloaded"));
        assert!(super::explain("could not build it: There is not enough space on the disk. (os error 112)").contains("drive"));
        assert_eq!(
            super::explain("the emulator closed before Android started: this PC's graphics card has no driver"),
            "Android closed while it was starting: this PC's graphics card has no driver. Try again, or choose Restart Android if it happens every time."
        );
        assert!(super::explain("the emulator closed before Android started").starts_with("Android closed while it was starting. "));
        assert_eq!(super::explain("something else"), "something else");
    }

    use super::*;

    fn lines(text: &[&str]) -> Vec<String> {
        text.iter().map(|s| (*s).to_owned()).collect()
    }

    /// Copied from what the engine emits: the seam between the engine and the UI.
    #[test]
    fn a_fully_running_guest_is_read_correctly() {
        let report = parse_status(&lines(&[
            "avd=OpenEmulator_API30_fast",
            "emulator=running",
            "pid=4242",
            "adb_device=emulator-5554",
            "boot_completed=1",
            "android=11 api=30",
            "snapshot=default_boot present=yes",
            "provisioned_at=2026-08-24T10:00:00.000Z",
        ]));
        let state = DeviceState::default().with_report(&report);
        assert_eq!(state.avd.as_deref(), Some("OpenEmulator_API30_fast"));
        assert_eq!(state.phase, EmuPhase::Running);
        assert!(state.boot_completed && state.snapshot && state.provisioned && !state.own_machine);
        assert!(parse_status(&lines(&["avd=A_own", "machine=own"])).own_machine);
        assert_eq!((state.android_version.as_deref(), state.api), (Some("11"), Some(30)));
    }

    #[test]
    fn a_stopped_guest_reports_stopped_and_a_quiet_one_leaves_fields_unknown() {
        let stopped = parse_status(&lines(&["avd=A", "emulator=stopped", "adb_device=none", "snapshot=default_boot present=no"]));
        assert_eq!((stopped.phase, stopped.snapshot, stopped.provisioned), (Some(EmuPhase::Stopped), Some(false), false));
        let quiet = parse_status(&lines(&["avd=A", "emulator=stopped"]));
        assert_eq!((quiet.android_version, quiet.api), (None, None));
        let unknown = parse_status(&lines(&["android=unknown api=unknown"]));
        assert_eq!((unknown.android_version, unknown.api), (None, None));
    }

    #[test]
    fn the_chosen_profile_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("device.json");
        assert_eq!(DevicePrefsStore::new(&file, ProfileId::Openemu).get(), ProfileId::Openemu);
        DevicePrefsStore::new(&file, ProfileId::Openemu).set(ProfileId::OpenemuCompat);
        assert_eq!(DevicePrefsStore::new(&file, ProfileId::Openemu).get(), ProfileId::OpenemuCompat);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), r#"{"profile":"openemu-compat"}"#);
    }

    #[test]
    fn a_version_counts_as_chosen_only_once_one_is_saved() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("device.json");
        let first = DevicePrefsStore::new(&file, ProfileId::Openemu);
        assert_eq!(first.saved(), None, "the fallback is not a choice");
        first.set(ProfileId::Play);
        assert_eq!(first.saved(), Some(ProfileId::Play));
        assert_eq!(DevicePrefsStore::new(&file, ProfileId::Openemu).saved(), Some(ProfileId::Play), "and it is remembered");

        std::fs::write(&file, r#"{"profile":"gone"}"#).unwrap();
        assert_eq!(DevicePrefsStore::new(&file, ProfileId::Openemu).saved(), None, "a version this app no longer has is asked again");
    }

    /// Switching to a version that could not be downloaded, then closing the app, used to leave
    /// people with an app that opened on that failure every time.
    #[test]
    fn a_version_being_tried_out_is_the_next_launchs_only_once_it_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("device.json");
        let next_launch = || DevicePrefsStore::new(&file, ProfileId::Openemu).saved();
        let prefs = DevicePrefsStore::new(&file, ProfileId::Openemu);
        prefs.set(ProfileId::Full);
        prefs.try_out(ProfileId::Play);
        assert_eq!((prefs.get(), prefs.saved()), (ProfileId::Play, Some(ProfileId::Full)));
        assert_eq!(next_launch(), Some(ProfileId::Full));
        prefs.keep();
        assert_eq!(next_launch(), Some(ProfileId::Play));
    }
}
