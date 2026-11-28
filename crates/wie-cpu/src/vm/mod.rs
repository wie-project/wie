//! The Hypervisor.framework backend: a VM that runs translated guest code at
//! EL1, and the memory hand-off that lets the rest of the crate reach the same
//! pages.
//!
//! - [`hv`] is the machine: VM, vCPU, vectors, stage-1 tables, registers.
//! - [`Mirror`] is what makes [`crate::GuestMemory`] the memory authority,
//!   by projecting its pages into stage 1 with their real protections.
//! - [`VmCpu`] is the [`crate::CpuEngine`] over both: translated code runs in
//!   the VM, and anything the translator refuses is one iced step on the same
//!   memory.

pub mod cpu_engine;
pub mod hv;
pub mod mirror;

pub use cpu_engine::VmCpu;
pub use hv::{Exit, Registers, Vm, VmShared};
pub use mirror::Mirror;
