//! Boots Google's Android 14 image, unmodified, twice, types into its shell, and calls its adb.
//!
//! The test needs the Windows Hypervisor Platform and the image. Where either is missing it says so and
//! passes: CI has neither. `OPEN_VMM_IMAGE` names another image folder.
#![cfg(all(windows, target_arch = "x86_64"))]

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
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
    adb_port: u16,
}

impl Drop for Android {
    fn drop(&mut self) {
        let _ = self.program.kill();
        let _ = self.program.wait();
    }
}

impl Android {
    fn start(image: &Path, data: &Path) -> Self {
        // A port that is free now. Nobody else is likely to take it in the next moment.
        let adb_port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap().port();
        let mut program = Command::new(env!("CARGO_BIN_EXE_open-vmm"))
            .args(["--adb-port", &adb_port.to_string(), "--room", "2", "--android"])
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
        Self { program, output, text: String::new(), adb_port }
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

/// Says hello to Android's adb and returns the name of its answer. adb's messages begin with a name, two
/// numbers, the size and sum of what follows, and the name again with all bits turned.
fn call_adb(port: u16) -> Option<String> {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
    let (name, hello) = (u32::from_le_bytes(*b"CNXN"), b"host::\0");
    let sum: u32 = hello.iter().map(|byte| u32::from(*byte)).sum();
    let head = [name, 0x0100_0001, 1 << 20, hello.len() as u32, sum, !name].map(u32::to_le_bytes).concat();
    stream.write_all(&[&head[..], hello].concat()).ok()?;
    let mut answer = [0; 24];
    stream.read_exact(&mut answer).ok()?;
    Some(String::from_utf8_lossy(&answer[..4]).into_owned())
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
    android.type_line("grep -q eth0: /proc/net/dev && echo card-$((40+2))");
    android.wait_for("card-42");
    // adb starts at about the same time. Until then nobody answers.
    let end = Instant::now() + Duration::from_secs(30);
    let answer = loop {
        match call_adb(android.adb_port) {
            None if Instant::now() < end => std::thread::sleep(Duration::from_millis(200)),
            answer => break answer,
        }
    };
    // This image lets everybody in (`ro.adb.secure` is 0). Another would ask who we are.
    assert!(matches!(answer.as_deref(), Some("CNXN" | "AUTH")), "adb answers: {answer:?}");
}
