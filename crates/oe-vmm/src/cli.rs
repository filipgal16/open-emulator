//! The command line of `open-vmm`.

use std::process::ExitCode;

const USAGE: &str = "\
Runs a virtual machine until it switches itself off.

Usage: open-vmm --kernel <file> [options]

  --kernel <file>      the Linux kernel to start (a bzImage)
  --ramdisk <file>     the files it starts with (an initramfs)
  --append <text>      the kernel's command line
  --processors <n>     how many processors the machine has (default 4)
  --memory <n>         its memory in MB (default 2048)
  --trace              say what the guest asked for that this machine does not have

The machine's serial port is this window: what the guest writes appears here.
";

/// What the command line asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub kernel: String,
    pub ramdisk: Option<String>,
    pub append: String,
    pub processors: u32,
    pub memory_mb: u64,
    pub trace: bool,
}

impl Options {
    /// Reads the command line; the error is a sentence for the user.
    pub fn parse(arguments: Vec<String>) -> Result<Self, String> {
        let mut options = Self { kernel: String::new(), ramdisk: None, append: String::new(), processors: 4, memory_mb: 2048, trace: false };
        let mut arguments = arguments.into_iter();
        while let Some(option) = arguments.next() {
            let mut value = || arguments.next().ok_or_else(|| format!("{option} needs a value"));
            match option.as_str() {
                "--kernel" => options.kernel = value()?,
                "--ramdisk" => options.ramdisk = Some(value()?),
                "--append" => options.append = value()?,
                "--processors" => options.processors = number(&option, &value()?)?,
                "--memory" => options.memory_mb = number(&option, &value()?)?,
                "--trace" => options.trace = true,
                _ => return Err(format!("there is no option {option}")),
            }
        }
        if options.kernel.is_empty() { Err("--kernel is missing".to_string()) } else { Ok(options) }
    }
}

fn number<T: std::str::FromStr>(option: &str, value: &str) -> Result<T, String> {
    value.parse().map_err(|_| format!("{option} needs a number, not {value:?}"))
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
    use std::io::Read;

    use crate::boot::Linux;
    use crate::bus::lock;
    use crate::machine::{Machine, Spec};
    use crate::power::Ending;

    crate::TRACE.store(options.trace, std::sync::atomic::Ordering::Relaxed);
    let read = |path: &String| std::fs::read(path).map_err(|error| format!("cannot read {path}: {error}"));
    let kernel = read(&options.kernel)?;
    let ramdisk = options.ramdisk.as_ref().map(read).transpose()?.unwrap_or_default();
    let machine = Machine::new(Spec {
        processors: options.processors,
        memory: options.memory_mb.saturating_mul(1 << 20),
        linux: Linux { kernel: &kernel, ramdisk: &ramdisk, command_line: &options.append },
        serial: Box::new(std::io::stdout()),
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
        assert_eq!((options.kernel.as_str(), options.processors, options.memory_mb), ("bzImage", 2, 512));
        assert_eq!((options.append.as_str(), options.ramdisk), ("quiet", None));
        assert_eq!(parse("--memory 512").unwrap_err(), "--kernel is missing");
        assert_eq!(parse("--kernel").unwrap_err(), "--kernel needs a value");
        assert_eq!(parse("--kernel k --memory lots").unwrap_err(), "--memory needs a number, not \"lots\"");
        assert_eq!(parse("--cpus 2").unwrap_err(), "there is no option --cpus");
    }
}
