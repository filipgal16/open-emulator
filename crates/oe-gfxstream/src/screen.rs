//! The phone's screen: every picture that Android shows, as pixels for our side.
//!
//! The library reads a picture back from the graphics card while the card already draws the next one. So what
//! it can hand over at once is the picture before the newest. Getting the newest one takes four times as much
//! of a processor's time, because it waits for the card. That is only worth it for the last picture before
//! the screen stands still, and for the first after a pause.
//!
//! All of this is C++ as well: an object of the class `Renderer`, reached like the one in [`hooks`](crate::hooks).

use std::cell::Cell;
use std::ffi::c_void;
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::Error;
use crate::api::Api;
use crate::hooks::{Hooks, Object, Other, has_table};

/// Takes the pictures.
pub trait Screen: Send {
    /// The place for the next picture: red, green, blue and alpha, a byte each, row by row from the top.
    fn place(&mut self) -> &mut [u8];
    /// The picture is there.
    fn show(&mut self);
}

type Posted = unsafe extern "C" fn(*mut c_void, u32, i32, i32, i32, i32, i32, *mut u8);
type Read = unsafe extern "C" fn(*mut u8, u32, u32);
type Flush = unsafe extern "C" fn(i32);

/// The order is that of the library's `Renderer.h`.
#[repr(C)]
struct Table {
    before: [Other; 10],
    call_with_pictures: unsafe extern "C" fn(*mut Object, Posted, *const News, bool, u32),
    listeners: [Other; 2],
    reads_ahead: unsafe extern "C" fn(*mut Object) -> bool,
    reader: unsafe extern "C" fn(*mut Object) -> Read,
    flusher: unsafe extern "C" fn(*mut Object) -> Flush,
    between: [Other; 10],
    set_display: unsafe extern "C" fn(*mut Object, u32, i32, i32, u32, u32, u32, bool) -> i32,
    after: [Other; 22],
}

/// The library's number for the phone's own screen.
const SCREEN: u32 = 0;

/// Says that there is a new picture.
#[derive(Default)]
struct News {
    posted: Mutex<bool>,
    bell: Condvar,
}

thread_local! {
    /// Whether this thread is asking for the newest picture. The library announces that one a second time.
    static ASKING: Cell<bool> = const { Cell::new(false) };
}

unsafe extern "C" fn posted(news: *mut c_void, _: u32, _: i32, _: i32, _: i32, _: i32, _: i32, _: *mut u8) {
    if !ASKING.get() {
        // SAFETY: this is the address that `start` gave, and it never goes away.
        let news = unsafe { &*news.cast::<News>() };
        *news.posted.lock().unwrap_or_else(PoisonError::into_inner) = true;
        news.bell.notify_one();
    }
}

/// Has every picture handed to `screen` from now on, on a thread of its own.
pub fn start(api: &Api, hooks: &Hooks, (width, height): (u32, u32), density: u32, mut screen: Box<dyn Screen>) -> Result<(), Error> {
    let object = hooks.renderer(width, height);
    // SAFETY: the object came from the library just now.
    if object.is_null() || !unsafe { has_table(object, size_of::<Table>() / size_of::<Other>(), api.module) } {
        return Err(Error::Unknown("table of the screen's functions in the order we know"));
    }
    let news: &'static News = Box::leak(Box::default());
    // SAFETY: the table is the one we know, so these are the functions it is said to have. `news` stays.
    let (read, flush) = unsafe {
        let table = &**object.cast::<*const Table>();
        if !(table.reads_ahead)(object) {
            return Err(Error::Unknown("way to read pictures from this graphics card"));
        }
        // It only tells about the pictures of a display that it knows.
        (table.set_display)(object, SCREEN, 0, 0, width, height, density, true);
        (table.call_with_pictures)(object, posted, news, false, SCREEN);
        ((table.reader)(object), (table.flusher)(object))
    };
    let fetch = move |newest: bool| {
        if newest {
            ASKING.set(true);
            // SAFETY: the library gave us the function for this, and any thread may call it.
            unsafe { flush(SCREEN as i32) };
            ASKING.set(false);
        }
        let place = screen.place();
        // SAFETY: as above. It writes no more than it is told there is room for.
        unsafe { read(place.as_mut_ptr(), place.len() as u32, SCREEN) };
        screen.show();
    };
    std::thread::Builder::new().name("screen".to_string()).spawn(move || watch(news, fetch)).map_err(Error::Load)?;
    Ok(())
}

/// Pictures that come further apart than this are not a movement.
const PAUSE: Duration = Duration::from_millis(100);

fn watch(news: &News, mut fetch: impl FnMut(bool)) {
    let mut last = Instant::now();
    let mut gap = PAUSE;
    // Whether what was fetched last is the picture before the newest.
    let mut behind = false;
    loop {
        // While pictures keep coming, each brings the one before it. When the next is overdue, there is none.
        let patience = if behind { (gap * 2).clamp(PAUSE / 4, PAUSE) } else { Duration::MAX };
        let posted = news.posted.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut posted, _) =
            news.bell.wait_timeout_while(posted, patience, |posted| !*posted).unwrap_or_else(PoisonError::into_inner);
        let is_new = std::mem::take(&mut *posted);
        drop(posted);
        if is_new {
            gap = last.elapsed();
            last = Instant::now();
        }
        behind = is_new && gap < PAUSE;
        fetch(!behind);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::channel;

    use super::*;

    #[test]
    fn the_newest_picture_is_fetched_when_the_screen_stands_still() {
        let news: &'static News = Box::leak(Box::default());
        let (sender, fetched) = channel();
        std::thread::spawn(move || watch(news, |newest| sender.send(newest).unwrap()));
        let post = || {
            *news.posted.lock().unwrap() = true;
            news.bell.notify_one();
        };
        let next = || fetched.recv_timeout(Duration::from_secs(5)).unwrap();
        std::thread::sleep(PAUSE);
        post();
        assert!(next(), "the first after a pause");
        for _ in 0..5 {
            post();
            assert!(!next(), "one of a movement");
        }
        assert!(next(), "the last one, without a new post");
        assert!(fetched.recv_timeout(PAUSE * 2).is_err(), "nothing more to fetch");
    }
}
