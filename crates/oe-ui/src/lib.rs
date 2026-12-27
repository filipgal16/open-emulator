//! The open-emulator desktop app, in iced.

pub mod app;
mod direct3d;
pub mod icons;
pub mod keys;
pub mod mapping;
pub mod only_one;
mod paint;
pub mod probe;
pub mod screen;
pub mod theme;
pub mod views;

pub use direct3d::use_direct3d;
