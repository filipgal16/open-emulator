//! The virtual PC that Android runs in.
//!
//! `design/own-emulator.md` is the plan this follows. Everything here is plain Rust that never calls
//! the operating system, so it is tested on any machine. The exceptions exist only on Windows: [`machine`]
//! joins the pieces to the hypervisor (`oe-whp`), and [`renderer`] to the graphics card (`oe-gfxstream`).

/// Writes down what went wrong. The app takes the last such line for the reason why the machine ended.
///
/// If there is no room for it, as on a full disk, the machine goes on. `eprintln!` would end it.
macro_rules! say {
    ($($message:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), "open-vmm: {}", format_args!($($message)*));
    }};
}

/// Writes down what happened when, for the developer.
macro_rules! note {
    ($($message:tt)*) => {{
        use std::io::Write as _;
        let after = $crate::START.elapsed().as_secs_f32();
        let _ = writeln!(std::io::stderr(), "open-vmm after {after:.1} s: {}", format_args!($($message)*));
    }};
}

/// Tells the developer about something the guest tried that this machine does not have.
macro_rules! trace {
    ($($message:tt)*) => {
        if $crate::TRACE.load(std::sync::atomic::Ordering::Relaxed) {
            say!("no answer to {}", format_args!($($message)*));
        }
    };
}

/// Whether to say on the error output what the guest asked for in vain.
pub static TRACE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// When the program began.
pub static START: std::sync::LazyLock<std::time::Instant> = std::sync::LazyLock::new(std::time::Instant::now);

pub mod acpi;
pub mod adb;
pub mod aml;
pub mod android;
pub mod boot;
pub mod bus;
pub mod cli;
pub mod clock;
pub mod control;
pub mod cpuid;
pub mod disk;
pub mod goldfish;
pub mod hda;
pub mod ioapic;
pub mod layout;
#[cfg(windows)]
pub mod machine;
pub mod memory;
pub mod net;
pub mod pci;
pub mod power;
pub mod record;
#[cfg(windows)]
pub mod renderer;
pub mod saved;
pub mod serial;
pub mod services;
pub mod speaker;
pub mod streams;
mod together;
pub mod virtio;
