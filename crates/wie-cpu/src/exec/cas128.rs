//! `CMPXCHG16B`: the 16-byte compare-and-swap.
//!
//! Architectural contract (Intel SDM, `CMPXCHG8B/CMPXCHG16B`):
//!
//! - Compare `RDX:RAX` with the 16-byte memory operand.
//! - Equal: `ZF = 1`, store `RCX:RBX`; `RAX` and `RDX` are untouched.
//! - Not equal: `ZF = 0`, load the operand into `RDX:RAX`.
//! - **Only `ZF` changes.** Unlike `CMPXCHG r/m, r` it does not compute `CMP` flags.
//! - The operand must be 16-byte aligned, otherwise the CPU raises `#GP`.
//! - The memory write cycle happens on both outcomes, so a read-only page faults
//!   even when the compare fails.
//!
//! The atomic itself is a real host 128-bit CAS (`CASPAL`) whenever the operand
//! is reachable through [`GuestMemory::host_span`], so it stays atomic against
//! another guest thread's concurrent access. A lock-striped path
//! covers the operands `host_span` refuses (executable pages, which must go
//! through `write` for self-modifying-code invalidation).

use super::{
    AccessType, GuestMemory, Instruction, InvalidMem, RegFile, Rflags, StepExecError,
    effective_address, rmw_fallback_lock,
};

const RAX: usize = 0;
const RCX: usize = 1;
const RDX: usize = 2;
const RBX: usize = 3;
const ALIGN: u64 = 16;

/// A 16-byte operand as the two quadwords x86 names it: `lo` is the quadword at
/// the lower address (`RAX` / `RBX`), `hi` the next one (`RDX` / `RCX`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Pair {
    pub(crate) lo: u64,
    pub(crate) hi: u64,
}

impl Pair {
    fn to_bytes(self) -> [u8; 16] {
        let mut bytes = [0_u8; 16];
        bytes[..8].copy_from_slice(&self.lo.to_le_bytes());
        bytes[8..].copy_from_slice(&self.hi.to_le_bytes());
        bytes
    }

    fn from_bytes(bytes: [u8; 16]) -> Self {
        let (lo, hi) = bytes.split_at(8);
        Self {
            lo: u64::from_le_bytes(lo.try_into().unwrap_or([0; 8])),
            hi: u64::from_le_bytes(hi.try_into().unwrap_or([0; 8])),
        }
    }
}

/// The `#GP` a misaligned operand raises. Windows reports a user-mode `#GP` as
/// `STATUS_ACCESS_VIOLATION`, so the guest sees a write fault at the operand on
/// every backend. A host 128-bit atomic on a misaligned address would fault the
/// *host* process instead, which is why this check comes first.
fn misaligned(addr: u64) -> StepExecError {
    access_error(addr, true)
}

fn access_error(addr: u64, write: bool) -> StepExecError {
    StepExecError::InvalidMemory(InvalidMem {
        access_type: if write {
            AccessType::Write
        } else {
            AccessType::Read
        },
        address: addr,
        size: 16,
        value: 0,
    })
}

/// 128-bit compare-and-swap on `ptr`, which must be 16-byte aligned and valid
/// for 16 bytes of writes. Returns the value the memory held before the call.
///
/// # Safety
/// `ptr` must be valid for reads and writes of 16 bytes and 16-byte aligned.
#[cfg(target_arch = "aarch64")]
#[expect(unsafe_code, reason = "CASPAL has no stable Rust wrapper")]
pub(crate) unsafe fn host_cas128(ptr: *mut u8, expected: Pair, new: Pair) -> Pair {
    let mut lo = expected.lo;
    let mut hi = expected.hi;
    // CASPAL needs consecutive even/odd registers, hence the pinned x0..x3.
    // `Xs:Xs+1` is the compare value in and the observed memory value out; the
    // pair at the lower address lives in the even register on little-endian.
    // `.arch_extension lse` lets the assembler accept it without enabling LSE
    // for the whole crate; every Apple Silicon core implements it.
    //
    // SAFETY: the caller guarantees `ptr` is valid and 16-byte aligned.
    unsafe {
        core::arch::asm!(
            ".arch_extension lse",
            "caspal x0, x1, x2, x3, [{ptr}]",
            ptr = in(reg) ptr,
            inout("x0") lo,
            inout("x1") hi,
            in("x2") new.lo,
            in("x3") new.hi,
            options(nostack),
        );
    }
    Pair { lo, hi }
}

