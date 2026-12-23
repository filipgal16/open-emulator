//! The command line of `open-vmm`.

use std::process::ExitCode;

const USAGE: &str = "\
Runs a virtual machine until it switches itself off.

Usage: open-vmm --kernel <file> [options]
       open-vmm --android <folder> --data <folder> [options]

  --android <folder>   the Android system image to start, as Google ships it
  --data <folder>      where this device keeps what it writes
  --room <n>           how many GB the user has on a new device (default 6)
  --log <file>         where Android's log goes
  --adb-port <n>       offer Android to every adb on this PC, on this port
  --adb-key <file>     your adb's public key (adbkey.pub), for images that ask who is calling
  --graphics <folder>  draw, with the graphics library of Google's emulator in this folder
  --screen <w>x<h>     the size of Android's screen (default 1080x1920)
  --density <n>        how many of its points make an inch (default 420)
  --pictures <name>    show its pictures to another program, through shared memory of this name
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
    pub room_gb: u64,
    pub log: Option<String>,
    pub adb_port: Option<u16>,
    pub adb_key: Option<String>,
    pub graphics: Option<String>,
    pub screen: (u32, u32),
    pub density: u32,
    pub pictures: Option<String>,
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
                "--room" => options.room_gb = number(&option, &value()?)?,
                "--log" => options.log = Some(value()?),
                "--adb-port" => options.adb_port = Some(number(&option, &value()?)?),
                "--adb-key" => options.adb_key = Some(value()?),
                "--graphics" => options.graphics = Some(value()?),
                "--screen" => options.screen = size(&option, &value()?)?,
                "--density" => options.density = number(&option, &value()?)?,
                "--pictures" => options.pictures = Some(value()?),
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

