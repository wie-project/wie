//! x86-64 → AArch64 translation for code that runs inside a Hypervisor.framework
//! VM (`docs/architecture/redesign-plan.md`).
//!
//! The emitted code assumes what the VM provides and a macOS process does not:
//! guest virtual addresses are the machine's virtual addresses (one guest access
//! is one load or store), x86 memory ordering is on (`ACTLR_EL1.EnTSO`), and
//! `FPCR.{AH,NEP}` give x86 NaN rules and keep the upper half of scalar results.
//!
//! # Register map
//!
//! | x86 | AArch64 |
//! | --- | --- |
//! | `rax`..`r15`, in encoding order | `x0`..`x15`, never spilled |
//! | `xmm0`..`xmm15` | `v0`..`v15` |
//! | CF ZF SF OF | `!C` `Z` `N` `V` |
//! | — | `x16`, `x17`, `x19`, `x30`, `v16` scratch; `sp` is the shadow return stack |
//!
//! Carry is stored **inverted**, the convention of AArch64 `subs`, so `cmp`
//! needs no fix-up. Producers with the other convention add a `cfinv`, and only
//! when the flags are live. PF and AF are not tracked.
//!
//! # Units
//!
//! [`translate`] turns one guest address, plus everything it reaches by direct
//! control flow that is not translated yet, into code appended to a cache. Flags
//! are in the convention above at every unit boundary, so any instruction of a
//! unit is a valid entry point.
//!
//! # `call`, `ret` and indirect branches
//!
//! `call` stores the x86 return address on the guest stack, pushes (host, guest)
//! return addresses on `sp` and uses `bl`/`blr`. `ret` pops the pair and uses
//! the host `ret` when the guest address matches; otherwise it looks the guest
//! address up like any indirect branch. The lookup reads a direct-mapped table
//! of (guest, host) pairs at [`translate`]'s `table`, without leaving the VM.
//!
//! # What the host must do
//!
//! - [`EXIT_LOOKUP`]: `x16` holds a guest address missing from the table.
//!   Translate it, fill slot [`table_slot`], and resume: the code retries.
//! - [`EXIT_UNSUPPORTED`]: `x16` holds the address of an instruction outside
//!   the supported subset. Nothing of it has run.
//! - On a fault in the guard pages around the shadow stack, reset `sp` to a
//!   slot holding a guest address of `u64::MAX`, and retry.
//! - Flushing the code cache must also clear the table and the shadow stack.

mod asm;
mod flags;
mod int;
mod sse;
mod translate;

pub use translate::{TranslateError, Unit, translate};

/// `hvc` immediate: translate the guest address in `x16`.
pub const EXIT_LOOKUP: u16 = 1;
/// `hvc` immediate: the instruction at `x16` is not supported.
pub const EXIT_UNSUPPORTED: u16 = 2;

/// The lookup table has `1 << TABLE_BITS` slots of 16 bytes: guest, then host.
pub const TABLE_BITS: u32 = 16;

/// The slot generated code probes for `guest`.
#[must_use]
pub fn table_slot(guest: u64) -> u64 {
    (guest ^ (guest >> TABLE_BITS)) & ((1 << TABLE_BITS) - 1)
}
