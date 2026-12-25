//! The phone's screen: every picture that Android shows, as pixels for our side.
//!
//! The library reads a picture back from the graphics card while the card already draws the next one. So what
//! it can hand over at once is the picture before the newest. Getting the newest one takes four times as much
//! of a processor's time, because it waits for the card. That is only worth it for the last picture before
//! the screen stands still, and for the first after a pause.
//!
//! All of this is done by the [renderer](crate::renderer).

use std::cell::Cell;
use std::ffi::c_void;
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::Error;
use crate::renderer::Renderer;

/// Takes the pictures.
pub trait Screen: Send {
    /// The place for the next picture: red, green, blue and alpha, a byte each, row by row from the top.
    fn place(&mut self) -> &mut [u8];
    /// The picture is there.
    fn show(&mut self);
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
pub fn start(renderer: Renderer, (width, height): (u32, u32), density: u32, mut screen: Box<dyn Screen>) -> Result<(), Error> {
    let Renderer { this, table } = renderer;
    let news: &'static News = Box::leak(Box::default());
    // SAFETY: the table is the one we know, so these are the functions it is said to have. `news` stays.
    let (read, flush) = unsafe {
        if !(table.reads_ahead)(this) {
            return Err(Error::Unknown("way to read pictures from this graphics card"));
        }
        // It only tells about the pictures of a display that it knows.
        (table.set_display)(this, SCREEN, 0, 0, width, height, density, true);
        (table.call_with_pictures)(this, posted, std::ptr::from_ref(news).cast(), false, SCREEN);
        ((table.reader)(this), (table.flusher)(this))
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
    // Nothing was shown before the first picture, so that one comes after a pause.
    let mut last = None::<Instant>;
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
            gap = last.replace(Instant::now()).map_or(PAUSE, |last| last.elapsed());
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
