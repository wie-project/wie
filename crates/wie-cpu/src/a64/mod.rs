//! x86-64 → AArch64 translation for code that runs inside a Hypervisor.framework
//! VM ([`crate::vm`]).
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
//! | — | `x16`..`x23`, `x30`, `v16`..`v19`, `v22`, `v23` scratch; `sp` is the shadow return stack |
//! | `ymm0`..`ymm15`, upper halves | a per-vCPU page (`vm::hv`), cleared by every VEX.128 write |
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
//! An unmatched `ret` that has already walked `sp` onto the sentinel skips the
//! pop — a pop there would fault — and goes to the lookup, tested against the
//! per-slot stack top [`translate`] takes as `shadow_top`.
//!
//! # What the host must do
//!
//! - [`EXIT_LOOKUP`]: `x16` holds a guest address missing from the table.
//!   Translate it, fill slot [`table_slot`], and resume: the code retries.
//! - [`EXIT_UNSUPPORTED`]: `x16` holds the address of an instruction outside
//!   the supported subset. Nothing of it has run.
//! - [`EXIT_INVALID_ACCESS`]: `x16` holds an address in the translator's own
//!   half, which the guest may not touch; the immediate names the access.
//! - [`EXIT_DIVIDE`]: `x16` holds the address of a `div`/`idiv` that would have
//!   raised `#DE`; the immediate says which of the three cases it was.
//! - [`EXIT_TRAP`]: `x16` holds the address of an instruction that raises a
//!   guest exception rather than computing anything (`ud0`-`ud2`, `int3`,
//!   `int imm8`); bits 4-5 say which exception. Nothing of it has run.
//! - On a fault in the guard pages around the shadow stack, reset `sp` to a
//!   slot holding a guest address of `u64::MAX`, and retry.
//! - Flushing the code cache must also clear the table and the shadow stack.

mod asm;
mod avx;
mod avx2;
mod avx_ext;
mod crypto;
mod flags;
mod general;
mod int;
mod mmx;
mod neon;
mod pcmp;
mod rmw;
mod save;
mod sse;
mod sse_ext;
mod state;
mod translate;
mod vector;
pub(crate) mod vex;
mod x87_math;
mod x87_ops;

pub(crate) use int::stack_move;
pub use translate::{
    FETCH_BYTES, Fetch, PRES, PTMP, Source, TranslateError, Unit, translate, translate_from,
    translate_shared,
};

/// Encode an unconditional AArch64 `b #offset` (in 32-bit words), or `None` if
/// `offset` exceeds the ±128 MiB range. Used to back-patch direct-branch lookup
/// stubs once their target unit is translated.
#[must_use]
pub fn branch_word(offset_words: i64) -> Option<u32> {
    asm::patch(asm::B, offset_words)
}

/// The words of a re-lookup trampoline for `target`: a branch into the body,
/// then the guest address and a stop with [`EXIT_LOOKUP`] — what a lookup
/// stub's body does, behind one word that links or un-links the whole thing.
///
/// The engine holds one of these per target whose words it took away while a
/// surviving unit still branched into them, in a part of the code cache no
/// segment recycles: pointing the caller there keeps it off the recycled words,
/// and once the target is translated again it costs one extra branch.
#[must_use]
pub fn lookup_trampoline(target: u64) -> smallvec::SmallVec<[u32; 8]> {
    let mut words = Vec::with_capacity(6);
    words.push(asm::patch(asm::B, 1).expect("a branch to the next word"));
    asm::mov_imm(&mut words, translate::ADDR, target);
    words.push(trap(EXIT_LOOKUP));
    words.into()
}

/// Translated code runs at **EL0**, so an address in the translator's own half
/// is refused by the stage-1 `AP[1]` bit rather than by a test in front of every
/// access (plan §11). Two things follow: a guest access needs no guard, and the
/// exit is `svc`, because `hvc` at EL0 is undefined in this VM.
///
/// On by default. `WIE_VM_EL0=0` runs the guest at EL1, which is still the only
/// way to *write* the translator's half from guest code — the check suite's
/// `el0_refuses_translator_writes` scenario pins both behaviours.
/// Translated code always runs at EL0 so hardware `AP[1]` enforces the
/// upper/lower boundary without software guards.
#[must_use]
pub fn el0_guest() -> bool {
    true
}

/// `FLAGS` with `PF` and `AF` materialised from the record that translated code
/// keeps in [`translate::PRES`] and [`translate::PTMP`].
///
/// Bit 0 is the odd parity of `PRES`'s low byte (the flag itself is inverted
/// there, so `PF` is set when it is clear) and bit 1 is `AF`, bit 4 of
/// `PRES ^ PTMP`. Every other bit of `FLAGS` is left alone. Idempotent: the
/// record is only rewritten by a flag-setting instruction, so calling this at
/// every stop is safe.
#[must_use]
pub fn materialise_flags(flags: u64, pres: u64, ptmp: u64) -> u64 {
    let parity = u64::from((pres & 0xff).count_ones() & 1);
    let af = (pres ^ ptmp) >> 4 & 1;
    (flags & !3) | parity | (af << 1)
}

