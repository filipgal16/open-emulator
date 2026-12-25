//! Our own virtual machine, the program `open-vmm`, as the app sees it.
//!
//! Each machine goes by a name that follows from the folder of its device. Under that name it listens for
//! orders and shows its pictures. So an app that was closed and opened again finds the phone that it left
//! running, and never another one. The orders are described in `oe-vmm`'s `control.rs`.

use std::path::Path;
use std::time::Duration;

/// The program's file, beside the app's own.
pub const PROGRAM: &str = "open-vmm.exe";

/// The name of the machine whose device is in this folder.
pub fn name_of(device: &Path) -> String {
    // FNV-1a, because the next version of the app has to come to the same name. Rust's own hashes may change.
    let path = device.to_string_lossy().replace('/', "\\").to_lowercase();
    let hash = path.bytes().fold(0xCBF2_9CE4_8422_2325_u64, |hash, byte| (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01B3));
    format!("open-emulator-{hash:016x}")
}

/// Whether a machine of this name is running.
pub fn is_running(name: &str) -> bool {
    #[cfg(windows)]
    {
        oe_win::pipe::exists(name)
    }
    #[cfg(not(windows))]
    {
        let _ = name;
        false
    }
}

/// A running machine, as it describes itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct State {
    pub pid: u32,
    /// Where it offers its Android to adb.
    pub adb_port: Option<u16>,
    /// Whether it knows how to save itself, on this Windows.
    pub can_save: bool,
    /// Whether it has gone on from where it was saved.
    pub is_saved: bool,
    /// Whether it is writing itself down right now, to end after that.
    pub is_saving: bool,
}

impl State {
    /// Reads `open-vmm 2 4711 5555 goes-on`. The number after the name says which orders it knows.
    fn parse(answer: &str) -> Option<State> {
        let mut words = answer.strip_prefix("open-vmm ")?.split_whitespace();
        let orders: u32 = words.next()?.parse().ok()?;
        let pid = words.next()?.parse().ok()?;
        let port: u16 = words.next()?.parse().ok()?;
        let does = words.next();
        let (is_saved, is_saving) = (does == Some("goes-on"), does == Some("saves"));
        Some(State { pid, adb_port: (port != 0).then_some(port), can_save: orders >= 2, is_saved, is_saving })
    }

    /// The name adb lists it under: by the port below its own, as with Google's emulator.
    pub fn serial(&self) -> Option<String> {
        self.adb_port.map(|port| format!("emulator-{}", port - 1))
    }
}

/// A port for a new machine's adb: one of those where every adb looks for phones on this PC. They come in pairs,
/// and Google's emulator uses both.
pub fn free_adb_port() -> Option<u16> {
    let is_free = |port| std::net::TcpListener::bind(("127.0.0.1", port)).is_ok();
    (5555..=5585).step_by(2).find(|&port| is_free(port - 1) && is_free(port))
}

/// How long a machine is given to take an order or to answer. It does both at once, unless something is wrong.
const PATIENCE: Duration = Duration::from_secs(3);

/// A line to a running machine, for orders.
pub struct Line {
    #[cfg(windows)]
    pipe: tokio::net::windows::named_pipe::NamedPipeClient,
}

#[cfg(windows)]
impl Line {
    /// None if no machine of this name is running.
    pub async fn open(name: &str) -> Option<Line> {
        use tokio::net::windows::named_pipe::ClientOptions;
        let deadline = tokio::time::Instant::now() + PATIENCE;
        loop {
            match ClientOptions::new().open(oe_win::pipe::path(name)) {
                Ok(pipe) => return Some(Line { pipe }),
                // It has just taken another call, and is about to be ready for the next.
                Err(error) if oe_win::pipe::is_busy(&error) && tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Err(_) => return None,
            }
        }
    }

    /// Gives an order. False if the machine is gone.
    pub async fn say(&mut self, order: &str) -> bool {
        use tokio::io::AsyncWriteExt;
        let line = format!("{order}\n");
        matches!(tokio::time::timeout(PATIENCE, self.pipe.write_all(line.as_bytes())).await, Ok(Ok(())))
    }

    /// Gives an order and waits for the answer. None if the machine is gone, or says nothing.
    async fn ask(&mut self, order: &str, patience: Duration) -> Option<String> {
        use tokio::io::{AsyncBufReadExt, BufReader};
        if !self.say(order).await {
            return None;
        }
        let mut answer = String::new();
        let mut reader = BufReader::new(&mut self.pipe);
        let size = tokio::time::timeout(patience, reader.read_line(&mut answer)).await.ok()?.ok()?;
        (size != 0).then_some(answer)
    }
}

#[cfg(not(windows))]
impl Line {
    pub async fn open(_: &str) -> Option<Line> {
        None
    }

    pub async fn say(&mut self, _: &str) -> bool {
        false
    }

    async fn ask(&mut self, _: &str, _: Duration) -> Option<String> {
        None
    }
}

/// The running machine of this name.
pub async fn find(name: &str) -> Option<State> {
    State::parse(&Line::open(name).await?.ask("state", PATIENCE).await?)
}

/// Ends a machine at once, like a pulled plug. Android has to be shut down before.
pub async fn end(name: &str) {
    if let Some(mut line) = Line::open(name).await {
        line.say("stop").await;
    }
}

