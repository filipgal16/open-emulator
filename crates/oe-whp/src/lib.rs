//! The Windows Hypervisor Platform behind a safe interface.
//!
//! Windows runs the virtual processors; this crate asks it to. A [`Partition`] is one virtual machine:
//! its memory and its processors. A [`Vcpu`] runs the guest until something needs an answer from us,
//! and that answer comes from an [`Outside`]: whatever the guest finds behind its ports, its device
//! addresses and the registers Windows does not know.
//!
//! The interrupt controller inside each processor (the local APIC) and its timer are Windows' own, so
//! waiting, timers and calls between processors never reach us.
//!
//! This crate and `oe-win` are the only ones that call Windows. On other systems it is empty.
#![cfg(windows)]

mod api;
mod event;
mod partition;
mod state;
mod vcpu;

pub use event::Event;
pub use partition::{Access, Config, Delivery, Doorbell, Interrupt, Partition};
pub use state::State;
pub use vcpu::{LongMode, Outside, Stop, Vcpu};

/// Why the hypervisor could not do what was asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The Windows feature "Windows Hypervisor Platform" is switched off.
    NotInstalled,
    /// The feature is there, but no hypervisor runs: virtualisation is off in the firmware, or Windows
    /// has not been restarted since the feature was switched on.
    NotRunning,
    /// This Windows is too old to have the named function.
    Missing(&'static str),
    /// A call failed.
    Call { name: &'static str, code: i32 },
    /// The guest used an instruction on a device that the hypervisor's library cannot take apart.
    Emulation { address: u64, status: u32 },
}

pub type Result<T> = std::result::Result<T, Error>;

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotInstalled => f.write_str("the Windows feature \"Windows Hypervisor Platform\" is switched off"),
            Self::NotRunning => f.write_str("no hypervisor is running: check that virtualisation is on in the firmware settings"),
            Self::Missing(name) => write!(f, "this version of Windows has no {name}"),
            Self::Call { name, code } => write!(f, "{name} failed (0x{code:08X})"),
            Self::Emulation { address, status } => {
                write!(f, "cannot emulate the instruction that touched 0x{address:X} (status 0x{status:X})")
            }
        }
    }
}

impl std::error::Error for Error {}

/// Turns a call's result code into a [`Result`].
fn check(name: &'static str, code: i32) -> Result<()> {
    if code < 0 { Err(Error::Call { name, code }) } else { Ok(()) }
}

/// Whether a virtual machine can run on this PC, and if not, why.
pub fn availability() -> Result<()> {
    let api = api::api()?;
    let present: i32 = capability(api, windows_sys::Win32::System::Hypervisor::WHvCapabilityCodeHypervisorPresent)?;
    if present != 0 { Ok(()) } else { Err(Error::NotRunning) }
}

/// What a guest knows of this PC's processor, and has to find again when it goes on after it was saved. An error if
/// this Windows cannot save one.
pub fn processor() -> Result<String> {
    use windows_sys::Win32::System::Hypervisor::*;
    api::saving()?;
    let api = api::api()?;
    let vendor: i32 = capability(api, WHvCapabilityCodeProcessorVendor)?;
    // How many numbers there are, and two of them.
    let features: [u64; 3] = capability(api, WHvCapabilityCodeProcessorFeaturesBanks)?;
    let wide: u64 = capability(api, WHvCapabilityCodeProcessorXsaveFeatures)?;
    // SAFETY: every 64-bit processor can be asked. Newer versions of Rust know that.
    #[allow(unused_unsafe)]
    let model = unsafe { std::arch::x86_64::__cpuid(1) }.eax;
    Ok(format!("processor {vendor} {model:X} {features:X?} {wide:X}"))
}

/// Reads one of the hypervisor's fixed facts. `T` is a plain number as wide as the fact.
fn capability<T: Default + Copy>(api: &api::Api, code: i32) -> Result<T> {
    let mut value = T::default();
    let mut written = 0;
    // SAFETY: the buffer is `value`, and its real size is passed along.
    let result = unsafe { (api.WHvGetCapability)(code, (&raw mut value).cast(), size_of::<T>() as u32, &mut written) };
    check("WHvGetCapability", result)?;
    Ok(value)
}
