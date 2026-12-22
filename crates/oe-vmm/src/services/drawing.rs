//! What programs in the guest need besides the drawing itself.

use std::sync::Arc;

use crate::goldfish::Renderer;
use crate::services::Service;

/// Gives a program the number under which the renderer keeps what it makes. The channel stays open for as
/// long as the program runs.
pub struct Program {
    renderer: Arc<dyn Renderer>,
    number: u64,
}

impl Program {
    pub fn new(renderer: Arc<dyn Renderer>) -> Self {
        let number = renderer.begin_program();
        Self { renderer, number }
    }
}

impl Service for Program {
    /// Whatever the program says, it is ready to hear its number.
    fn hear(&mut self, _: &[u8], answer: &mut Vec<u8>) -> bool {
        answer.extend(self.number.to_le_bytes());
        true
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        self.renderer.end_program(self.number);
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
