//! Boots Google's images of Android 14 and 11, unmodified, types into their shell, calls adb, and looks at the screen.
//!
//! The tests need the Windows Hypervisor Platform, the image, and for the screen the graphics library of Google's
//! emulator. Where one is missing they say so and pass: CI has none. `OPEN_VMM_IMAGE` and `OPEN_VMM_GRAPHICS` name
//! other folders, `OPEN_VMM_OLD_IMAGE` that of Android 11.
#![cfg(all(windows, target_arch = "x86_64"))]

use std::ffi::OsStr;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use oe_win::pictures::{Pixels, Viewer};

/// A folder with this file in it: the one that `variable` names, or one beside the repository.
fn folder(variable: &str, beside: &str, file: &str) -> Result<PathBuf, String> {
    let beside = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../emulator-data/sdk").join(beside);
    let path = std::env::var_os(variable).map_or(beside, PathBuf::from);
    if path.join(file).exists() { Ok(path) } else { Err(format!("no {file} in {}", path.display())) }
}

fn image() -> Result<PathBuf, String> {
    oe_whp::availability().map_err(|error| error.to_string())?;
    folder("OPEN_VMM_IMAGE", "system-images/android-34/google_apis/x86_64", "system.img")
}

fn old_image() -> Result<PathBuf, String> {
    oe_whp::availability().map_err(|error| error.to_string())?;
    folder("OPEN_VMM_OLD_IMAGE", "system-images/android-30/default/x86_64", "system.img")
}

fn graphics() -> Result<PathBuf, String> {
    folder("OPEN_VMM_GRAPHICS", "emulator", "lib64/libgfxstream_backend.dll")
}

/// A machine whose serial port is ours. It ends with the test.
struct Android {
    program: Child,
    output: Receiver<Vec<u8>>,
    /// All that has come through the port, and how much of it is sorted.
    text: String,
    sorted: usize,
    /// What the shell has said, in whole lines. The kernel's messages come through the same port, and break into
    /// it even in the middle of a word.
    said: String,
    adb_port: u16,
    /// Each of them takes gigabytes of memory, so there is one at a time.
    _turn: MutexGuard<'static, ()>,
}

static TURN: Mutex<()> = Mutex::new(());

impl Drop for Android {
    fn drop(&mut self) {
        let _ = self.program.kill();
        let _ = self.program.wait();
    }
}

impl Android {
    fn start(image: &Path, data: &Path, more: &[&OsStr]) -> Self {
        let turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
        // A port that is free now. Nobody else is likely to take it in the next moment.
        let adb_port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap().port();
        let mut program = Command::new(env!("CARGO_BIN_EXE_open-vmm"))
            .args(["--adb-port", &adb_port.to_string(), "--room", "2", "--android"])
            .args([image, Path::new("--data"), data])
            .args(more)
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
        Self { program, output, text: String::new(), sorted: 0, said: String::new(), adb_port, _turn: turn }
    }

    /// Leaves out the kernel's messages: from the time in brackets, with which each begins, to the end of the line.
    fn sort(&mut self) {
        while let Some(end) = self.text[self.sorted..].find('\n') {
            let line = &self.text[self.sorted..=self.sorted + end];
            let is_message = |at: &usize| {
                line[at + 1..].split_once(']').is_some_and(|(time, _)| time.trim_start().parse::<f64>().is_ok())
            };
            let message = line.match_indices('[').map(|(at, _)| at).find(is_message);
            self.said.push_str(&line[..message.unwrap_or(line.len())]);
            self.sorted += end + 1;
        }
    }

