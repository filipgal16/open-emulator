//! Offers the guest's adb on a port of this PC, where adb's own server looks for emulators.

use std::io::Result;
use std::net::{Ipv4Addr, TcpListener};

use crate::virtio::vsock::Caller;

/// Where Android's side listens.
const GUEST_PORT: u32 = 5555;

/// Listens on `port`, for programs on this PC only, until the program ends.
pub fn offer(port: u16, caller: Caller) -> Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
    std::thread::Builder::new().name("adb".to_string()).spawn(move || {
        for stream in listener.incoming().flatten() {
            caller.call(GUEST_PORT, stream);
        }
    })?;
    Ok(())
}