/// Has a machine save itself and end. The next one goes on from there. If it cannot, it goes on itself, and this is
/// its reason. Otherwise this returns when it is gone, or after `patience`.
pub async fn save(name: &str, patience: Duration) -> Option<String> {
    let answer = Line::open(name).await?.ask("save", patience).await?;
    Some(answer.trim().strip_prefix("no ").unwrap_or(answer.trim()).to_owned())
}

/// What a saved machine consists of, in the folder of its device. Without the first, nothing goes on.
const SAVED: [&str; 4] = ["saved.state", "saved.memory", "saved.new", "saved.old"];

/// Whether a machine was saved in the folder of its device. If it no longer fits, only the machine will tell.
pub fn is_saved(device: &Path) -> bool {
    device.join(SAVED[0]).exists()
}

/// Throws away what was saved there. No machine may be running.
pub fn forget_saved(device: &Path) -> std::io::Result<()> {
    SAVED.iter().try_for_each(|file| match std::fs::remove_file(device.join(file)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    })
}

/// A text as the order `type` takes it, on one line.
pub fn typed(text: &str) -> String {
    format!("type {}", text.replace('\\', "\\\\").replace("\r\n", "\n").replace(['\n', '\r'], "\\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_belongs_to_one_folder_however_that_is_written() {
        let name = name_of(Path::new(r"C:\Users\x\open-emulator\avd\A.avd"));
        // Written down, because an app after an update has to find the phone from before.
        assert_eq!(name, "open-emulator-4db2e61c8865b1d1");
        assert_eq!(name_of(Path::new("c:/users/X/open-emulator/avd/A.avd")), name);
        assert_ne!(name_of(Path::new(r"C:\Users\x\open-emulator\avd\B.avd")), name);
    }

    #[test]
    fn a_state_is_read_and_anything_else_is_not() {
        let state = State::parse("open-vmm 1 4711 5557\n").unwrap();
        assert_eq!((state.pid, state.serial().as_deref()), (4711, Some("emulator-5556")));
        assert_eq!((state.can_save, state.is_saved), (false, false));
        let state = State::parse("open-vmm 2 4711 5557 goes-on\n").unwrap();
        assert_eq!((state.can_save, state.is_saved, state.is_saving), (true, true, false));
        let state = State::parse("open-vmm 2 4711 5557 saves\n").unwrap();
        assert_eq!((state.is_saved, state.is_saving), (false, true));
        assert_eq!(State::parse("open-vmm 3 4711 0 starts and more\n").unwrap().serial(), None);
        for nonsense in ["", "open-vmm", "open-vmm 1", "open-vmm 1 4711", "open-vmm 1 x 5555", "qemu 1 4711 5555"] {
            assert_eq!(State::parse(nonsense), None, "{nonsense:?}");
        }
    }

    #[test]
    fn a_text_stays_on_one_line() {
        assert_eq!(typed("a\r\nb\\n\nc"), r"type a\nb\\n\nc");
    }

    #[cfg(windows)]
    // The pipe is closed by the runtime, which needs a thread for that while this one waits.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_machine_is_found_by_its_name_and_given_orders() {
        use std::io::{BufRead, BufReader, Write};
        let name = format!("oe-machine-test-{}", std::process::id());
        assert!(!is_running(&name));
        assert_eq!(find(&name).await, None);

        let mut listener = oe_win::pipe::Listener::new(&name).unwrap();
        let machine = std::thread::spawn(move || {
            let mut heard = Vec::new();
            while heard.last().is_none_or(|order| order != "stop") {
                let Ok(caller) = listener.accept() else { continue };
                let mut caller = BufReader::new(caller);
                let mut order = String::new();
                while caller.read_line(&mut order).is_ok_and(|size| size > 0) {
                    let answer: &[u8] = match order.trim_end() {
                        "state" => b"open-vmm 1 42 5555\n",
                        "save" => b"no the disk is full\n",
                        _ => b"",
                    };
                    caller.get_mut().write_all(answer).unwrap();
                    heard.push(std::mem::take(&mut order).trim_end().to_owned());
                }
            }
            heard
        });
        assert!(is_running(&name));
        assert_eq!(find(&name).await, Some(State { pid: 42, adb_port: Some(5555), can_save: false, is_saved: false, is_saving: false }));
        assert_eq!(save(&name, PATIENCE).await.as_deref(), Some("the disk is full"));
        let mut line = Line::open(&name).await.unwrap();
        assert!(line.say("touch 0 1 2 512").await && line.say("touch 0 0 0 0").await);
        drop(line);
        end(&name).await;
        assert_eq!(machine.join().unwrap(), ["state", "save", "touch 0 1 2 512", "touch 0 0 0 0", "stop"]);
        assert!(!is_running(&name));
        assert_eq!(save(&name, PATIENCE).await, None);
    }

    #[test]
    fn what_was_saved_can_be_thrown_away() {
        let folder = tempfile::tempdir().unwrap();
        forget_saved(folder.path()).unwrap();
        for file in ["saved.state", "saved.memory", "userdata.img"] {
            std::fs::write(folder.path().join(file), "something").unwrap();
        }
        assert!(is_saved(folder.path()));
        forget_saved(folder.path()).unwrap();
        assert!(!is_saved(folder.path()));
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1, "the phone's own files stay");
    }
}
