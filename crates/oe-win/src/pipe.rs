//! Named pipes: how one program gives orders to another that it may have started long ago.

use std::fs::File;
use std::io::{Error, ErrorKind, Result};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    WaitNamedPipeW,
};

use crate::system::wide;

/// How much may wait on its way, in either direction.
const ROOM: u32 = 64 << 10;

/// The path of the pipe with this name. A caller opens it like a file.
pub fn path(name: &str) -> String {
    format!(r"\\.\pipe\{name}")
}

/// Whether somebody listens under this name. They do not notice the question.
pub fn exists(name: &str) -> bool {
    let name = wide(path(name));
    // SAFETY: the name ends in a zero. It waits a millisecond at most.
    let free = unsafe { WaitNamedPipeW(name.as_ptr(), 1) } != 0;
    free || Error::last_os_error().raw_os_error() != Some(ERROR_FILE_NOT_FOUND as i32)
}

/// Whether a call failed only because everybody else's calls were being taken: worth another try.
pub fn is_busy(error: &Error) -> bool {
    error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
}

/// Whoever has this waits for callers under a name.
pub struct Listener {
    name: String,
    /// The end that the next caller gets. There always is one, so that nobody is turned away.
    next: OwnedHandle,
}

impl Listener {
    /// Fails with [`ErrorKind::AlreadyExists`] if another program listens under this name.
    pub fn new(name: &str) -> Result<Self> {
        let next = end(name, FILE_FLAG_FIRST_PIPE_INSTANCE).map_err(|error| match error.raw_os_error() {
            Some(code) if code == ERROR_ACCESS_DENIED as i32 => ErrorKind::AlreadyExists.into(),
            _ => error,
        })?;
        Ok(Self { name: name.to_string(), next })
    }

    /// Waits for the next caller. A caller's file takes turns: while one thread reads from it, Windows lets no
    /// other write to it.
    pub fn accept(&mut self) -> Result<File> {
        // SAFETY: the handle is a pipe's, and stays open during the call.
        let connected = unsafe { ConnectNamedPipe(self.next.as_raw_handle(), null_mut()) } != 0;
        let error = Error::last_os_error();
        let caller = std::mem::replace(&mut self.next, end(&self.name, 0)?);
        // The caller may have come before we asked, and may even be gone again. What it said can still be read then.
        let was_there = [ERROR_PIPE_CONNECTED, ERROR_NO_DATA].iter().any(|&code| error.raw_os_error() == Some(code as i32));
        if connected || was_there { Ok(File::from(caller)) } else { Err(error) }
    }
}

/// Our end of a new pipe.
fn end(name: &str, first: u32) -> Result<OwnedHandle> {
    // Only for the user that this program runs as, and only from this PC.
    let rights = wide("D:P(A;;GA;;;OW)");
    let name = wide(path(name));
    let mut security =
        SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: null_mut(), bInheritHandle: 0 };
    // SAFETY: the texts end in a zero, and the descriptor is freed once, after its only use.
    unsafe {
        let descriptor = &raw mut security.lpSecurityDescriptor;
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(rights.as_ptr(), SDDL_REVISION_1, descriptor, null_mut()) == 0 {
            return Err(Error::last_os_error());
        }
        let mode = PIPE_TYPE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
        let handle =
            CreateNamedPipeW(name.as_ptr(), PIPE_ACCESS_DUPLEX | first, mode, PIPE_UNLIMITED_INSTANCES, ROOM, ROOM, 0, &security);
        let error = Error::last_os_error();
        LocalFree(security.lpSecurityDescriptor);
        if handle == INVALID_HANDLE_VALUE { Err(error) } else { Ok(OwnedHandle::from_raw_handle(handle)) }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};

    use super::*;

    #[test]
    fn callers_are_heard_and_answered() {
        let name = format!("oe-pipe-test-{}", std::process::id());
        let call = || File::options().read(true).write(true).open(path(&name));
        assert_eq!(call().unwrap_err().kind(), ErrorKind::NotFound);
        assert!(!exists(&name));
        let mut listener = Listener::new(&name).unwrap();
        assert!(exists(&name));
        assert_eq!(Listener::new(&name).err().map(|error| error.kind()), Some(ErrorKind::AlreadyExists));

        // The first speaks, and has gone before anybody listens. What it said is heard all the same.
        call().unwrap().write_all(b"gone").unwrap();
        let mut heard = Vec::new();
        listener.accept().unwrap().read_to_end(&mut heard).unwrap();
        assert_eq!(heard, b"gone");
        // The next two are there at once.
        std::thread::scope(|threads| {
            let answers: Vec<_> = (0..2u8)
                .map(|number| {
                    threads.spawn(move || {
                        // Between two callers there is a moment without a free end.
                        let mut pipe = loop {
                            if let Ok(pipe) = File::options().read(true).write(true).open(path(&format!("oe-pipe-test-{}", std::process::id()))) {
                                break pipe;
                            }
                            std::thread::yield_now();
                        };
                        pipe.write_all(&[number]).unwrap();
                        let mut answer = [0];
                        pipe.read_exact(&mut answer).unwrap();
                        (number, answer[0])
                    })
                })
                .collect();
            for _ in 0..2 {
                let (mut caller, mut byte) = (listener.accept().unwrap(), [0]);
                caller.read_exact(&mut byte).unwrap();
                caller.write_all(&[byte[0] + 10]).unwrap();
                assert_eq!(caller.read(&mut byte).unwrap_or(0), 0, "it has hung up");
            }
            for answer in answers {
                let (number, answer) = answer.join().unwrap();
                assert_eq!(answer, number + 10);
            }
        });
    }
}
