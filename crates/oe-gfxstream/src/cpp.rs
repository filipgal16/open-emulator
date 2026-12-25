//! Objects of C++, as Microsoft's compiler lays them out: the first word of each points to a table of its
//! functions. The library hands some to us, and takes others from us.

use std::ffi::c_void;
use std::ops::Range;
use std::sync::atomic::AtomicU32;

use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use crate::Error;

#[repr(C)]
pub struct Object<T> {
    table: *const T,
}

/// A function in a table that we have no use for.
pub type Other = usize;

/// An object of the library's that stays for good, with a table that we know.
pub struct Known<T: 'static> {
    pub this: *mut Object<T>,
    pub table: &'static T,
}

impl<T> Clone for Known<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for Known<T> {}

// SAFETY: only for the two objects we use, whose functions any thread may call.
unsafe impl<T> Send for Known<T> {}
// SAFETY: as above.
unsafe impl<T> Sync for Known<T> {}

impl<T> Known<T> {
    /// Refuses an object whose table does not have exactly as many functions as `T`.
    ///
    /// # Safety
    /// The object is null or one of the library's that is never freed, and `module` is the library.
    pub unsafe fn new(this: *mut Object<T>, module: usize) -> Result<Self, Error> {
        let length = size_of::<T>() / size_of::<Other>();
        // SAFETY: the object starts with the address of its table, and the table lies in the library.
        let is_known = !this.is_null() && unsafe { is_table((*this).table.cast(), length, module) };
        if !is_known {
            return Err(Error::Unknown("table of functions in the order we know"));
        }
        // SAFETY: looked at just above. The library is never unloaded.
        Ok(Self { this, table: unsafe { &*(*this).table } })
    }
}

/// Where the library's code lies: all of its first section.
///
/// # Safety
/// `module` is a loaded library.
pub unsafe fn code(module: usize) -> Range<usize> {
    // SAFETY: a loaded library starts with its headers, which say where the parts of it are.
    unsafe {
        let read = |offset: usize| ((module + offset) as *const u32).read_unaligned() as usize;
        let headers = read(0x3C);
        // The first section begins after 24 bytes of one header and the whole of the next.
        let first = headers + 24 + (read(headers + 20) & 0xFFFF);
        let start = module + read(first + 12);
        start..start + read(first + 8)
    }
}

/// Whether there are exactly so many functions in a row.
///
/// # Safety
/// The table lies in the library, which is `module`.
pub unsafe fn is_table(table: *const usize, length: usize, module: usize) -> bool {
    // SAFETY: one more entry than we expect is read: behind the table is other data of the library's.
    let (entries, code) = unsafe { (std::slice::from_raw_parts(table, length + 1), code(module)) };
    entries[..length].iter().all(|entry| code.contains(entry)) && !code.contains(&entries[length])
}

/// The words at an address, as far as there is anything at all.
pub fn peek(place: usize, length: usize) -> Vec<usize> {
    let mut words = vec![0; length];
    let mut size = 0;
    // SAFETY: there is room for all of it. Windows looks whether the address is one.
    unsafe { ReadProcessMemory(GetCurrentProcess(), place as *const c_void, words.as_mut_ptr().cast(), size_of_val(&words[..]), &mut size) };
    words.truncate(size / size_of::<usize>());
    words
}

/// Whether this is a function of the library's with this name. Many know theirs, to complain with it.
///
/// # Safety
/// `module` is the library.
pub unsafe fn is_named(function: usize, name: &str, module: usize) -> bool {
    // SAFETY: only what lies in the library is looked at, all of which can be read.
    unsafe {
        let headers = module + ((module + 0x3C) as *const u32).read_unaligned() as usize;
        let end = module + ((headers + 24 + 56) as *const u32).read_unaligned() as usize;
        mentioned(function, module).any(|text| {
            (module..end - name.len()).contains(&text)
                && std::slice::from_raw_parts(text as *const u8, name.len() + 1).strip_suffix(&[0]) == Some(name.as_bytes())
        })
    }
}

/// Whether a function of the library's uses something at this address.
///
/// # Safety
/// `module` is the library.
pub unsafe fn mentions(function: usize, address: usize, module: usize) -> bool {
    // SAFETY: passed on to the caller.
    unsafe { mentioned(function, module) }.any(|mentioned| mentioned == address)
}

