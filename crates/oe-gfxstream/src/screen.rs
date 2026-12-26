//! The phone's screen: every picture that Android shows, as pixels for our side.
//!
//! The library reads a picture back from the graphics card while the card already draws the next one. So what
//! it can hand over at once is the picture before the newest. Getting the newest one takes four times as much
//! of a processor's time, because it waits for the card. That is only worth it for the last picture before
//! the screen stands still, and for the first after a pause.
//!
//! Or the pictures [stay on the card](crate::card). Then there is nothing to wait for, and each is the newest.
//!
//! All of this is done by the [renderer](crate::renderer).

use std::cell::Cell;
use std::ffi::c_void;
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::card::{self, Canvas, Copied};
use crate::renderer::Renderer;
use crate::Error;

/// Takes the pictures.
pub trait Screen: Send {
    /// The place for the next picture: red, green, blue and alpha, a byte each, row by row from the top.
    fn place(&mut self) -> &mut [u8];
    /// The picture is there.
    fn show(&mut self);
    /// For pictures that stay on the graphics card.
    fn canvas(&mut self) -> Box<dyn Canvas>;
    /// The canvas has been [copied](Canvas::copy) to this place, or will be in a moment. False if it never is.
    fn show_copy(&mut self, place: usize) -> bool;
}

/// The library's number for the phone's own screen.
const SCREEN: u32 = 0;

/// Says that there is a new picture, and where.
#[derive(Default)]
struct News {
    posted: Mutex<Option<Place>>,
    bell: Condvar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// The library has it.
    Library,
    Canvas,
}

/// What to do about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Task {
    /// Get the newest one from the library.
    Newest,
    /// Get the one before that.
    BeforeNewest,
    /// Hand on what is on the canvas. If that cannot be done yet, it comes again.
    Copy,
}

thread_local! {
    /// Whether this thread is asking for the newest picture. The library announces that one a second time.
    static ASKING: Cell<bool> = const { Cell::new(false) };
}

unsafe extern "C" fn posted(news: *mut c_void, _: u32, _: i32, _: i32, _: i32, _: i32, _: i32, _: *mut u8) {
    if !ASKING.get() {
        // SAFETY: this is the address that `start` gave, and it never goes away.
        let news = unsafe { &*news.cast::<News>() };
        let place = if card::was_kept() { Place::Canvas } else { Place::Library };
        *news.posted.lock().unwrap_or_else(PoisonError::into_inner) = Some(place);
        news.bell.notify_one();
    }
}

/// Has every picture handed to `screen` from now on, on a thread of its own.
pub fn start(renderer: Renderer, (width, height): (u32, u32), density: u32, mut screen: Box<dyn Screen>) -> Result<(), Error> {
    let Renderer { this, table } = renderer;
    let news: &'static News = Box::leak(Box::default());
    card::begin(screen.canvas(), (width, height));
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
    card::end();
    let fetch = move |task| {
        if task == Task::Copy {
            match card::copy() {
                Copied::To(place) if !screen.show_copy(place) => card::give_up(),
                Copied::To(_) | Copied::Before => {}
                Copied::NotYet => return false,
            }
            return true;
        }
        if task == Task::Newest {
            ASKING.set(true);
            // SAFETY: the library gave us the function for this, and any thread may call it.
            unsafe { flush(SCREEN as i32) };
            ASKING.set(false);
        }
        let place = screen.place();
        // SAFETY: as above. It writes no more than it is told there is room for.
        unsafe { read(place.as_mut_ptr(), place.len() as u32, SCREEN) };
        screen.show();
        card::get_ready();
        true
    };
    std::thread::Builder::new().name("screen".to_string()).spawn(move || watch(news, fetch)).map_err(Error::Load)?;
    Ok(())
}

/// Pictures that come further apart than this are not a movement.
const PAUSE: Duration = Duration::from_millis(100);
/// How long until something is tried again that was not possible.
const SOON: Duration = Duration::from_millis(1);

