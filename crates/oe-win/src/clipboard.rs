//! The Windows clipboard, as text.
//!
//! A thread of its own has a window that is never seen. Windows tells that window when the clipboard changes, so
//! nothing has to look again and again. Texts go out and come in with Unix line ends.
//!
//! Password managers mark what they copy as not to be picked up by other programs. Such a text is not read.

use std::io::{Error, Result};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use windows_sys::Win32::Foundation::{GlobalFree, HANDLE, HWND};
use windows_sys::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardOwner,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, GetMessageW, HWND_MESSAGE, MSG, PostMessageW, WM_APP, WM_CLIPBOARDUPDATE,
};

use crate::Hwnd;
use crate::system::wide;

/// The format of text in UTF-16.
const TEXT: u32 = 13;
/// There is a text to put on the clipboard.
const PUT: u32 = WM_APP;
/// Another program may have the clipboard open. How often we try, and how long we wait in between.
const TRIES: u32 = 20;
const PAUSE: Duration = Duration::from_millis(10);

/// A text on its way to the clipboard. A newer one replaces it.
type Next = Arc<Mutex<Option<String>>>;

/// Watches the clipboard, and puts texts on it. It lasts as long as the program.
pub struct Watcher {
    window: Hwnd,
    next: Next,
}

impl Watcher {
    /// Puts a text on the clipboard, soon: this does not wait for it.
    pub fn put(&self, text: &str) {
        let mut next = self.next.lock().unwrap_or_else(PoisonError::into_inner);
        if next.replace(text.to_string()).is_none() {
            // SAFETY: posting is allowed from any thread, and the window lasts as long as the program.
            unsafe { PostMessageW(self.window.0 as HWND, PUT, 0, 0) };
        }
    }
}

/// Starts to watch. `copied` hears what is on the clipboard now, and then after every change by another
/// program: the text, or `None` if there is none that may be passed on. A text of more than `most` bytes, counted
/// with Android's line ends, may be given as `None`: so a huge one is never copied.
pub fn watch(most: usize, copied: impl Fn(Option<String>) + Send + 'static) -> Result<Watcher> {
    let next = Next::default();
    let theirs = next.clone();
    let (ready, started) = channel();
    std::thread::Builder::new().name("clipboard".to_string()).spawn(move || match window() {
        Ok(window) => {
            let _ = ready.send(Ok(Hwnd(window as isize)));
            serve(window, &theirs, most, copied);
        }
        Err(error) => {
            let _ = ready.send(Err(error));
        }
    })?;
    let window = started.recv().map_err(Error::other)??;
    Ok(Watcher { window, next })
}

/// A window for messages only, which Windows tells about the clipboard.
fn window() -> Result<HWND> {
    let class = wide("STATIC");
    // SAFETY: the class is one of Windows' own, its name ends in a zero, and all else may be empty.
    let window = unsafe {
        let (none, nothing) = (std::ptr::null_mut(), std::ptr::null());
        CreateWindowExW(0, class.as_ptr(), std::ptr::null(), 0, 0, 0, 0, 0, HWND_MESSAGE, none, none, nothing)
    };
    // SAFETY: the window is this thread's.
    if window.is_null() || unsafe { AddClipboardFormatListener(window) } == 0 {
        return Err(Error::last_os_error());
    }
    Ok(window)
}

fn serve(window: HWND, next: &Next, most: usize, copied: impl Fn(Option<String>)) {
    copied(read(window, most));
    let mut message = MSG::default();
    // SAFETY: the message is ours to be filled in.
    while unsafe { GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) } > 0 {
        match message.message {
            PUT => {
                // On its own line, so that the lock is free while we write, which can take long.
                let text = next.lock().unwrap_or_else(PoisonError::into_inner).take();
                if let Some(text) = text {
                    write(window, &text);
                }
            }
            // What we put there ourselves is no news.
            // SAFETY: asking is always allowed.
            WM_CLIPBOARDUPDATE if unsafe { GetClipboardOwner() } != window => copied(read(window, most)),
            _ => {}
        }
    }
}

/// The clipboard, open for us. It closes when this is dropped.
struct Open;

impl Open {
    fn new(window: HWND) -> Option<Self> {
        for _ in 0..TRIES {
            // SAFETY: the window is this thread's.
            if unsafe { OpenClipboard(window) } != 0 {
                return Some(Self);
            }
            std::thread::sleep(PAUSE);
        }
        None
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: opened by `new`.
        unsafe { CloseClipboard() };
    }
}

/// The number that a format has by its name.
fn format(name: &str) -> u32 {
    // SAFETY: the name ends in a zero.
    unsafe { RegisterClipboardFormatW(wide(name).as_ptr()) }
}

