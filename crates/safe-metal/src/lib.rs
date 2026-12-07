#![cfg(target_os = "macos")]
#![doc = include_str!("../README.md")]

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