/// Does what there is to do, with `fetch`, which says whether it is done.
fn watch(news: &News, mut fetch: impl FnMut(Task) -> bool) {
    // Nothing was shown before the first picture, so that one comes after a pause.
    let mut last = None::<Instant>;
    let mut gap = PAUSE;
    // What is still to be done if no other picture comes, and when.
    let mut later = None::<(Task, Duration)>;
    // Where the last one was. The library's one before the newest is an old one if the canvas had it.
    let mut place = Place::Canvas;
    loop {
        let patience = later.map_or(Duration::MAX, |(_, patience)| patience);
        let posted = news.posted.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut posted, _) =
            news.bell.wait_timeout_while(posted, patience, |posted| posted.is_none()).unwrap_or_else(PoisonError::into_inner);
        let new = posted.take();
        drop(posted);
        if new.is_some() {
            gap = last.replace(Instant::now()).map_or(PAUSE, |last| last.elapsed());
        }
        let before = new.map_or(place, |new| std::mem::replace(&mut place, new));
        let task = match new {
            Some(Place::Canvas) => Task::Copy,
            Some(Place::Library) if gap < PAUSE && before == Place::Library => Task::BeforeNewest,
            Some(Place::Library) => Task::Newest,
            None => later.map_or(Task::Newest, |(task, _)| task),
        };
        let is_done = fetch(task);
        later = match task {
            // While pictures keep coming, each brings the one before it. When the next is overdue, there is none.
            Task::BeforeNewest => Some((Task::Newest, (gap * 2).clamp(PAUSE / 4, PAUSE))),
            // Whoever looks at them is behind. That may take a moment, or as long as the window is out of sight.
            Task::Copy if !is_done => Some((Task::Copy, if new.is_some() { SOON } else { (patience * 2).min(PAUSE) })),
            Task::Copy | Task::Newest => None,
        };
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::channel;

    use super::*;

    fn tell(news: &News, place: Place) {
        *news.posted.lock().unwrap() = Some(place);
        news.bell.notify_one();
    }

    #[test]
    fn pictures_on_the_card_are_handed_on_as_soon_as_there_is_room() {
        let news: &'static News = Box::leak(Box::default());
        let (sender, fetched) = channel();
        let (answer, answers) = channel();
        std::thread::spawn(move || watch(news, |task| sender.send(task).is_ok() && answers.recv().unwrap_or(true)));
        let next = |is_done: bool| {
            let task = fetched.recv_timeout(Duration::from_secs(5)).unwrap();
            answer.send(is_done).unwrap();
            task
        };
        tell(news, Place::Canvas);
        for _ in 0..4 {
            assert_eq!(next(false), Task::Copy);
        }
        assert_eq!(next(true), Task::Copy, "until it is done");
        assert!(fetched.recv_timeout(PAUSE * 2).is_err(), "and then no more");
        // At once after a picture on the card, the library's one before the newest would be an old one.
        tell(news, Place::Canvas);
        assert_eq!(next(true), Task::Copy);
        tell(news, Place::Library);
        assert_eq!(next(true), Task::Newest);
        tell(news, Place::Library);
        assert_eq!(next(true), Task::BeforeNewest);
        // What was still to be done is not, once there is a new one.
        tell(news, Place::Canvas);
        assert_eq!(next(false), Task::Copy);
        tell(news, Place::Library);
        while next(true) == Task::Copy {}
        assert!(fetched.recv_timeout(PAUSE * 2).is_err());
    }

    #[test]
    fn the_newest_picture_is_fetched_when_the_screen_stands_still() {
        let news: &'static News = Box::leak(Box::default());
        let (sender, fetched) = channel();
        std::thread::spawn(move || watch(news, |task| sender.send(task).is_ok()));
        let post = || tell(news, Place::Library);
        let next = || fetched.recv_timeout(Duration::from_secs(5)).unwrap();
        post();
        assert_eq!(next(), Task::Newest, "the first after a pause");
        for _ in 0..5 {
            post();
            assert_eq!(next(), Task::BeforeNewest, "one of a movement");
        }
        assert_eq!(next(), Task::Newest, "the last one, without a new post");
        assert!(fetched.recv_timeout(PAUSE * 2).is_err(), "nothing more to fetch");
    }
}
