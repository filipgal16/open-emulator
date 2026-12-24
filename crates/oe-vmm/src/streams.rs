//! Carries what programs on this PC say over a TCP connection to a device of ours, and back, on two threads.

use std::io::{Read, Result, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};

/// How much is read at once, and how many such pieces may wait for the guest.
const PIECE: usize = 64 << 10;
const PIECES_WAITING: usize = 8;

/// What came in. Without a sender, the other side has closed.
pub type Incoming = Receiver<Vec<u8>>;
/// What is to go out. The connection closes when this is dropped, after the last of it.
pub type Outgoing = Sender<Vec<u8>>;

/// Starts to carry. `came` is called whenever there is something new in [`Incoming`], the end included, and
/// `sent` with the size of whatever has gone out.
pub fn carry(
    stream: &TcpStream,
    came: impl Fn() + Send + 'static,
    sent: impl Fn(usize) + Send + 'static,
) -> Result<(Incoming, Outgoing)> {
    let (mut from_windows, mut to_windows) = (stream.try_clone()?, stream.try_clone()?);
    let (sender, incoming) = sync_channel(PIECES_WAITING);
    let (outgoing, receiver) = channel::<Vec<u8>>();
    let named = |name: &str| std::thread::Builder::new().name(name.to_string());
    named("from Windows").spawn(move || {
        read_all(&mut from_windows, sender, &came);
        // Now there is no sender. Wake the device to see it.
        came();
    })?;
    named("to Windows").spawn(move || {
        while let Ok(data) = receiver.recv() {
            if to_windows.write_all(&data).is_err() {
                break;
            }
            sent(data.len());
        }
        let _ = to_windows.shutdown(Shutdown::Both);
    })?;
    Ok((incoming, outgoing))
}

fn read_all(stream: &mut TcpStream, sender: SyncSender<Vec<u8>>, came: &impl Fn()) {
    let mut buffer = vec![0; PIECE];
    while let Ok(size @ 1..) = stream.read(&mut buffer) {
        if sender.send(buffer[..size].to_vec()).is_err() {
            return;
        }
        came();
    }
}