    /// Waits for a line with these words, from the kernel or the shell.
    fn wait_for(&mut self, words: &str) {
        let end = Instant::now() + Duration::from_secs(90);
        while !self.text[..self.sorted].contains(words) && !self.said.contains(words) {
            match self.output.recv_timeout(end.saturating_duration_since(Instant::now())) {
                Ok(more) => {
                    self.text.push_str(&String::from_utf8_lossy(&more));
                    self.sort();
                }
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

    let mut android = Android::start(&image, data.path(), &[]);
    android.wait_for(STARTED);
    let check: Vec<_> = android.text.lines().filter(|line| line.contains("e2fsck: ")).collect();
    assert!(check.iter().any(|line| line.contains("/dev/block/vdc: 12/")), "Android checked the new partition: {check:?}");
    assert!(!check.iter().any(|line| line.contains("MODIFIED")), "and found nothing to repair: {check:?}");
    // The sum shows that the line comes from the shell and is not just the echo of what was typed.
    android.type_line("echo kept-$((40+2)) >/data/local/tmp/note; sync; echo saved-$((40+2))");
    android.wait_for("saved-42");
    // Nobody asks Android to stop: this is a power cut.
    drop(android);

    let mut android = Android::start(&image, data.path(), &[]);
    android.wait_for(STARTED);
    android.type_line("cat /data/local/tmp/note");
    android.wait_for("kept-42");
    android.type_line("until grep -q wlan0: /proc/net/dev; do sleep 1; done; echo radio-$((40+2))");
    android.wait_for("radio-42");
    adb_answers(&android);
}

/// adb starts at about the same time as Android's shell. Until then nobody answers.
fn adb_answers(android: &Android) {
    let end = Instant::now() + Duration::from_secs(30);
    let answer = loop {
        match call_adb(android.adb_port) {
            None if Instant::now() < end => std::thread::sleep(Duration::from_millis(200)),
            answer => break answer,
        }
    };
    // These images let everybody in (`ro.adb.secure` is 0). Another would ask who we are.
    assert!(matches!(answer.as_deref(), Some("CNXN" | "AUTH")), "adb answers: {answer:?}");
}

/// What Android 11 has in place of what the other tests try: its adb, its sound card, and the files that a new
/// phone finds on its disk.
#[test]
fn android_11_starts_too() {
    let (image, graphics) = match old_image().and_then(|image| Ok((image, graphics()?))) {
        Ok(folders) => folders,
        Err(reason) => return eprintln!("skipped: {reason}"),
    };
    let data = tempfile::tempdir().unwrap();
    let key = data.path().join("key");
    std::fs::write(&key, "the-key me@pc").unwrap();
    // Not `--sound`: a clock takes the place of the speaker, and nobody hears the test.
    // Its adb comes through the pipe, which is there for the graphics.
    let more = ["--memory".as_ref(), "3072".as_ref(), "--graphics".as_ref(), graphics.as_os_str(), "--adb-key".as_ref(), key.as_os_str()];
    let mut android = Android::start(&image, &data.path().join("phone"), &more);
    android.wait_for("starting service 'zygote'");
    let check: Vec<_> = android.text.lines().filter(|line| line.contains("e2fsck: ")).collect();
    assert!(!check.is_empty() && !check.iter().any(|line| line.contains("MODIFIED")), "nothing to repair: {check:?}");
    adb_answers(&android);
    android.type_line("su 0 cat /data/misc/adb/adb_keys; su 0 ls /data/misc/wifi; echo files-$((40+2))");
    android.wait_for("files-42");
    assert!(android.said.contains("the-key") && android.said.contains("WifiConfigStore.xml"), "{}", android.text);
    android.type_line("su 0 cat /proc/asound/cards; echo cards-$((40+2))");
    android.wait_for("cards-42");
    assert!(android.said.contains("HDA Intel"), "{}", android.text);
}

#[test]
fn we_see_what_android_shows() {
    let (image, graphics) = match image().and_then(|image| Ok((image, graphics()?))) {
        Ok(folders) => folders,
        Err(reason) => return eprintln!("skipped: {reason}"),
    };
    let data = tempfile::tempdir().unwrap();
    let name = format!("open-vmm-test-{}", std::process::id());
    let more = ["--memory", "3072", "--pictures", &name, "--graphics"].map(OsStr::new);
    let mut android = Android::start(&image, data.path(), &[&more[..], &[graphics.as_os_str()]].concat());
    android.wait_for("starting service 'zygote'");
    android.type_line("until [ \"$(getprop sys.boot_completed)\" = 1 ]; do sleep 1; done; echo started-$((40+2))");
    android.wait_for("started-42");
    let mut screen = Viewer::open(&name).unwrap();
    shows_the_same(&mut android, &mut screen, false);
    // Not every graphics card and driver can leave the pictures on the card.
    if screen.card() == 0 {
        eprintln!("skipped: pictures that stay on the graphics card");
    } else {
        screen.want_card(true);
        shows_the_same(&mut android, &mut screen, true);
        screen.want_card(false);
        shows_the_same(&mut android, &mut screen, false);
    }
}

/// Opens Android's settings, and compares our picture of them with the one that Android takes of itself.
fn shows_the_same(android: &mut Android, screen: &mut Viewer, on_card: bool) {
    android.type_line("am force-stop com.android.settings; am start -a android.settings.SETTINGS");
    let (mut sum, mut letters) = (None, 0);
    // Android goes on starting, so the picture may change between our look and Android's own.
    let same = (0..40).any(|attempt| {
        std::thread::sleep(Duration::from_millis(500));
        if let Some(picture) = screen.next(Duration::ZERO) {
            assert_eq!((picture.width, picture.height), (1080, 1920));
            // Some from before may still come the other way.
            let (is_there, pixels) = match picture.pixels {
                Pixels::Memory(pixels) => (!on_card, pixels.to_vec()),
                Pixels::Card(texture) => (on_card, texture.read().unwrap()),
            };
            let empty = pixels.iter().all(|byte| *byte == pixels[0]);
            sum = (is_there && !empty).then(|| crc32fast::hash(&pixels));
            // Right of the icons in the list there is only text, dark on a light ground. Android's own picture
            // would lack it too if the letters never got to the renderer.
            let list = pixels.chunks_exact(4).enumerate();
            let list = list.filter(|(point, _)| (180..780).contains(&(point % 1080)) && (700..1800).contains(&(point / 1080)));
            letters = list.filter(|(_, colour)| colour[..3].iter().all(|part| *part < 0x60)).count();
        }
        let Some(sum) = sum.filter(|_| letters > 1000) else { return false };
        // The first 16 bytes tell the size.
        let test = format!("[ \"$(screencap | tail -c +17 | cksum -HNLP)\" = {sum:08x} ]");
        android.type_line(&format!("{test} && echo yes-$(({attempt}+0)). || echo no-$(({attempt}+0))."));
        android.wait_for(&format!("-{attempt}."));
        android.said.contains(&format!("yes-{attempt}."))
    });
    let place = if on_card { "on the card" } else { "in memory" };
    assert!(same, "our picture {place} is the one that Android takes of itself, with {letters} points of text\n{}", android.text);
}
