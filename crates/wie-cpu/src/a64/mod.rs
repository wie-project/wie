//! Ahead-of-time x86-64 → AArch64 translation for code that runs inside a
//! Hypervisor.framework VM (`docs/architecture/redesign-plan.md`, phase 1).
//!
//! The emitted code assumes what the VM provides and a macOS process does not:
//! guest virtual addresses are the machine's virtual addresses (one guest access
//! is one load or store), and x86 memory ordering is on (`ACTLR_EL1.EnTSO`).
//!
//! # Register map
//!
//! | x86 | AArch64 |
//! | --- | --- |
//! | `rax`..`r15`, in encoding order | `x0`..`x15`, never spilled |
//! | CF ZF SF OF | `!C` `Z` `N` `V` |
//! | — | `x16`, `x17`, `x19` scratch; `sp` is the shadow return stack |
//!
//! Carry is stored **inverted**, the convention of AArch64 `subs`, so `cmp`
//! needs no fix-up. Producers with the other convention add a `cfinv`, and only
//! when the flags are live. PF and AF are not tracked: reading them is a
//! translation error.
//!
//! # `call` and `ret`
//!
//! `call` stores the x86 return address on the guest stack, then uses `bl`. The
//! callee saves the host and x86 return addresses on `sp`. `ret` uses the host
//! `ret` if the guest stack still holds the same address, and exits otherwise.
//!
//! # Host interface
//!
//! Code starts at offset 0 with `sp` and the guest registers set. It ends in
//! `hvc #1` after the outermost `ret`, or `hvc #2` if a guest changed a return
//! address. The caller places 8 bytes of any value at `[rsp]` as the outermost
//! return address.

mod asm;
mod translate;

pub use translate::{TranslateError, Translation, translate};

/// `hvc` immediate: the entry function returned.
pub const EXIT_DONE: u16 = 1;
/// `hvc` immediate: `ret` found a return address other than the one `call` left.
pub const EXIT_RETURN_MISMATCH: u16 = 2;
