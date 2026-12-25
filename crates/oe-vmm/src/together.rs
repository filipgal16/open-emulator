//! Several threads that share one large piece of work.

use std::panic::resume_unwind;
use std::sync::atomic::{AtomicUsize, Ordering};

/// More of them only get in each other's way: they all want the same memory and the same disk.
const THREADS_MOST: usize = 8;

/// Works on pieces 0 to `count`, each thread with a worker of its own. Returns what comes of them, in order, or an
/// error. After an error nobody begins with another piece.
pub fn together<T, E, W>(count: usize, worker: impl Fn() -> Result<W, E> + Sync) -> Result<Vec<T>, E>
where
    T: Send,
    E: Send,
    W: FnMut(usize) -> Result<T, E>,
{
    let next = AtomicUsize::new(0);
    let work = || {
        let mut worker = worker()?;
        let mut done = Vec::new();
        loop {
            let index = next.fetch_add(1, Ordering::Relaxed);
            if index >= count {
                return Ok(done);
            }
            match worker(index) {
                Ok(one) => done.push((index, one)),
                Err(error) => {
                    next.store(count, Ordering::Relaxed);
                    return Err(error);
                }
            }
        }
    };
    let threads = std::thread::available_parallelism().map_or(1, |threads| threads.get().min(THREADS_MOST)).min(count);
    let parts = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..threads).map(|_| scope.spawn(work)).collect();
        // One that broke has a mistake in it, which is no error to go on after.
        let end = |thread: std::thread::ScopedJoinHandle<'_, _>| thread.join().unwrap_or_else(|panic| resume_unwind(panic));
        threads.into_iter().map(end).collect::<Result<Vec<_>, E>>()
    })?;
    let mut all: Vec<_> = parts.into_iter().flatten().collect();
    all.sort_unstable_by_key(|(index, _)| *index);
    Ok(all.into_iter().map(|(_, one)| one).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_is_done_once_and_comes_back_in_order() {
        let square = || Ok::<_, ()>(|index| Ok(index * index));
        assert_eq!(together(1000, square), Ok((0..1000).map(|index| index * index).collect()));
        assert_eq!(together(0, square), Ok(Vec::new()));
        assert_eq!(together(3, || Err::<fn(usize) -> Result<(), _>, _>("no worker")), Err("no worker"));
    }

    #[test]
    fn an_error_ends_it() {
        let begun = AtomicUsize::new(0);
        let work = |index| {
            begun.fetch_add(1, Ordering::Relaxed);
            std::thread::sleep(std::time::Duration::from_micros(100));
            if index == 20 { Err("twenty") } else { Ok(()) }
        };
        assert_eq!(together(10_000, || Ok(work)), Err("twenty"));
        assert!(begun.load(Ordering::Relaxed) < 1000);
    }
}
