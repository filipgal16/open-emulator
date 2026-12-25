//! The command line of `open-vmm`.

use std::process::ExitCode;

const USAGE: &str = "\
Runs a virtual machine until it switches itself off.

Usage: open-vmm --kernel <file> [options]
       open-vmm --android <folder> --data <folder> [options]

  --android <folder>   the Android system image to start, as Google ships it
  --data <folder>      where this device keeps what it writes, and what it was doing when it was saved
  --fresh              start from the beginning, even if it was saved
  --room <n>           how many GB the user has on a new device (default 6)
  --log <file>         where Android's log goes
  --adb-port <n>       offer Android to every adb on this PC, on this port
  --adb-key <file>     your adb's public key (adbkey.pub), for images that ask who is calling
  --clipboard          share the clipboard with this PC
  --graphics <folder>  draw, with the graphics library of Google's emulator in this folder
  --screen <w>x<h>     the size of Android's screen (default 1080x1920)
  --density <n>        how many of its points make an inch (default 420)
  --pictures <name>    show its pictures to another program, through shared memory of this name
  --control <name>     take touches, keys and questions from other programs, through a named pipe
  --sound              play Android's sound on this PC
  --kernel <file>      the Linux kernel to start (a bzImage)
  --ramdisk <file>     the files it starts with (an initramfs)
  --append <text>      the kernel's command line, or what to add to Android's
  --processors <n>     how many processors the machine has (default 4)
  --memory <n>         its memory in MB (default 2048)
  --trace              say what the guest asked for that this machine does not have

The machine's serial port is this window: what the guest writes appears here.
";

/// What the command line asks for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Options {
    pub android: Option<String>,
    pub data: Option<String>,
    pub fresh: bool,
    pub room_gb: u64,
    pub log: Option<String>,
    pub adb_port: Option<u16>,
    pub adb_key: Option<String>,
    pub clipboard: bool,
    pub graphics: Option<String>,
    pub screen: (u32, u32),
    pub density: u32,
    pub pictures: Option<String>,
    pub control: Option<String>,
    pub sound: bool,
    pub kernel: Option<String>,
    pub ramdisk: Option<String>,
    pub append: String,
    pub processors: u32,
    pub memory_mb: u64,
    pub trace: bool,
}

impl Options {
    /// Reads the command line; the error is a sentence for the user.
    pub fn parse(arguments: Vec<String>) -> Result<Self, String> {
        let mut options =
            Self { room_gb: 6, screen: (1080, 1920), density: 420, processors: 4, memory_mb: 2048, ..Self::default() };
        let mut arguments = arguments.into_iter();
        while let Some(option) = arguments.next() {
            let mut value = || arguments.next().ok_or_else(|| format!("{option} needs a value"));
            match option.as_str() {
                "--android" => options.android = Some(value()?),
                "--data" => options.data = Some(value()?),
                "--fresh" => options.fresh = true,
                "--room" => options.room_gb = number(&option, &value()?)?,
                "--log" => options.log = Some(value()?),
                "--adb-port" => options.adb_port = Some(number(&option, &value()?)?),
                "--adb-key" => options.adb_key = Some(value()?),
                "--clipboard" => options.clipboard = true,
                "--graphics" => options.graphics = Some(value()?),
                "--screen" => options.screen = size(&option, &value()?)?,
                "--density" => options.density = number(&option, &value()?)?,
                "--pictures" => options.pictures = Some(value()?),
                "--control" => options.control = Some(value()?),
                "--sound" => options.sound = true,
                "--kernel" => options.kernel = Some(value()?),
                "--ramdisk" => options.ramdisk = Some(value()?),
                "--append" => options.append = value()?,
                "--processors" => options.processors = number(&option, &value()?)?,
                "--memory" => options.memory_mb = number(&option, &value()?)?,
                "--trace" => options.trace = true,
                _ => return Err(format!("there is no option {option}")),
            }
        }
        match (&options.android, &options.kernel) {
            (None, None) => Err("either --kernel or --android is needed".to_string()),
            (Some(_), Some(_)) => Err("--android brings its own kernel".to_string()),
            (Some(_), None) if options.data.is_none() => Err("--android needs --data".to_string()),
            _ if options.pictures.is_some() && options.graphics.is_none() => Err("--pictures needs --graphics".to_string()),
            _ => Ok(options),
        }
    }
}

