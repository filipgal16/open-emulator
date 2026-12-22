//! A Windows event: what a [doorbell](crate::Doorbell) sets and a device's thread waits for.

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};

use windows_sys::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject};

/// Set from any thread, or by the guest; waiting for it clears it.
pub struct Event(OwnedHandle);

impl Event {
    pub fn new() -> std::io::Result<Self> {
        // SAFETY: no name and no attributes; the result is checked.
        let handle = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: a new handle that nobody else has.
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(handle) }))
    }

    pub fn set(&self) {
        // SAFETY: the handle is an event and open. It cannot fail then.
        unsafe { SetEvent(self.0.as_raw_handle()) };
    }

    pub fn wait(&self) {
        // SAFETY: as above.
        unsafe { WaitForSingleObject(self.0.as_raw_handle(), INFINITE) };
    }
}

impl AsRawHandle for Event {
    fn as_raw_handle(&self) -> RawHandle {
        self.0.as_raw_handle()
    }
}
