//! The virtual PC that Android runs in.
//!
//! `design/own-emulator.md` is the plan this follows. Everything here is plain Rust that never calls
//! the operating system, so it is tested on any machine. The exceptions exist only on Windows: [`machine`]
//! joins the pieces to the hypervisor (`oe-whp`), and [`renderer`] to the graphics card (`oe-gfxstream`).

/// Tells the developer about something the guest tried that this machine does not have.
macro_rules! trace {
    ($($message:tt)*) => {
        if $crate::TRACE.load(std::sync::atomic::Ordering::Relaxed) {
            eprintln!("open-vmm: no answer to {}", format_args!($($message)*));
        }
    };
}

/// Whether to say on the error output what the guest asked for in vain.
pub static TRACE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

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
