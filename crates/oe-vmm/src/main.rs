//! `open-vmm`: runs one virtual machine until it switches itself off. See [`oe_vmm::cli`].

use std::process::ExitCode;

// Many laptops have a weak graphics card and a strong one. The drivers of both makers look into a program for these
// numbers, and give it the strong one. `build.rs` puts them where they look.
#[cfg(windows)]
#[allow(non_upper_case_globals)]
#[used]
#[unsafe(no_mangle)]
pub static NvOptimusEnablement: u32 = 1;
#[cfg(windows)]
#[allow(non_upper_case_globals)]
#[used]
#[unsafe(no_mangle)]
pub static AmdPowerXpressRequestHighPerformance: u32 = 1;

fn main() -> ExitCode {
    oe_vmm::cli::run(std::env::args().skip(1).collect())
}