/// The addresses that the beginning of a function uses, among many that mean nothing. Its code holds the distances.
///
/// # Safety
/// `module` is the library.
unsafe fn mentioned(function: usize, module: usize) -> impl Iterator<Item = usize> {
    /// Functions complain first of all.
    const START: usize = 1024;
    // SAFETY: only what lies in the library's code is read.
    let there = |place: usize| (place + 4).wrapping_add_signed(unsafe { (place as *const i32).read_unaligned() } as isize);
    let code = unsafe { code(module) };
    // Some do nothing but jump to another one.
    const JUMP: u8 = 0xE9;
    let is_jump = code.contains(&function) && unsafe { (function as *const u8).read() } == JUMP;
    let function = if is_jump { there(function + 1) } else { function };
    let is_inside = code.contains(&function) && code.contains(&(function + START + 4));
    (if is_inside { function..function + START } else { 0..0 }).map(there)
}

/// A `std::function`. What it calls is an object too, its target.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Function {
    room: [u64; 7],
    target: *mut Target,
}

/// What every target begins with.
#[repr(C)]
pub struct Target {
    table: *const c_void,
}

/// The table of a target that is called as an `F`.
#[repr(C)]
pub struct TargetTable<F> {
    copy: unsafe extern "C" fn(*mut Target, *mut c_void) -> *mut Target,
    move_to: unsafe extern "C" fn(*mut Target, *mut c_void) -> *mut Target,
    call: F,
    kind: unsafe extern "C" fn(*mut Target) -> *const c_void,
    delete: unsafe extern "C" fn(*mut Target, bool),
    get: unsafe extern "C" fn(*mut Target) -> *const c_void,
}

impl<F> TargetTable<F> {
    /// For a target of ours. However often the library copies a function of ours, there is only one target, and
    /// only we delete it.
    pub const fn new(call: F) -> Self {
        unsafe extern "C" fn same(target: *mut Target, _: *mut c_void) -> *mut Target {
            target
        }
        unsafe extern "C" fn nothing(_: *mut Target) -> *const c_void {
            std::ptr::null()
        }
        unsafe extern "C" fn stay(_: *mut Target, _: bool) {}
        Self { copy: same, move_to: same, call, kind: nothing, delete: stay, get: nothing }
    }

    pub const fn target(&'static self) -> Target {
        Target { table: std::ptr::from_ref(self).cast() }
    }
}

impl Function {
    pub const EMPTY: Self = Self { room: [0; 7], target: std::ptr::null_mut() };

    /// A function that calls something of ours, which begins with a [`Target`].
    pub fn of(target: *mut Target) -> Self {
        Self { target, ..Self::EMPTY }
    }

    /// What there is to call, if there is something, and the first argument for it. The others are passed by
    /// address.
    ///
    /// # Safety
    /// The function is one of the library's that it has not deleted yet, and `F` is how it is called.
    pub unsafe fn parts<F: Copy>(&self) -> Option<(F, *mut Target)> {
        // SAFETY: a target begins with the address of its table, and the caller vouches for its type.
        let table = unsafe { self.target.as_ref()?.table.cast::<TargetTable<F>>().as_ref()? };
        Some((table.call, self.target))
    }
}

/// A `std::string`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Text {
    /// The characters, or where they are if there are more than fit in here.
    room: [u64; 2],
    size: usize,
    capacity: usize,
}

impl Text {
    pub const EMPTY: Self = Self { room: [0; 2], size: 0, capacity: 15 };

    /// # Safety
    /// It is empty, or the library has filled it in and has not freed it yet.
    pub unsafe fn read(&self) -> String {
        let start = if self.capacity < size_of_val(&self.room) { self.room.as_ptr().cast() } else { self.room[0] as *const u8 };
        // SAFETY: that is where the characters are.
        String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(start, self.size) }).into_owned()
    }
}

/// A `std::shared_ptr` to something of ours that stays for good.
#[repr(C)]
pub struct Shared<T: 'static> {
    object: &'static T,
    users: &'static Users,
}

/// Counts who has a pointer. It starts so high that the library never gets to the point of deleting anything.
#[repr(C)]
struct Users {
    table: &'static [unsafe extern "C" fn(); 4],
    owners: AtomicU32,
    watchers: AtomicU32,
}

impl<T> Shared<T> {
    pub fn new(object: &'static T) -> Self {
        unsafe extern "C" fn nothing() {}
        const MANY: u32 = 1 << 30;
        let users = Users { table: &[nothing; 4], owners: MANY.into(), watchers: MANY.into() };
        Self { object, users: Box::leak(Box::new(users)) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_is_read_wherever_it_is() {
        const LONG: &str = "more than there is room for";
        let texts = [
            Text::EMPTY,
            Text { room: [u64::from_le_bytes(*b"a card\0\0"), 0], size: 6, capacity: 15 },
            Text { room: [LONG.as_ptr() as u64, 0], size: LONG.len(), capacity: 31 },
        ];
        // SAFETY: each is as the library fills them in.
        assert_eq!(texts.map(|text| unsafe { text.read() }), ["", "a card", LONG]);
    }
}
