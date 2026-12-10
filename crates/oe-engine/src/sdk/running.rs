//! Which running emulator is this app's: from the discovery file each emulator writes.
//!
//! While it runs, every emulator keeps a `pid_<pid>.ini` in `%LOCALAPPDATA%\Temp\avd\running`
//! (or under `ANDROID_EMULATOR_HOME`). It holds the AVD's name and folder, the console port
//! (adb's serial is `emulator-<port>`), and the gRPC port and token. Every emulator on the
//! machine writes there, whoever started it: Android Studio's, another copy of this app with
//! another data folder, one left from a test.
//!
//! So the app picks its own by the AVD's folder, which belongs to one data folder, and never
//! takes the first device adb lists. Taking the first device once made a new device's first-boot
//! setup run on the user's other emulator, which was already running, and then shut that emulator
//! down. Its stop command went to the other emulator's serial, so the new device was left running.

use std::path::{Path, PathBuf};

use super::find_process::is_emulator_process;

/// One emulator, as its discovery file describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningEmulator {
    /// From the file's name. The file outlives an emulator that was killed, so a pid that is no
    /// longer an emulator marks the file as stale.
    pub pid: Option<u32>,
    pub avd_name: String,
    pub avd_dir: Option<PathBuf>,
    pub console_port: Option<u16>,
    pub grpc_port: Option<u16>,
    pub grpc_token: Option<String>,
}

impl RunningEmulator {
    /// The name adb lists it under.
    pub fn serial(&self) -> Option<String> {
        self.console_port.map(|port| format!("emulator-{port}"))
    }

    /// True when it runs the AVD kept in `avd_dir`. By the folder, because the same AVD name can
    /// be running from another data folder; only a file too old to name its folder is matched by
    /// the whole name.
    pub fn runs(&self, avd_dir: &Path) -> bool {
        match &self.avd_dir {
            Some(dir) => same_path(dir, avd_dir),
            None => avd_dir.file_stem().and_then(|stem| stem.to_str()) == Some(self.avd_name.as_str()),
        }
    }
}

/// Reads one discovery file. `None` when it does not name an AVD.
pub fn parse_running(file_name: &str, text: &str) -> Option<RunningEmulator> {
    let value = |key: &str| {
        text.lines()
            .find_map(|line| line.trim().strip_prefix(key)?.strip_prefix('=').map(str::trim))
            .filter(|value| !value.is_empty())
    };
    let pid = file_name.strip_prefix("pid_").and_then(|rest| rest.strip_suffix(".ini")).and_then(|pid| pid.parse().ok());
    Some(RunningEmulator {
        pid,
        avd_name: value("avd.name")?.to_owned(),
        avd_dir: value("avd.dir").map(PathBuf::from),
        console_port: value("port.serial").and_then(|port| port.parse().ok()),
        grpc_port: value("grpc.port").and_then(|port| port.parse().ok()),
        grpc_token: value("grpc.token").map(str::to_owned),
    })
}

/// The one running the AVD in `avd_dir`, among `found`, skipping stale files.
pub fn pick(found: Vec<RunningEmulator>, avd_dir: &Path, alive: impl Fn(u32) -> bool) -> Option<RunningEmulator> {
    found.into_iter().find(|emulator| emulator.runs(avd_dir) && emulator.pid.is_none_or(&alive))
}

/// The emulator running the AVD in `avd_dir`, if one is.
pub fn find(avd_dir: &Path, emulator_home: Option<&Path>) -> Option<RunningEmulator> {
    pick(read_all(emulator_home), avd_dir, alive)
}

/// Of the processes running an AVD by this name, the one that runs the AVD in `avd_dir`: one
/// whose discovery file says so, else the first one no discovery file places in another folder.
pub fn pick_pid(candidates: &[u32], found: &[RunningEmulator], avd_dir: &Path) -> Option<u32> {
    let placed = |pid: u32, here: bool| found.iter().any(|emulator| emulator.pid == Some(pid) && emulator.runs(avd_dir) == here);
    let ours = candidates.iter().copied().find(|&pid| placed(pid, true));
    ours.or_else(|| candidates.iter().copied().find(|&pid| !placed(pid, false)))
}

/// [`pick_pid`] against the discovery files on this machine.
pub fn own_pid(candidates: &[u32], avd_dir: &Path, emulator_home: Option<&Path>) -> Option<u32> {
    if candidates.is_empty() {
        return None;
    }
    pick_pid(candidates, &read_all(emulator_home), avd_dir)
}

/// Every discovery file in the folders an emulator may write one to.
fn read_all(emulator_home: Option<&Path>) -> Vec<RunningEmulator> {
    let mut dirs = Vec::new();
    // With ANDROID_EMULATOR_HOME set, some emulator versions write it under that folder.
    if let Some(home) = emulator_home {
        dirs.push(home.join("avd").join("running"));
        dirs.push(home.join("running"));
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        dirs.push(PathBuf::from(local).join("Temp").join("avd").join("running"));
    }
    dirs.push(std::env::temp_dir().join("avd").join("running"));

    let mut found: Vec<RunningEmulator> = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(text) = std::fs::read_to_string(entry.path()) else { continue };
            // The same folder is often reached twice, as %LOCALAPPDATA%\Temp and as the temp dir.
            if let Some(emulator) = parse_running(&name, &text).filter(|emulator| !found.contains(emulator)) {
                found.push(emulator);
            }
        }
    }
    found
}

