//! Safe, higher-level bindings over Apple's media frameworks (AVFoundation,
//! VideoToolbox, AudioToolbox, CoreMedia) for WIE.
//!
//! Like `safe-metal`, this crate depends on no `wie-*` crate and is where every
//! media-framework `unsafe` lives: each call's preconditions are established
//! directly above it, so callers see only safe functions over plain Rust data.
#![cfg(target_os = "macos")]

pub mod audio;
pub mod capture;
pub mod video;