/// Looks at the content in a format, if the clipboard has it. The clipboard must be open.
fn content<T>(format: u32, look: impl FnOnce(*const u8, usize) -> T) -> Option<T> {
    // SAFETY: the clipboard is open, so what it hands out stays until it is closed. A handle that is not
    // memory is refused by `GlobalLock`.
    unsafe {
        let handle: HANDLE = GetClipboardData(format);
        if handle.is_null() {
            return None;
        }
        let start = GlobalLock(handle);
        if start.is_null() {
            return None;
        }
        let result = look(start.cast(), GlobalSize(handle));
        GlobalUnlock(handle);
        Some(result)
    }
}

/// Whether the program that copied asks others to leave it alone. The clipboard must be open.
fn private() -> bool {
    // SAFETY: asking is always allowed.
    let has = |name| unsafe { IsClipboardFormatAvailable(format(name)) } != 0;
    if has("ExcludeClipboardContentFromMonitorProcessing") || has("Clipboard Viewer Ignore") {
        return true;
    }
    // This one is a number, where 0 means no. If it cannot be read, we take it for a no.
    let history = "CanIncludeInClipboardHistory";
    // SAFETY: `size` says how many bytes there are.
    let allowed = |start: *const u8, size| size >= 4 && unsafe { start.cast::<u32>().read_unaligned() } != 0;
    has(history) && content(format(history), allowed) != Some(true)
}

fn read(window: HWND, most: usize) -> Option<String> {
    let _open = Open::new(window)?;
    if private() {
        return None;
    }
    content(TEXT, |start, size| {
        // SAFETY: the memory is `size` bytes, and memory from `GlobalAlloc` is aligned for any number.
        let units = unsafe { std::slice::from_raw_parts(start.cast::<u16>(), size / 2) };
        text_of(units, most)
    })?
}

/// The text up to the zero that ends it, unless it is sure to be longer than `most` bytes.
fn text_of(units: &[u16], most: usize) -> Option<String> {
    // Every unit becomes a byte or more, and Android's line ends can at most halve their number.
    let longest = most.saturating_mul(2);
    let units = &units[..units.len().min(longest.saturating_add(1))];
    let end = units.iter().position(|unit| *unit == 0).unwrap_or(units.len());
    (end <= longest).then(|| unix(&String::from_utf16_lossy(&units[..end])))
}

fn write(window: HWND, text: &str) {
    let units = wide(windows(text));
    let Some(_open) = Open::new(window) else { return };
    // SAFETY: the memory is as large as what is copied into it. Once the clipboard has taken it, it is no longer
    // ours; until then we free it.
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, size_of_val(&units[..]));
        if memory.is_null() {
            return;
        }
        let start = GlobalLock(memory);
        if !start.is_null() {
            std::ptr::copy_nonoverlapping(units.as_ptr(), start.cast(), units.len());
            GlobalUnlock(memory);
            if EmptyClipboard() != 0 && !SetClipboardData(TEXT, memory).is_null() {
                return;
            }
        }
        GlobalFree(memory);
    }
}

/// With the line ends of Android.
fn unix(text: &str) -> String {
    text.replace("\r\n", "\n")
}

/// With the line ends of Windows.
fn windows(text: &str) -> String {
    unix(text).replace('\n', "\r\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_ends_are_converted() {
        assert_eq!(windows("ä\n\nb\r\nc 🎉"), "ä\r\n\r\nb\r\nc 🎉");
        assert_eq!(unix("ä\r\n\r\nb\nc 🎉"), "ä\n\nb\nc 🎉");
    }

    #[test]
    fn a_huge_text_is_not_read() {
        assert_eq!(text_of(&[13, 10, 13, 10, 0, 7], 2).as_deref(), Some("\n\n"));
        assert_eq!(text_of(&[97; 4], 2).as_deref(), Some("aaaa"));
        assert_eq!(text_of(&[97; 5], 2), None);
    }

    /// Changes the clipboard of whoever runs it, so it only runs when asked for. It puts the old text back.
    #[test]
    #[ignore = "uses the real clipboard"]
    fn the_real_clipboard() {
        let (sender, heard) = channel();
        let watcher = watch(100, move |text| sender.send(text).unwrap()).unwrap();
        let next = || heard.recv_timeout(Duration::from_secs(5)).expect("to hear of the clipboard");
        let before = next();

        // Another watcher plays the other program.
        let other = watch(100, |_| {}).unwrap();
        other.put("Grüße 🎉\nzwei");
        assert_eq!(next().as_deref(), Some("Grüße 🎉\nzwei"));
        // Its own texts are no news to it.
        watcher.put("mine");
        assert!(heard.recv_timeout(Duration::from_millis(500)).is_err());

        other.put(&before.unwrap_or_default());
        next();
    }
}