fn alive(pid: u32) -> bool {
    if cfg!(windows) {
        is_emulator_process(pid)
    } else {
        true
    }
}

/// Windows paths: the same whichever slashes and case they are written with.
fn same_path(a: &Path, b: &Path) -> bool {
    let normal = |path: &Path| path.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_lowercase();
    normal(a) == normal(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OURS: &str = r"C:\Users\x\open-emulator\avd\OpenEmulator_API30_fast.avd";

    fn file(avd: &str, dir: &str, port: u16) -> String {
        format!("port.serial={port}\nport.adb={}\navd.name={avd}\navd.dir={dir}\ngrpc.port=8554\ngrpc.token=abc\n", port + 1)
    }

    fn running(pid: u32, avd: &str, dir: &str, port: u16) -> RunningEmulator {
        parse_running(&format!("pid_{pid}.ini"), &file(avd, dir, port)).unwrap()
    }

    #[test]
    fn a_discovery_file_gives_the_serial_and_the_grpc_endpoint() {
        let emulator = running(36420, "OpenEmulator_API30_fast", OURS, 5556);
        assert_eq!(emulator.pid, Some(36420));
        assert_eq!(emulator.serial().as_deref(), Some("emulator-5556"));
        assert_eq!((emulator.grpc_port, emulator.grpc_token.as_deref()), (Some(8554), Some("abc")));
        assert!(parse_running("pid_1.ini", "port.serial=5554\n").is_none(), "no AVD named");
        assert_eq!(parse_running("pid_1.ini", "avd.name=A\ngrpc.token=\n").unwrap().grpc_token, None, "an empty token is none");
    }

    #[test]
    fn the_same_avd_name_from_another_data_folder_is_not_ours() {
        // What happened: a test's device and the user's own were both called `..._fast`, and the
        // test drove the user's.
        let theirs = running(1, "OpenEmulator_API30_fast", r"C:\Users\x\AppData\Local\open-emulator\avd\OpenEmulator_API30_fast.avd", 5554);
        assert!(!theirs.runs(Path::new(OURS)));
        assert_eq!(pick(vec![theirs], Path::new(OURS), |_| true), None);
    }

    #[test]
    fn ours_is_found_among_others_whichever_is_listed_first() {
        let found = vec![
            running(1, "Pixel_7_API_34", r"C:\Users\x\.android\avd\Pixel_7_API_34.avd", 5554),
            running(2, "OpenEmulator_API30_fast_check", r"C:\Users\x\open-emulator\avd\OpenEmulator_API30_fast_check.avd", 5556),
            running(3, "OpenEmulator_API30_fast", OURS, 5558),
        ];
        let ours = pick(found, Path::new(OURS), |_| true).unwrap();
        assert_eq!(ours.serial().as_deref(), Some("emulator-5558"));
    }

    #[test]
    fn a_file_left_by_an_emulator_that_was_killed_is_skipped() {
        let found = vec![running(1, "OpenEmulator_API30_fast", OURS, 5554), running(2, "OpenEmulator_API30_fast", OURS, 5556)];
        let ours = pick(found, Path::new(OURS), |pid| pid == 2).unwrap();
        assert_eq!(ours.serial().as_deref(), Some("emulator-5556"));
        assert_eq!(pick(vec![running(1, "OpenEmulator_API30_fast", OURS, 5554)], Path::new(OURS), |_| false), None);
    }

    #[test]
    fn a_process_another_data_folder_runs_is_not_taken_for_ours() {
        let found = vec![
            running(10, "OpenEmulator_API30_fast", r"D:\other\avd\OpenEmulator_API30_fast.avd", 5554),
            running(20, "OpenEmulator_API30_fast", OURS, 5556),
        ];
        assert_eq!(pick_pid(&[10, 20], &found, Path::new(OURS)), Some(20), "the one whose file names our folder");
        assert_eq!(pick_pid(&[10], &found, Path::new(OURS)), None, "only theirs is running");
        assert_eq!(pick_pid(&[30], &found, Path::new(OURS)), Some(30), "no file says where it runs: as before");
        assert_eq!(pick_pid(&[], &found, Path::new(OURS)), None);
    }

    #[test]
    fn the_folder_matches_whatever_its_slashes_and_case() {
        let emulator = running(1, "OpenEmulator_API30_fast", &OURS.to_uppercase().replace('\\', "/"), 5554);
        assert!(emulator.runs(Path::new(OURS)));
        assert!(emulator.runs(Path::new(&format!("{OURS}\\"))));
    }

    #[test]
    fn without_a_folder_only_the_whole_name_matches() {
        let old = |avd: &str| parse_running("pid_1.ini", &format!("avd.name={avd}\nport.serial=5554\n")).unwrap();
        assert!(old("OpenEmulator_API30_fast").runs(Path::new(OURS)));
        assert!(!old("OpenEmulator_API30").runs(Path::new(OURS)), "a prefix of the name is another AVD");
        assert!(!old("OpenEmulator_API30_fast_check").runs(Path::new(OURS)));
    }
}
