//! Boots Google's Android 14 image, unmodified, twice, and types into its shell.
//!
//! The test needs the Windows Hypervisor Platform and the image. Where either is missing it says so and
//! passes: CI has neither. `OPEN_VMM_IMAGE` names another image folder.
#![cfg(all(windows, target_arch = "x86_64"))]

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

fn image() -> Result<PathBuf, String> {
    oe_whp::availability().map_err(|error| error.to_string())?;
    let beside = "../../../emulator-data/sdk/system-images/android-34/google_apis/x86_64";
    let path = std::env::var_os("OPEN_VMM_IMAGE")
        .map_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join(beside), PathBuf::from);
    if path.join("system.img").exists() { Ok(path) } else { Err(format!("no Android image in {}", path.display())) }
}

/// A machine whose serial port is ours. It ends with the test.
struct Android {
    program: Child,
    output: Receiver<Vec<u8>>,
    text: String,
}

impl Drop for Android {
    fn drop(&mut self) {
        let _ = self.program.kill();
        let _ = self.program.wait();
    }
}

impl Android {
    fn start(image: &Path, data: &Path) -> Self {
        let mut program = Command::new(env!("CARGO_BIN_EXE_open-vmm"))
            .args(["--room", "2", "--android"])
            .args([image, Path::new("--data"), data])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut serial = program.stdout.take().unwrap();
        let (sender, output) = channel();
        std::thread::spawn(move || {
            let mut buffer = [0; 4096];
            while let Ok(size @ 1..) = serial.read(&mut buffer) {
                if sender.send(buffer[..size].to_vec()).is_err() {
                    return;
                }
            }
        });
        Self { program, output, text: String::new() }
    }

    fn wait_for(&mut self, words: &str) {
        let end = Instant::now() + Duration::from_secs(90);
        while !self.text.contains(words) {
            match self.output.recv_timeout(end.saturating_duration_since(Instant::now())) {
                Ok(more) => self.text.push_str(&String::from_utf8_lossy(&more)),
                Err(RecvTimeoutError::Timeout) => panic!("no {words:?} in time\n{}", self.text),
                Err(RecvTimeoutError::Disconnected) => panic!("ended before {words:?}\n{}", self.text),
            }
        }
    }

    /// Types a line. Slowly: the shell takes no more than its terminal's buffer at a time.
    fn type_line(&mut self, line: &str) {
        for part in format!("{line}\n").as_bytes().chunks(8) {
            let input = self.program.stdin.as_mut().unwrap();
            input.write_all(part).unwrap();
            input.flush().unwrap();
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[test]
fn android_starts_and_keeps_what_it_writes() {
    let image = match image() {
        Ok(image) => image,
        Err(reason) => return eprintln!("skipped: {reason}"),
    };
    let data = tempfile::tempdir().unwrap();
    // `init` starts this one after it has mounted everything.
    const STARTED: &str = "starting service 'zygote'";

    let mut android = Android::start(&image, data.path());
    android.wait_for(STARTED);
    let check: Vec<_> = android.text.lines().filter(|line| line.contains("e2fsck: ")).collect();
    assert!(check.iter().any(|line| line.contains("/dev/block/vdc: 12/")), "Android checked the new partition: {check:?}");
    assert!(!check.iter().any(|line| line.contains("MODIFIED")), "and found nothing to repair: {check:?}");
    // The sum shows that the line comes from the shell and is not just the echo of what was typed.
    android.type_line("echo kept-$((40+2)) >/data/local/tmp/note; sync; echo saved-$((40+2))");
    android.wait_for("saved-42");
    // Nobody asks Android to stop: this is a power cut.
    drop(android);

    let mut android = Android::start(&image, data.path());
    android.wait_for(STARTED);
    android.type_line("cat /data/local/tmp/note");
    android.wait_for("kept-42");
}