/// Runs the program. The exit code is 0 when the guest switched itself off, 2 for a mistake on the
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
    match start(&options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(problem) => {
            eprintln!("open-vmm: {problem}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
fn start(options: &Options) -> Result<(), String> {
    use std::io::{Read, Write};
    use std::sync::Arc;
    use std::time::Instant;

    use oe_win::pictures::Maker;

    use crate::adb;
    use crate::android::{self, Android, Ready, Screen};
    use crate::boot::Linux;
    use crate::bus::lock;
    use crate::goldfish::Renderer;
    use crate::machine::{Graphics, Machine, Spec};
    use crate::power::Ending;
    use crate::renderer::Gfxstream;
    use crate::services;
    use crate::virtio::Device;
    use crate::virtio::console::Console;
    use crate::virtio::rng::Random;
    use crate::virtio::vsock::Vsock;
    use crate::virtio::wifi::{self, Wifi};

    crate::TRACE.store(options.trace, std::sync::atomic::Ordering::Relaxed);
    let start = Instant::now();
    let mut graphics = None;
    let read = |path: &String| std::fs::read(path).map_err(|error| format!("cannot read {path}: {error}"));
    let Ready { kernel, ramdisk, command_line, disks: mut devices } = match (&options.android, &options.data) {
        (Some(image), Some(data)) => {
            let adb_key = options.adb_key.as_ref().map(read).transpose()?.map(|key| String::from_utf8_lossy(&key).into_owned());
            let (width, height) = options.screen;
            let screen = options.graphics.as_ref().map(|_| Screen { width, height, density: options.density });
            let android = Android { image: image.into(), data: data.into(), room: options.room_gb << 30, adb_key, screen };
            let mut ready = android.prepare().map_err(|error| error.to_string())?;
            ready.command_line = format!("{} {}", ready.command_line, options.append);
            let log: Box<dyn Write + Send> = match &options.log {
                Some(path) => Box::new(std::fs::File::create(path).map_err(|error| format!("cannot write {path}: {error}"))?),
                None => Box::new(std::io::sink()),
            };
            let console: Box<dyn Device> = Box::new(Console::new(vec![Box::new(std::io::sink()), log]));
            ready.disks.push((android::FREE_SLOT, console));
            let renderer = match &options.graphics {
                Some(folder) => {
                    let started = Gfxstream::start(folder.as_ref(), options.screen).map_err(|error| error.to_string())?;
                    if let Some(name) = &options.pictures {
                        let pictures = Maker::new(name, width, height).map_err(|error| format!("cannot share pictures: {error}"))?;
                        started.show_on(options.screen, options.density, pictures).map_err(|error| error.to_string())?;
                    }
                    Some(Arc::new(started) as Arc<dyn Renderer>)
                }
                None => None,
            };
            let mut properties = screen.map(|screen| screen.properties()).unwrap_or_default();
            properties.push(("net.wifi_mac_prefix".to_string(), wifi::RADIO.to_string()));
            let services = services::directory(renderer.clone(), properties, move || {
                eprintln!("open-vmm: Android has started after {:.1} s", start.elapsed().as_secs_f32());
            });
            graphics = renderer.map(|renderer| Graphics { renderer, services: services.clone() });
            let (vsock, caller) = Vsock::new(services);
            ready.disks.push((android::FREE_SLOT + 2, Box::new(vsock)));
            let wifi = Wifi::new(Box::new(oe_win::system::name_server));
            ready.disks.push((android::FREE_SLOT + 3, Box::new(wifi)));
            if let Some(port) = options.adb_port {
                adb::offer(port, caller).map_err(|error| format!("cannot listen on port {port}: {error}"))?;
            }
            ready
        }
        _ => Ready {
            kernel: options.kernel.as_ref().map(read).transpose()?.unwrap_or_default(),
            ramdisk: options.ramdisk.as_ref().map(read).transpose()?.unwrap_or_default(),
            command_line: options.append.clone(),
            disks: Vec::new(),
        },
    };
    devices.push((android::FREE_SLOT + 1, Box::new(Random)));
    let machine = Machine::new(Spec {
        processors: options.processors,
        memory: options.memory_mb.saturating_mul(1 << 20),
        linux: Linux { kernel: &kernel, ramdisk: &ramdisk, command_line: &command_line },
        serial: Box::new(std::io::stdout()),
        devices,
        graphics,
    })
    .map_err(|error| error.to_string())?;

    let serial = machine.serial();
    // Never joined: it waits for the keyboard, and ends with the program.
    std::thread::spawn(move || {
        let mut typed = [0; 256];
        while let Ok(count @ 1..) = std::io::stdin().read(&mut typed) {
            lock(&serial).receive(&typed[..count]);
        }
    });
    match machine.run() {
        Ending::PowerOff => Ok(()),
        Ending::Restart => Err("the guest asked for a restart".to_string()),
        Ending::Stopped => Err("the machine was stopped".to_string()),
        Ending::Broken(problem) => Err(problem),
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
    fn options_and_their_mistakes() {
        let options = parse("--kernel bzImage --processors 2 --memory 512 --append quiet").unwrap();
        assert_eq!((options.kernel.as_deref(), options.processors, options.memory_mb), (Some("bzImage"), 2, 512));
        assert_eq!((options.append.as_str(), options.ramdisk), ("quiet", None));
        assert_eq!(parse("--memory 512").unwrap_err(), "either --kernel or --android is needed");
        assert_eq!(parse("--android image").unwrap_err(), "--android needs --data");
        assert_eq!(parse("--android image --data d --pictures p").unwrap_err(), "--pictures needs --graphics");
        assert_eq!(parse("--android image --kernel k").unwrap_err(), "--android brings its own kernel");
        assert_eq!(parse("--kernel").unwrap_err(), "--kernel needs a value");
        assert_eq!(parse("--kernel k --memory lots").unwrap_err(), "--memory needs a number, not \"lots\"");
        assert_eq!(parse("--cpus 2").unwrap_err(), "there is no option --cpus");
        assert_eq!(parse("--kernel k --screen 720x1280").unwrap().screen, (720, 1280));
        for size in ["720", "0x5", "8193x1", "axb"] {
            assert_eq!(parse(&format!("--screen {size}")).unwrap_err(), format!("--screen needs a size like 1080x1920, not {size:?}"));
        }
    }
}
