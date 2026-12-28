//! The guest address a `syscall` instruction stops at, and the stop it makes.
//!
//! # Why a fake-API address
//!
//! `syscall` (`0f 05`) has to reach the host: the SSN in `eax` names an `ntdll`
//! export, and every export WIE serves is a fake-API VA the session dispatches.
//! The backend therefore does not grow a second stop channel — it computes the
//! fake VA *of that syscall* and lands on it, so the session's existing
//! host-stop machinery (`HookWindow`, `resolve_fake_api_at`, the Win64 handler
//! ABI and `return_from_win64_api`) answers it unchanged.
//!
//! The VA is `kind=Special` with the SSN in its payload, one 16-byte slot each,
//! inside the same dense window the exports live in. Concretely:
//!
//! ```text
//! slot(ssn) = FAKE_API_BASE | kind(Special) << 20 | (SYSCALL_SLOT_FIRST + ssn) << 4
//! ```
//!
//! `SYSCALL_SLOT_FIRST` keeps the three VAs the runtime already spells out
//! (`SPECIAL_CALLBACK_RETURN`, `SPECIAL_SEH_CONTINUE`, `SPECIAL_DLL_MAIN_RETURN`)
//! clear, so a slot can never be mistaken for one of them. The window is inside
//! [`FAKE_API_BASE`], which the runtime already installs a stop bit for over the
//! whole range, so no new region, bitmap or exit kind is needed.
//!
//! # The register contract
//!
//! The lowering sets `rcx` to the instruction after the `syscall`, which is what
//! the hardware does, and the session reads it back as the address to resume at:
//! the stub's `ret` is the next instruction, and by the time the handler's
//! `return_from_win64_api` pops the guest stack, resuming at the pop is the same
//! thing. `rsp` is deliberately left alone — at the `syscall` of a Windows
//! service stub it points at the stub caller's return address and the stack
//! arguments start at `[rsp+0x28]`, exactly the layout the Win64 handler ABI
//! reads, so the pop-and-return and the argument reads are both correct with no
//! frame to synthesise.
//!
//! `eax` is spent on computing the slot (the handler writes the NTSTATUS back
//! into `rax`), and `r11` is left as it was: nothing in the tree reads the
//! hardware's saved `RFLAGS`, and inventing a second scratch register for it
//! would cost a slot in a translation that has none to spare.

/// Guest base of the dense fake-API window.
///
/// Mirrors `wie_winapi::fake_va::FAKE_API_BASE`; this crate is below that one,
/// and `wie_winapi`'s `syscall_slots_are_inside_the_fake_window` test keeps the
/// two in step.
pub const FAKE_API_BASE: u64 = 0x0000_7000_0000_0000;

/// Bits `[21:20]` of a fake VA: the kind. `Special` is `2`.
const KIND_SPECIAL_SHIFT: u32 = 20;

/// The `kind=Special` value.
const KIND_SPECIAL: u64 = 2;

/// Bits `[19:4]` of a fake VA: the payload, one 16-byte slot each.
const PAYLOAD_SHIFT: u32 = 4;

/// First `Special` payload used by a syscall slot.
///
/// `0`, `1` and `2` are the callback trampoline, the SEH continuation and the
/// `DllMain` return (see `wie_winapi::fake_va`); the syscall slots start clear
/// of them so the two spaces cannot alias.
pub const SYSCALL_SLOT_FIRST: u16 = 0x0100;

/// How many SSNs have a slot: `eax & 0xfff`, so any value the guest puts in
/// `eax` lands inside the window instead of outside every mapping. An SSN past
/// the last one the session published is answered by the session with
/// `STATUS_INVALID_SYSTEM_SERVICE`, which is what Windows answers.
pub const SYSCALL_SLOT_COUNT: u16 = 0x1000;

/// Bits of `eax` that carry the SSN.
pub const SYSCALL_SSN_MASK: u64 = SYSCALL_SLOT_COUNT as u64 - 1;

/// The fake VA slot `ssn` stops at.
#[must_use]
pub const fn syscall_slot_va(ssn: u16) -> u64 {
    FAKE_API_BASE
        | (KIND_SPECIAL << KIND_SPECIAL_SHIFT)
        | (((SYSCALL_SLOT_FIRST as u64) + ((ssn & SYSCALL_SLOT_COUNT - 1) as u64)) << PAYLOAD_SHIFT)
}

/// The SSN whose slot `va` is, or `None` for any other guest address.
#[must_use]
pub const fn syscall_slot_ssn(va: u64) -> Option<u16> {
    let payload = (va >> PAYLOAD_SHIFT) & 0xffff;
    let kind = (va >> KIND_SPECIAL_SHIFT) & 0b11;
    // The extended-COM window below this one repeats the same low bits.
    let outside = va >> (KIND_SPECIAL_SHIFT + 2) != FAKE_API_BASE >> (KIND_SPECIAL_SHIFT + 2);
    if outside || kind != KIND_SPECIAL || payload < SYSCALL_SLOT_FIRST as u64 {
        return None;
    }
    let ssn = payload - SYSCALL_SLOT_FIRST as u64;
    if ssn < SYSCALL_SLOT_COUNT as u64 {
        Some(ssn as u16)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_slot_round_trips_and_stays_inside_the_window() {
        for ssn in 0..SYSCALL_SLOT_COUNT {
            let va = syscall_slot_va(ssn);
            assert_eq!(syscall_slot_ssn(va), Some(ssn), "ssn {ssn} round-trips");
            assert_eq!(
                (va - FAKE_API_BASE) & 0xf,
                0,
                "a slot is 16-byte aligned like every other fake VA"
            );
            assert!(
                va - FAKE_API_BASE < 0x0040_0000,
                "ssn {ssn} stays inside the 4 MiB dense window"
            );
        }
    }

    #[test]
    fn the_hardware_ssn_mask_cannot_leave_the_slot_window() {
        // `eax` is masked to 12 bits by the lowering, so a guest that asks for
        // SSN 0x1234 lands on the slot for 0x234 rather than nowhere.
        assert_eq!(syscall_slot_va(0x1234), syscall_slot_va(0x234));
        assert_eq!(syscall_slot_ssn(syscall_slot_va(0xfff)), Some(0xfff));
    }

    #[test]
    fn other_fake_addresses_are_not_slots() {
        // The dense export window (kind 0) and the soft/alias kind (3).
        assert_eq!(syscall_slot_ssn(FAKE_API_BASE), None);
        assert_eq!(syscall_slot_ssn(FAKE_API_BASE | (3 << 20)), None);
        // The three `Special` VAs the runtime spells out.
        for special in 0..SYSCALL_SLOT_FIRST {
            assert_eq!(
                syscall_slot_ssn(
                    FAKE_API_BASE | (KIND_SPECIAL << KIND_SPECIAL_SHIFT) | ((special as u64) << 4)
                ),
                None,
                "special {special} is not a syscall slot"
            );
        }
        // One slot past the last SSN, and an address outside the window.
        let past = FAKE_API_BASE
            | (KIND_SPECIAL << KIND_SPECIAL_SHIFT)
            | (((SYSCALL_SLOT_FIRST as u64) + SYSCALL_SLOT_COUNT as u64) << 4);
        assert_eq!(syscall_slot_ssn(past), None);
        assert_eq!(syscall_slot_ssn(0x1400_0000), None);
        // The same low bits in the extended-COM window, 4 MiB down and more.
        for below in 1..=4 {
            let va = syscall_slot_va(0x34) - below * 0x0040_0000;
            assert_eq!(syscall_slot_ssn(va), None);
        }
    }
}