/// Run the compare-and-swap against guest memory, returning the previous value.
///
/// A permission failure is reported on both outcomes, as the hardware does: the
/// locked path always writes back (the old value when the compare fails).
pub(crate) fn guest_cas128(
    mem: &GuestMemory,
    addr: u64,
    expected: Pair,
    new: Pair,
) -> Result<Pair, StepExecError> {
    if !addr.is_multiple_of(ALIGN) {
        return Err(misaligned(addr));
    }
    #[cfg(target_arch = "aarch64")]
    if let Some(host) = mem.host_span(addr, 16, true) {
        // `host_span` hands back a pointer into a page-aligned arena, so a
        // 16-byte-aligned guest address is 16-byte aligned on the host as well.
        // The check is a guard, not an expectation: CASP on a misaligned host
        // address is an alignment fault that would kill the process.
        if host.align_offset(ALIGN as usize) == 0 {
            // SAFETY: SPC + arena checked write access to all 16 bytes and the
            // alignment was just verified.
            #[expect(unsafe_code)]
            let old = unsafe { host_cas128(host, expected, new) };
            return Ok(old);
        }
    }
    // Locked fallback: executable pages, other hosts, unmapped operands.
    let _guard = rmw_fallback_lock(addr);
    let mut raw = [0_u8; 16];
    mem.read(addr, &mut raw)
        .map_err(|_| access_error(addr, false))?;
    let old = Pair::from_bytes(raw);
    let store = if old == expected { new } else { old };
    mem.write(addr, &store.to_bytes())
        .map_err(|_| access_error(addr, true))?;
    Ok(old)
}

/// `CMPXCHG16B m128`.
pub(super) fn exec_cmpxchg16b(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let addr = effective_address(regs, instr)?;
    let expected = Pair {
        lo: regs.gpr(RAX),
        hi: regs.gpr(RDX),
    };
    let new = Pair {
        lo: regs.gpr(RBX),
        hi: regs.gpr(RCX),
    };
    let old = guest_cas128(mem, addr, expected, new)?;
    let equal = old == expected;
    regs.set_flag(Rflags::ZF, equal);
    if !equal {
        regs.set_gpr(RAX, old.lo);
        regs.set_gpr(RDX, old.hi);
    }
    Ok(())
}

/// 128-bit compare-and-swap on guest memory for a **host** caller, as
/// `u128` (low quadword first): returns `(swapped, previous)`.
///
/// This is the same operation [`guest_cas128`] performs for the interpreter,
/// reached through the same path, so a host CAS on a cell and a guest
/// `lock cmpxchg16b` on it serialise exactly as two guest threads do. That is
/// the property the process heap's freelist heads need: the in-guest
/// `HeapAlloc`/`HeapFree` stubs pop and push those cells, and the host's
/// handlers pop and push the same cells.
///
/// # Errors
/// `address` is not 16-byte aligned, or the operand is not a writable mapped
/// span of guest memory.
pub(crate) fn host_guest_cas128(
    mem: &GuestMemory,
    address: u64,
    expected: u128,
    new: u128,
) -> Result<(bool, u128), crate::CpuError> {
    let expected_pair = u128_to_pair(expected);
    let new_pair = u128_to_pair(new);
    let old = guest_cas128(mem, address, expected_pair, new_pair).map_err(|err| {
        crate::CpuError::Message(format!(
            "128-bit atomic guest access at {address:#x} failed: {err:?}"
        ))
    })?;
    Ok((
        old == expected_pair,
        u128::from(old.lo) | (u128::from(old.hi) << 64),
    ))
}

/// `u128` → the `{lo, hi}` pair x86 names as `RDX:RAX` (low quadword first).
fn u128_to_pair(value: u128) -> Pair {
    Pair {
        lo: value as u64,
        hi: (value >> 64) as u64,
    }
}
