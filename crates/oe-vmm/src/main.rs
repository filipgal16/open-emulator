//! `open-vmm`: runs one virtual machine until it switches itself off. See [`oe_vmm::cli`].

use std::process::ExitCode;

fn main() -> ExitCode {
    oe_vmm::cli::run(std::env::args().skip(1).collect())
}
