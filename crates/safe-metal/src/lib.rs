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
