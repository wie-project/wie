//! The harness's view of the library VM.
//!
//! The machine itself lives in `wie_cpu::vm::hv`, because the backend needs it
//! too; this module only keeps the harness's `crate::hv::…` paths working, so
//! the two are known to be the same code and cannot drift apart.

pub(crate) use wie_cpu::vm::hv::*;
