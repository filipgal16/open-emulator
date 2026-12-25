//! Queries that survive a save.
//!
//! A program asks the graphics card whether anything of what it draws can be seen, and gets the answer a little
//! later. The library forgets all queries in a save. One from before that has the answer "yes": then the program
//! draws rather too much than too little. When it is used again, it gets a new one of the driver's.

use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::gles::theirs;
use crate::notes;
use crate::numbers::{Numbers, Thing};

static QUERIES: Mutex<Numbers> = Mutex::new(Numbers::new());

pub fn queries() -> MutexGuard<'static, Numbers> {
    QUERIES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Asks which query is under way.
const CURRENT: u32 = 0x8865;

pub unsafe extern "C" fn generate(count: i32, numbers: *mut u32) {
    // SAFETY: passed on to the caller, here and in all functions below: they get what the library's would get.
    unsafe {
        (theirs().generate_queries)(count, numbers);
        if count > 0 && !numbers.is_null() {
            for number in std::slice::from_raw_parts_mut(numbers, count as usize).iter_mut().filter(|number| **number != 0) {
                *number = queries().add((*number).into()) as u32;
            }
        }
    }
}

pub unsafe extern "C" fn delete(count: i32, numbers: *const u32) {
    if count > 0 && !numbers.is_null() {
        // SAFETY: as above.
        let numbers = unsafe { std::slice::from_raw_parts(numbers, count as usize) };
        let known: Vec<u32> = numbers.iter().filter_map(|number| queries().remove((*number).into())).map(|query| query as u32).collect();
        // SAFETY: as above.
        unsafe { (theirs().delete_queries)(known.len() as i32, known.as_ptr()) };
    }
}

pub unsafe extern "C" fn begin(kind: u32, number: u32) {
    let query = queries().get(number.into());
    // SAFETY: as above.
    unsafe {
        let query = match query {
            Thing::Known(query) => query as u32,
            Thing::Old => {
                let mut query = 0;
                (theirs().generate_queries)(1, &mut query);
                queries().renew(number.into(), query.into());
                query
            }
        };
        (theirs().begin_query)(kind, query);
    }
    notes::query_begins(kind, number);
}

pub unsafe extern "C" fn end(kind: u32) {
    notes::query_ends(kind);
    // SAFETY: as above.
    unsafe { (theirs().end_query)(kind) };
}

pub unsafe extern "C" fn is_query(number: u32) -> u8 {
    let query = queries().get(number.into());
    match query {
        // SAFETY: as above.
        Thing::Known(query) => unsafe { (theirs().is_query)(query as u32) },
        Thing::Old => 1,
    }
}

/// Asks about a kind of queries.
pub unsafe extern "C" fn ask_kind(kind: u32, question: u32, answer: *mut i32) {
    // SAFETY: as above. The answer is a single number.
    unsafe {
        (theirs().ask_kind)(kind, question, answer);
        if question == CURRENT && !answer.is_null() {
            // The driver begins to count anew in every context. So its number alone does not tell which one of ours.
            let query = *answer as u32 as u64;
            let noted = notes::query(kind).map(u64::from).filter(|number| queries().get(*number) == Thing::Known(query));
            *answer = noted.or_else(|| queries().find(query)).unwrap_or(0) as i32;
        }
    }
}

/// Asks about one query: whether the answer is there, or what it is.
pub unsafe extern "C" fn ask(number: u32, question: u32, answer: *mut u32) {
    let query = queries().get(number.into());
    match query {
        // SAFETY: as above.
        Thing::Known(query) => unsafe { (theirs().ask_query)(query as u32, question, answer) },
        Thing::Old if !answer.is_null() => {
            // SAFETY: as above. The answer is a single number. "Yes" is right for both questions.
            unsafe { answer.write(1) };
        }
        Thing::Old => {}
    }
}
