#![cfg(target_os = "macos")]
#![doc = include_str!("../README.md")]

pub mod argument;
pub mod blit;
pub mod buffer;
pub mod command;
pub mod compute;
pub mod depth_stencil;
pub mod device;
pub mod error;
pub mod heap;
pub mod iosurface;
pub mod library;
pub mod metal4;
pub mod pipeline;
pub mod query;
pub mod raytracing;
pub mod render;
pub mod ring;
pub mod sampler;
pub mod sync;
pub mod texture;

pub use error::{Error, Result};

/// Run `work`, then release what macOS frameworks autoreleased during it.
///
/// Every thread this program started itself needs this around each piece of its
/// work. Without it, objects such as command buffers live until the thread ends.
pub fn releasing<R>(work: impl FnOnce() -> R) -> R {
    objc2::rc::autoreleasepool(|_| work())
}