fn number<T: std::str::FromStr>(option: &str, value: &str) -> Result<T, String> {
    value.parse().map_err(|_| format!("{option} needs a number, not {value:?}"))
}

/// The size of a screen, like `1080x1920`.
fn size(option: &str, value: &str) -> Result<(u32, u32), String> {
    let sizes = value.split_once('x').and_then(|(width, height)| Some((width.parse().ok()?, height.parse().ok()?)));
    sizes.filter(|(width, height)| (1..=8192).contains(width) && (1..=8192).contains(height))
        .ok_or_else(|| format!("{option} needs a size like 1080x1920, not {value:?}"))
}

/// Runs the program. The exit code is 0 when the guest switched itself off or was saved, 2 for a mistake on the
/// command line, and 1 for everything else.
pub fn run(arguments: Vec<String>) -> ExitCode {
    if arguments.is_empty() || arguments.iter().any(|argument| argument == "--help" || argument == "-h") {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let options = match Options::parse(arguments) {
        Ok(options) => options,
        Err(problem) => {
            eprintln!("open-vmm: {problem}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let ended = start(&options);
    if let Err(problem) = &ended {
        eprintln!("open-vmm: {problem}");
    }
    // The graphics library has threads that may still be waiting for the guest.
    #[cfg(windows)]
    oe_win::process::end(ended.is_err().into());
    #[cfg(not(windows))]
    ExitCode::from(u8::from(ended.is_err()))
}

#[cfg(windows)]
fn start(options: &Options) -> Result<(), String> {
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::Instant;

    use oe_win::pipe::Listener;

    use crate::adb;
    use crate::android::{self, Android, Boot, Ready, Screen};
    use crate::boot::Linux;
    use crate::bus::lock;
    use crate::control::{self, Control};
    use crate::goldfish::Renderer;
    use crate::machine::{Graphics, Machine, Spec, Start};
    use crate::power::Ending;
    use crate::renderer::Gfxstream;
    use crate::services::{self, adb::Visitors, clipboard::Clipboard, clipboard::TEXT_MOST};
    use crate::speaker::Speaker;
    use crate::virtio::Device;
    use crate::virtio::console::Console;
    use crate::virtio::input;
    use crate::virtio::rng::Random;
    use crate::virtio::sound::Sound;
    use crate::virtio::vsock::Vsock;
    use crate::virtio::wifi::{self, Wifi};

    crate::TRACE.store(options.trace, std::sync::atomic::Ordering::Relaxed);
    let start = Instant::now();
    // Before anything is opened for writing: a second machine for the same device fails here.
    let listener = options.control.as_ref().map(|name| Listener::new(name).map_err(|error| format!("cannot listen as {name}: {error}")));
    let listener = listener.transpose()?;
    let read = |path: &String| std::fs::read(path).map_err(|error| format!("cannot read {path}: {error}"));
    let (width, height) = options.screen;
    let screen = options.graphics.as_ref().map(|_| Screen { width, height, density: options.density });
    let android = match (&options.android, &options.data) {
        (Some(image), Some(data)) => {
            let adb_key = options.adb_key.as_ref().map(read).transpose()?.map(|key| String::from_utf8_lossy(&key).into_owned());
            Some(Android { image: image.into(), data: data.into(), room: options.room_gb << 30, adb_key, screen })
        }
        _ => None,
    };
    let ready = android.as_ref().map(Android::prepare).transpose().map_err(|error| error.to_string())?;
    let Ready { old, disks: mut devices } = ready.unwrap_or(Ready { old: false, disks: Vec::new() });
    let shelf = shelf(options, android.as_ref()).map_err(|error| format!("cannot make a folder for the device: {error}"))?;
    let saved = match &shelf {
        Some(shelf) if !options.fresh => shelf.load(),
        _ => Ok(None),
    };
    let saved = saved.map_err(|error| format!("cannot load what was saved: {error}"))?;
    if let (None, Some(shelf)) = (&saved, &shelf) {
        shelf.clear().map_err(|error| format!("cannot throw away what was saved: {error}"))?;
    }

    let (mut graphics, mut old_sound) = (None, None);
    if android.is_some() {
        let log: Box<dyn Write + Send> = match &options.log {
            Some(path) => Box::new(std::fs::File::create(path).map_err(|error| format!("cannot write {path}: {error}"))?),
            None => Box::new(std::io::sink()),
        };
        let console: Box<dyn Device> = Box::new(Console::new(vec![Box::new(std::io::sink()), log]));
        devices.push((android::FREE_SLOT, console));
        let renderer = match &options.graphics {
            Some(folder) => {
                let started = Gfxstream::start(folder.as_ref(), options.screen).map_err(|error| error.to_string())?;
                if let Some(name) = &options.pictures {
                    let pictures = pictures(name, width, height).map_err(|error| format!("cannot share pictures: {error}"))?;
                    started.show_on(options.screen, options.density, pictures).map_err(|error| error.to_string())?;
                }
                Some(Arc::new(started) as Arc<dyn Renderer>)
            }
            None => None,
        };
        let mut properties = screen.map(|screen| screen.properties()).unwrap_or_default();
        properties.push(("net.wifi_mac_prefix".to_string(), wifi::RADIO.to_string()));
        // Without --clipboard nothing ever comes from the PC's side, and what Android copies goes nowhere.
        let windows = Arc::new(OnceLock::<oe_win::clipboard::Watcher>::new());
        let put = windows.clone();
        let clipboard = Clipboard::new(move |text| {
            if let Some(windows) = put.get() {
                windows.put(text);
            }
        });
        if options.clipboard {
            let theirs = clipboard.clone();
            let watcher = oe_win::clipboard::watch(TEXT_MOST, move |text| theirs.copied_on_pc(text))
                .map_err(|error| format!("cannot share the clipboard: {error}"))?;
            let _ = windows.set(watcher);
        }
        let visitors = Arc::new(Visitors::default());
        let services = services::directory(renderer.clone(), properties, clipboard, visitors.clone(), move || {
            eprintln!("open-vmm: Android has started after {:.1} s", start.elapsed().as_secs_f32());
        });
        graphics = renderer.map(|renderer| Graphics { renderer, services: services.clone() });
        let (vsock, caller) = Vsock::new(services);
        devices.push((android::FREE_SLOT + 2, Box::new(vsock)));
        let wifi = Wifi::new(Box::new(oe_win::system::name_server));
        devices.push((android::FREE_SLOT + 3, Box::new(wifi)));
        let speaker = options.sound.then(|| Box::new(PcSpeaker::default()) as Box<dyn Speaker>);
        if old {
            old_sound = Some((android::FREE_SLOT + 6, speaker));
        } else {
            devices.push((android::FREE_SLOT + 6, Box::new(Sound::new(speaker))));
        }
        if let Some(port) = options.adb_port {
            let connect = move |stream| if old { visitors.arrived(stream) } else { caller.call(adb::GUEST_PORT, stream) };
            adb::offer(port, connect).map_err(|error| format!("cannot listen on port {port}: {error}"))?;
        }
    }
    devices.push((android::FREE_SLOT + 1, Box::new(Random)));
    let mut hands = None;
    if listener.is_some() {
        let ((screen, touch), (keyboard, keys)) = (input::touch_screen(width, height), input::keyboard());
        devices.push((android::FREE_SLOT + 4, Box::new(screen)));
        devices.push((android::FREE_SLOT + 5, Box::new(keyboard)));
        hands = Some((Arc::new(Mutex::new(touch)), Arc::new(keys)));
    }

    let boot = match (&saved, &android) {
        (Some(_), _) => Boot::default(),
        (None, Some(android)) => android.boot(old).map_err(|error| error.to_string())?,
        (None, None) => Boot {
            kernel: options.kernel.as_ref().map(read).transpose()?.unwrap_or_default(),
            ramdisk: options.ramdisk.as_ref().map(read).transpose()?.unwrap_or_default(),
            command_line: String::new(),
        },
    };
    let command_line = format!("{} {}", boot.command_line, options.append);
    let is_saved = saved.is_some();
    let begins = match saved {
        Some(saved) => Start::Saved(saved),
        None => Start::Linux(Linux { kernel: &boot.kernel, ramdisk: &boot.ramdisk, command_line: command_line.trim_start() }),
    };
    let can_save = shelf.is_some();
    let machine = Machine::new(Spec {
        processors: options.processors,
        memory: options.memory_mb.saturating_mul(1 << 20),
        start: begins,
        shelf,
        serial: output(),
        devices,
        old_sound,
        graphics,
    })
    .map_err(|error| if is_saved { format!("the saved machine cannot go on: {error}") } else { error.to_string() })?;

    if let (Some(listener), Some((touch, keys))) = (listener, hands) {
        let control = Control { touch, keys, adb_port: options.adb_port, switch: machine.switch(), can_save, is_saved };
        control::listen(listener, control).map_err(|error| error.to_string())?;
    }
    let serial = machine.serial();
    // Never joined: it waits for the keyboard, and ends with the program.
    std::thread::spawn(move || {
        let mut typed = [0; 256];
        while let Ok(count @ 1..) = std::io::stdin().read(&mut typed) {
            lock(&serial).receive(&typed[..count]);
        }
    });
    if is_saved {
        eprintln!("open-vmm: it goes on after {:.1} s", start.elapsed().as_secs_f32());
    }
    match machine.run() {
        Ending::PowerOff => Ok(()),
        Ending::Saved => {
            eprintln!("open-vmm: it is saved");
            Ok(())
        }
        Ending::Restart => Err("the guest asked for a restart".to_string()),
        Ending::Stopped | Ending::Save => Err("the machine was stopped".to_string()),
        Ending::Broken(problem) => Err(problem),
    }
}

/// The memory for what the screen shows. Whoever has shown the last machine's takes a moment to notice that it has
/// ended, and to give the name back.
#[cfg(windows)]
fn pictures(name: &str, width: u32, height: u32) -> std::io::Result<oe_win::pictures::Maker> {
    use std::time::{Duration, Instant};

    let end = Instant::now() + Duration::from_secs(2);
    loop {
        match oe_win::pictures::Maker::new(name, width, height) {
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && Instant::now() < end => {
                std::thread::sleep(Duration::from_millis(20));
            }
            pictures => return pictures,
        }
    }
}

/// Where the machine is saved: in the folder of its device, if it has one, and if this Windows can do it.
#[cfg(windows)]
fn shelf(options: &Options, android: Option<&crate::android::Android>) -> std::io::Result<Option<crate::saved::Shelf>> {
    use std::path::{Path, PathBuf};

    use crate::renderer::Gfxstream;
    use crate::saved::{Shelf, about};

    let (Some(folder), Ok(processor)) = (&options.data, oe_whp::processor()) else { return Ok(None) };
    std::fs::create_dir_all(folder)?;
    // Everything that the guest would miss if it were different. The rest of the options is about this side alone.
    let seen = Options {
        fresh: false,
        room_gb: 0,
        log: None,
        adb_port: None,
        clipboard: false,
        pictures: None,
        control: options.control.as_ref().map(|_| String::new()),
        sound: false,
        trace: false,
        ..options.clone()
    };
    let mut files = vec![std::env::current_exe()?];
    files.extend(options.graphics.as_ref().map(|folder| Gfxstream::file(Path::new(folder))));
    files.extend([&options.adb_key, &options.kernel, &options.ramdisk].into_iter().flatten().map(PathBuf::from));
    files.extend(android.iter().flat_map(|android| android.image_files()));
    let made_of = files.iter().fold(format!("{seen:?}\n{processor}"), |all, file| all + "\n" + &about(file));
    let disks = android.map(|android| android.own_files().to_vec()).unwrap_or_default();
    Ok(Some(Shelf::new(folder.as_ref(), made_of, disks)))
}

/// Where the serial port's output goes: to our own output. A file there does not grow without end, because a
/// phone runs for days and has something to complain about every second.
#[cfg(windows)]
fn output() -> Box<dyn std::io::Write + Send> {
    use std::io::IsTerminal;
    let output = std::io::stdout();
    if output.is_terminal() { Box::new(output) } else { Box::new(Limited { output, left: OUTPUT_MOST }) }
}

#[cfg(windows)]
const OUTPUT_MOST: usize = 16 << 20;

/// Passes on so many bytes, and drops the rest.
#[cfg(any(windows, test))]
struct Limited<W> {
    output: W,
    left: usize,
}

#[cfg(any(windows, test))]
impl<W: std::io::Write> std::io::Write for Limited<W> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.left == 0 {
            return Ok(data.len());
        }
        let size = self.output.write(&data[..data.len().min(self.left)])?;
        self.left -= size;
        if self.left == 0 {
            self.output.write_all(b"\nopen-vmm: the rest of the serial port's output is left out\n")?;
        }
        Ok(size)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.output.flush()
    }
}

/// The sound device's way to what this PC plays on.
#[cfg(windows)]
#[derive(Default)]
struct PcSpeaker {
    bell: Option<std::sync::Arc<dyn crate::virtio::Bell>>,
    player: Option<oe_win::sound::Player>,
}

#[cfg(windows)]
impl crate::speaker::Speaker for PcSpeaker {
    fn attach(&mut self, bell: std::sync::Arc<dyn crate::virtio::Bell>) {
        self.bell = Some(bell);
    }

    fn open(&mut self, format: crate::speaker::Format) -> std::io::Result<()> {
        let bell = self.bell.clone().ok_or(std::io::ErrorKind::NotConnected)?;
        self.player = Some(oe_win::sound::Player::open(format.rate, format.channels, move || bell.ring())?);
        Ok(())
    }

    fn play(&mut self, samples: &[u8]) {
        if let Some(player) = &self.player {
            player.play(samples);
        }
    }

    fn waiting(&self) -> Option<usize> {
        self.player.as_ref()?.waiting()
    }

    fn close(&mut self) {
        self.player = None;
    }
}

#[cfg(not(windows))]
fn start(_: &Options) -> Result<(), String> {
    Err("machines run on Windows only; elsewhere this program is built to test its devices".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> Result<Options, String> {
        Options::parse(line.split_whitespace().map(str::to_string).collect())
    }

    #[test]
    fn a_log_has_an_end() {
        use std::io::Write;
        let mut limited = Limited { output: Vec::new(), left: 5 };
        limited.write_all(b"abc").unwrap();
        limited.write_all(b"defg").unwrap();
        limited.write_all(b"hij").unwrap();
        let output = String::from_utf8(limited.output).unwrap();
        assert!(output.starts_with("abcde\nopen-vmm: ") && output.ends_with("left out\n"), "{output:?}");
    }

    #[test]
    fn options_and_their_mistakes() {
        let options = parse("--kernel bzImage --processors 2 --memory 512 --append quiet").unwrap();
        assert_eq!((options.kernel.as_deref(), options.processors, options.memory_mb), (Some("bzImage"), 2, 512));
        assert_eq!((options.append.as_str(), options.ramdisk), ("quiet", None));
        assert_eq!(parse("--memory 512").unwrap_err(), "either --kernel or --android is needed");
        assert_eq!(parse("--android image").unwrap_err(), "--android needs --data");
        assert_eq!(parse("--android image --data d --pictures p").unwrap_err(), "--pictures needs --graphics");
        assert_eq!(parse("--android image --data device --control phone").unwrap().control.as_deref(), Some("phone"));
        assert_eq!(parse("--android image --kernel k").unwrap_err(), "--android brings its own kernel");
        assert_eq!(parse("--kernel").unwrap_err(), "--kernel needs a value");
        assert_eq!(parse("--kernel k --memory lots").unwrap_err(), "--memory needs a number, not \"lots\"");
        assert_eq!(parse("--cpus 2").unwrap_err(), "there is no option --cpus");
        assert_eq!(parse("--kernel k --screen 720x1280").unwrap().screen, (720, 1280));
        assert!(parse("--kernel k --sound").unwrap().sound);
        assert!(!options.fresh && parse("--kernel k --fresh").unwrap().fresh);
        assert!(!options.clipboard && parse("--kernel k --clipboard").unwrap().clipboard);
        for size in ["720", "0x5", "8193x1", "axb"] {
            assert_eq!(parse(&format!("--screen {size}")).unwrap_err(), format!("--screen needs a size like 1080x1920, not {size:?}"));
        }
    }
}