/// A record ([`translate::PRES`], [`translate::PTMP`]) that materialises back to
/// `flags`'s low two bits.
///
/// The host keeps the guest's flags in the record, not only in `FLAGS`: after
/// anything writes `FLAGS` from outside — the fallback interpreter's `RFLAGS`,
/// a restored thread context — the record has to describe them, or the next
/// [`materialise_flags`] would put an older instruction's `PF`/`AF` there.
#[must_use]
pub fn seed_record(flags: u64) -> (u64, u64) {
    (flags & 1, (flags >> 1 & 1) << 4)
}

/// The word that leaves translated code with `kind` in its immediate: `svc` at
/// EL0, `hvc` at EL1.
#[must_use]
pub fn trap(kind: u16) -> u32 {
    if el0_guest() {
        asm::svc(u32::from(kind))
    } else {
        asm::hvc(u32::from(kind))
    }
}

/// `hvc` immediate: translate the guest address in `x16`.
pub const EXIT_LOOKUP: u16 = 1;
/// `hvc` immediate: the instruction at `x16` is not supported.
pub const EXIT_UNSUPPORTED: u16 = 2;
/// `hvc` immediate: the access at the address in `x16` names translator
/// memory, not guest memory, so it faults instead of reading or writing it.
///
/// The immediate carries the access rather than spending a register on it:
/// bits 4-6 hold the size (`1 << n` bytes, so 1 to 16) and bit 8 is set for a
/// store.
pub const EXIT_INVALID_ACCESS: u16 = 3;

/// `hvc` immediate: a division x86 faults on. AArch64 divides quietly, so the
/// translated quotient and divisor are checked and this exit carries the
/// reason: bits 4-5 are 1 for a zero divisor, 2 for an unsigned quotient that
/// does not fit and 3 for a signed one.
pub const EXIT_DIVIDE: u16 = 4;

/// `hvc` immediate: a guest trap at `x16` — an instruction whose only effect is
/// to raise an exception (`ud0`-`ud2`, `int3`, `int imm8`). Bits 4-5 carry
/// which one, exactly as [`EXIT_DIVIDE`] carries its reason.
pub const EXIT_TRAP: u16 = 5;

/// [`EXIT_TRAP`] reason: `#UD`, from `ud0`/`ud1`/`ud2` and from an `int imm8`
/// whose vector is not the fail-fast one. It is `0`, so a trap with no reason
/// bits set is this one.
pub const TRAP_ILLEGAL_INSTRUCTION: u16 = 0;

/// [`EXIT_TRAP`] reason: `#BP`, from `int3`.
pub const TRAP_BREAKPOINT: u16 = 1;

/// [`EXIT_TRAP`] reason: the CRT's fail-fast, `int 0x29` with the fail-fast
/// code in `ECX` (`__fastfail`), which is what a stack-cookie report and Qt's
/// `qFatal` compile to.
pub const TRAP_STACK_BUFFER_OVERRUN: u16 = 2;

/// The `hvc` immediate for an [`EXIT_TRAP`] exit of `reason` kind.
#[must_use]
pub fn trap_exit(reason: u16) -> u16 {
    EXIT_TRAP | reason << 4
}

/// Which exception a trap raises, out of an [`EXIT_TRAP`] immediate.
#[must_use]
pub fn decode_trap(code: u16) -> u16 {
    (code >> 4) & 0b11
}

/// The `hvc` immediate for an [`EXIT_DIVIDE`] exit.
#[must_use]
pub fn divide_error(reason: u16) -> u16 {
    EXIT_DIVIDE | reason << 4
}

/// Why a division faults: `1` a zero divisor, `2` an unsigned quotient that
/// does not fit, `3` a signed one.
#[must_use]
pub fn decode_divide(code: u16) -> u16 {
    (code >> 4) & 0b11
}

/// The `hvc` immediate for an [`EXIT_INVALID_ACCESS`] exit of `bytes` bytes.
#[must_use]
pub fn invalid_access(bytes: u32, store: bool) -> u16 {
    EXIT_INVALID_ACCESS | (bytes.trailing_zeros() as u16 & 0b111) << 4 | u16::from(store) << 8
}

/// Access size in bytes, and whether it was a store, out of an
/// [`EXIT_INVALID_ACCESS`] immediate.
#[must_use]
pub fn decode_invalid_access(code: u16) -> (i32, bool) {
    (1 << ((code >> 4) & 0b111), code & 0x100 != 0)
}

/// The lookup table has `1 << TABLE_BITS` slots of 16 bytes: guest, then host.
///
/// One table serves every vCPU of a guest process, which is why a slot is only
/// ever read and written as one 16-byte access.
pub const TABLE_BITS: u32 = 17;
/// Where translated code finds it, in every guest process.
pub const LOOKUP_TABLE: u64 = 0xFFFF_8000_0020_0000;

/// The slot generated code probes for `guest`.
#[must_use]
pub fn table_slot(guest: u64) -> u64 {
    (guest ^ (guest >> TABLE_BITS)) & ((1 << TABLE_BITS) - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_seeded_record_materialises_back_to_the_same_flags() {
        for flags in 0..8_u64 {
            let (pres, ptmp) = seed_record(flags);
            assert_eq!(materialise_flags(flags, pres, ptmp) & 3, flags & 3);
            // And the bits above them are the caller's: `DF` lives in bit 2.
            assert_eq!(materialise_flags(flags | 0b100, pres, ptmp) & 0b100, 0b100);
        }
    }
}
