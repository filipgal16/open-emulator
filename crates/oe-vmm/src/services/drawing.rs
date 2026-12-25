//! What programs in the guest need besides the drawing itself.

use std::sync::Arc;

use crate::goldfish::Renderer;
use crate::record::{Kept, Record};
use crate::services::Service;

/// Gives a program the number under which the renderer keeps what it makes. The channel stays open for as
/// long as the program runs.
pub struct Program {
    renderer: Arc<dyn Renderer>,
    /// None until the program asks.
    number: Option<u64>,
}

impl Program {
    pub fn new(renderer: Arc<dyn Renderer>) -> Self {
        Self { renderer, number: None }
    }
}

/// The renderer still knows the number: it saves what it keeps under it.
impl Kept for Program {
    fn keep(&mut self, record: &mut Record) {
        self.number.keep(record);
    }
}

impl Service for Program {
    /// Whatever the program says, it is ready to hear its number.
    fn hear(&mut self, _: &[u8], answer: &mut Vec<u8>) -> bool {
        let number = *self.number.get_or_insert_with(|| self.renderer.begin_program());
        answer.extend(number.to_le_bytes());
        true
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        if let Some(number) = self.number {
            self.renderer.end_program(number);
        }
    }
}

/// Watches over one picture. Everybody in the guest who uses the picture holds on to its channel, so when
/// the channel closes, nobody does any more.
pub struct Picture {
    renderer: Arc<dyn Renderer>,
    picture: Option<u32>,
}

impl Picture {
    pub fn new(renderer: Arc<dyn Renderer>) -> Self {
        Self { renderer, picture: None }
    }
}

impl Kept for Picture {
    fn keep(&mut self, record: &mut Record) {
        self.picture.keep(record);
    }
}

impl Service for Picture {
    /// The guest says which picture, once.
    fn hear(&mut self, data: &[u8], _: &mut Vec<u8>) -> bool {
        let number = data.try_into().map(u32::from_le_bytes).ok();
        self.picture = self.picture.or(number);
        number.is_some()
    }
}

impl Drop for Picture {
    fn drop(&mut self) {
        if let Some(picture) = self.picture {
            self.renderer.free_picture(picture);
        }
    }
}
