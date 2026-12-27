//! Keeping the PC awake while it does something long that nobody touches it for.

#[cfg(windows)]
pub use oe_win::system::KeepAwake;

#[cfg(not(windows))]
pub struct KeepAwake;

#[cfg(not(windows))]
impl KeepAwake {
    pub fn new(_why: &str) -> Option<KeepAwake> {
        None
    }
}
