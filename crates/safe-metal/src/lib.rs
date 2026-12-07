//! Safe, higher-level bindings over [`objc2-metal`] for rendering on Apple
//! Silicon.
//!
//! Every call into Metal lives in this crate behind a checked API: buffer
//! offsets, texture regions and draw ranges are validated on the CPU before
//! they reach the GPU, encoders are always ended, and CPU-visible memory the
//! GPU may still be reading is guarded by [`command::FramesInFlight`]. The
//! public surface has no `unsafe fn` unless a check is impossible, and each
//! such function documents its contract under `# Safety`.
//!
//! The crate is empty on targets other than macOS.
//!
//! [`objc2-metal`]: https://docs.rs/objc2-metal

#![cfg(target_os = "macos")]
// Skeleton stage: module owners fill in the users of these fields; removed at integration.
#![allow(dead_code)]

pub mod blit;
pub mod buffer;
pub mod command;
pub mod depth_stencil;
pub mod device;
pub mod error;
pub mod iosurface;
pub mod library;
pub mod pipeline;
pub mod render;
pub mod ring;
pub mod sampler;
pub mod texture;

pub use error::{Error, Result};
