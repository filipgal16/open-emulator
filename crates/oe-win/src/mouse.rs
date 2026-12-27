//! The mouse taken for a game that looks around with it: held in one place, with every move it makes
//! handed on, however far it goes.

use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, MOUSE_VIRTUAL_DESKTOP, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT, RIDEV_INPUTSINK, RIDEV_REMOVE,
    RIM_TYPEMOUSE, RegisterRawInputDevices,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    ClipCursor, CreateWindowExW, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, GetSystemMetrics, HWND_MESSAGE, MSG, PM_REMOVE, PeekMessageW,
    PostThreadMessageW, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN, SetCursorPos, WM_INPUT, WM_QUIT,
};

use crate::Hwnd;

/// A mouse can say a thousand times a second that it moved; a game looks a hundred times at most.
const REST: Duration = Duration::from_millis(4);
/// The mouse among the kinds of device Windows knows.
const GENERIC_DESKTOP: u16 = 1;
const MOUSE: u16 = 2;

/// The mouse, for as long as this is held. Dropping it puts the pointer back where it was.
pub struct MouseGrab {
    thread: u32,
    task: Option<JoinHandle<()>>,
    before: POINT,
}

impl MouseGrab {
    /// Holds the pointer at this place of the window, in physical pixels, and tells `moved` how far
    /// the mouse goes, right and down, from a thread of its own. `None` when Windows does not let it.
    pub fn start(window: Hwnd, x: i32, y: i32, moved: impl Fn(i32, i32) + Send + 'static) -> Option<MouseGrab> {
        let mut before = POINT { x: 0, y: 0 };
        let mut at = POINT { x, y };
        // SAFETY: plain calls with places that live as long as the calls.
        unsafe {
            if GetCursorPos(&raw mut before) == 0 || ClientToScreen(window.0 as HWND, &raw mut at) == 0 {
                return None;
            }
        }
        let (started, thread) = mpsc::channel();
        let task = std::thread::Builder::new()
            .name("mouse".into())
            .spawn(move || {
                // SAFETY: the window belongs to this thread, which destroys it.
                unsafe {
                    let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
                    let sink = CreateWindowExW(0, class.as_ptr(), std::ptr::null(), 0, 0, 0, 0, 0, HWND_MESSAGE, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null());
                    let listening = !sink.is_null() && listen(RIDEV_INPUTSINK, sink);
                    let _ = started.send(listening.then(|| GetCurrentThreadId()));
                    if listening {
                        hand_on(moved);
                        listen(RIDEV_REMOVE, std::ptr::null_mut());
                    }
                    if !sink.is_null() {
                        DestroyWindow(sink);
                    }
                }
            })
            .ok()?;
        let thread = thread.recv().ok().flatten()?;
        let place = RECT { left: at.x, top: at.y, right: at.x + 1, bottom: at.y + 1 };
        // SAFETY: as above.
        unsafe {
            SetCursorPos(at.x, at.y);
            ClipCursor(&raw const place);
        }
        Some(MouseGrab { thread, task: Some(task), before })
    }
}

impl Drop for MouseGrab {
    fn drop(&mut self) {
        // SAFETY: plain calls; the thread runs until it gets this message.
        unsafe {
            ClipCursor(std::ptr::null());
            SetCursorPos(self.before.x, self.before.y);
            PostThreadMessageW(self.thread, WM_QUIT, 0, 0);
        }
        if let Some(task) = self.task.take() {
            let _ = task.join();
        }
    }
}

unsafe fn listen(how: u32, window: HWND) -> bool {
    let mouse = RAWINPUTDEVICE { usUsagePage: GENERIC_DESKTOP, usUsage: MOUSE, dwFlags: how, hwndTarget: window };
    // SAFETY: one device, of the size said.
    unsafe { RegisterRawInputDevices(&raw const mouse, 1, size_of::<RAWINPUTDEVICE>() as u32) != 0 }
}

/// Hands on the mouse's moves until this thread is told to end.
fn hand_on(moved: impl Fn(i32, i32)) {
    // Where a mouse that says places instead of distances was last.
    let mut last = None;
    // SAFETY: `message` is a place for one message, and each is this thread's own.
    unsafe {
        let mut message: MSG = std::mem::zeroed();
        while GetMessageW(&raw mut message, std::ptr::null_mut(), 0, 0) > 0 {
            let mut sum = (0, 0);
            loop {
                if message.message == WM_INPUT {
                    let (dx, dy) = distance(message.lParam as HRAWINPUT, &mut last);
                    sum = (sum.0 + dx, sum.1 + dy);
                }
                DispatchMessageW(&raw const message);
                // Not the end of it all, which `GetMessageW` has to see.
                if PeekMessageW(&raw mut message, std::ptr::null_mut(), WM_INPUT, WM_INPUT, PM_REMOVE) == 0 {
                    break;
                }
            }
            if sum != (0, 0) {
                moved(sum.0, sum.1);
            }
            std::thread::sleep(REST);
        }
    }
}

unsafe fn distance(input: HRAWINPUT, last: &mut Option<(i32, i32)>) -> (i32, i32) {
    // SAFETY: `raw` has room for what is asked for, and is only read as a mouse's when it is one.
    unsafe {
        let mut raw: RAWINPUT = std::mem::zeroed();
        let mut size = size_of::<RAWINPUT>() as u32;
        let got = GetRawInputData(input, RID_INPUT, (&raw mut raw).cast(), &raw mut size, size_of::<RAWINPUTHEADER>() as u32);
        if got == u32::MAX || raw.header.dwType != RIM_TYPEMOUSE {
            return (0, 0);
        }
        let mouse = raw.data.mouse;
        if mouse.usFlags & MOUSE_MOVE_ABSOLUTE == 0 {
            return (mouse.lLastX, mouse.lLastY);
        }
        // Over a remote desktop, say: a place, in 65536 parts of the screen.
        let (wide, high) = if mouse.usFlags & MOUSE_VIRTUAL_DESKTOP != 0 { (SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN) } else { (SM_CXSCREEN, SM_CYSCREEN) };
        let place = |part: i32, whole: i32| (i64::from(part) * i64::from(GetSystemMetrics(whole)) / 65536) as i32;
        let at = (place(mouse.lLastX, wide), place(mouse.lLastY, high));
        let before = last.replace(at).unwrap_or(at);
        (at.0 - before.0, at.1 - before.1)
    }
}
