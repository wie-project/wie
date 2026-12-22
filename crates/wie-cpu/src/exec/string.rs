//! REP-prefixed string operations for the iced interpreter.

use crate::mem::GuestMemory;
use crate::regs::{self, RegFile, Rflags};
use iced_x86::{Instruction, Mnemonic, OpKind, Register};

use super::{StepExecError, read_mem_value, write_mem_value};

/// REP / REPE / REPNE present (F2/F3 string prefixes).
fn has_any_rep(instr: &Instruction) -> bool {
    instr.has_rep_prefix() || instr.has_repe_prefix() || instr.has_repne_prefix()
}

fn df_step(regs: &RegFile, size: usize) -> i64 {
    let s = i64::try_from(size).unwrap_or(1);
    if regs.flag(Rflags::DF) { -s } else { s }
}

/// Keep RIP on a REP-prefixed string insn (Unicorn `count=1` micro-step).
///
/// Unicorn/QEMU semantics observed for `emu_start(..., count=1)`:
/// - One string iteration per counted step.
/// - After a **productive** iteration, RIP stays on the insn unless REPE/REPNE
///   stops early via ZF (then RIP advances).
/// - RCX exhausting to 0 does **not** advance RIP; the next step is a RCX=0
///   no-op that finally falls through.
/// - Entering with RCX=0 is a pure no-op that advances RIP (handled by callers
///   returning with the fall-through RIP already set in `execute_one`).
fn apply_string_stay(regs: &mut RegFile, instr: &Instruction, stay: bool) {
    if stay {
        regs.rip = instr.ip();
    }
}

/// Max elements processed in one bulk REP string step (faults still leave partial state).
const REP_BULK_MAX: u64 = 1 << 20;

/// Minimum byte length for host-span `memcpy`/`memset`.
///
/// Smaller REPs stay on the existing page-chunked `GuestMemory::{read,write}` path.
const REP_HOST_BULK_MIN_BYTES: usize = 16;

/// Whether REP MOVS/STOS may use soft-translated host `memcpy`/`memset`.
///
/// Kill-switch: `WIE_STRING_BULK=0|off|slow` forces the page-chunked path only.
fn string_host_bulk_enabled() -> bool {
    true
}

/// Host-span fill for REP STOS (pattern width 1/2/4/8).
///
/// # Safety
/// `host` must point to `len` writable host bytes from [`GuestMemory::host_span`].
#[expect(unsafe_code)]
unsafe fn host_fill_pattern(host: *mut u8, len: usize, pattern_word: u64, size: usize) {
    if size == 0 || len == 0 {
        return;
    }
    if size == 1 {
        // SAFETY: caller guarantees `host`/`len` from soft-translated span.
        #[expect(unsafe_code)]
        unsafe {
            std::ptr::write_bytes(host, u8::try_from(pattern_word & 0xff).unwrap_or(0), len);
        }
        return;
    }
    let bytes = pattern_word.to_le_bytes();
    let pat = &bytes[..size.min(8)];
    let mut i = 0_usize;
    while i.saturating_add(size) <= len {
        // SAFETY: `i + size <= len`; host span is live for this call.
        #[expect(unsafe_code)]
        unsafe {
            std::ptr::copy_nonoverlapping(pat.as_ptr(), host.add(i), size);
        }
        i = i.saturating_add(size);
    }
}

/// A form the paths below do not read: 32-bit pointers and count (`67h`), or a
/// source relative to `fs`/`gs`.
fn is_unusual(instr: &Instruction) -> bool {
    has_short_pointers(instr)
        || matches!(instr.segment_prefix(), Register::FS | Register::GS)
            && !matches!(
                instr.mnemonic(),
                Mnemonic::Lodsb | Mnemonic::Lodsw | Mnemonic::Lodsd | Mnemonic::Lodsq
            )
}

fn has_short_pointers(instr: &Instruction) -> bool {
    (0..2).any(|i| matches!(instr.op_kind(i), OpKind::MemorySegESI | OpKind::MemoryESEDI))
}

/// One element at a time, whatever the prefixes.
fn string_unusual(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    size: usize,
) -> Result<(), StepExecError> {
    use Mnemonic as M;
    let mask = if has_short_pointers(instr) {
        u64::from(u32::MAX)
    } else {
        u64::MAX
    };
    // Only the source takes the override: `[rdi]` is always `es:`.
    let segment = match instr.segment_prefix() {
        Register::FS | Register::GS => regs.gs_base(),
        _ => 0,
    };
    let step = df_step(regs, size) as u64;
    let repeats = has_any_rep(instr);
    while !repeats || regs.rcx() & mask != 0 {
        let source = (regs.rsi() & mask).wrapping_add(segment);
        let target = regs.rdi() & mask;
        let accumulator = regs.rax() & regs::size_mask(size);
        let (reads_source, writes_target, compares) = match instr.mnemonic() {
            M::Movsb | M::Movsw | M::Movsd | M::Movsq => (true, true, false),
            M::Lodsb | M::Lodsw | M::Lodsd | M::Lodsq => (true, false, false),
            M::Stosb | M::Stosw | M::Stosd | M::Stosq => (false, true, false),
            M::Scasb | M::Scasw | M::Scasd | M::Scasq => (false, false, true),
            _ => (true, false, true),
        };
        let left = if reads_source {
            read_mem_value(mem, source, size)?
        } else {
            accumulator
        };
        if writes_target {
            write_mem_value(mem, target, left, size)?;
        } else if compares {
            let right = read_mem_value(mem, target, size)?;
            regs::set_sub_flags(regs, left, right, left.wrapping_sub(right), size);
        } else {
            match size {
                1 => regs.write_reg(Register::AL, left)?,
                2 => regs.write_reg(Register::AX, left)?,
                4 => regs.write_reg(Register::EAX, left)?,
                _ => regs.set_rax(left),
            }
        }
        if reads_source {
            regs.set_rsi(regs.rsi().wrapping_add(step) & mask);
        }
        if writes_target || compares {
            regs.set_rdi(regs.rdi().wrapping_add(step) & mask);
        }
        if !repeats {
            break;
        }
        regs.set_rcx(regs.rcx().wrapping_sub(1) & mask);
        let equal = regs.flag(Rflags::ZF);
        if compares && equal == instr.has_repne_prefix() {
            break;
        }
    }
    Ok(())
}

pub(super) fn exec_stos(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    size: usize,
) -> Result<(), StepExecError> {
    if is_unusual(instr) {
        return string_unusual(mem, regs, instr, size);
    }
    let stay = string_stos(mem, regs, size, has_any_rep(instr))?;
    apply_string_stay(regs, instr, stay);
    Ok(())
}

fn string_stos(
    mem: &GuestMemory,
    regs: &mut RegFile,
    size: usize,
    rep: bool,
) -> Result<bool, StepExecError> {
    if rep && regs.rcx() == 0 {
        return Ok(false);
    }
    let step = df_step(regs, size);
    let pattern = regs.rax() & regs::size_mask(size);
    if rep {
        let mut count = regs.rcx().min(REP_BULK_MAX);
        let mut rdi = regs.rdi();
        let size_u = u64::try_from(size).unwrap_or(1);
        // Soft-translated host span → memset-like fill (DF=0 or DF=1).
        if count > 1 && string_host_bulk_enabled() {
            let byte_len_u = count.saturating_mul(size_u);
            let byte_len = usize::try_from(byte_len_u).unwrap_or(0);
            if byte_len >= REP_HOST_BULK_MIN_BYTES {
                // DF=0: [rdi, rdi+len). DF=1: last store at rdi-(count-1)*size.
                let span_base = if step > 0 {
                    Some(rdi)
                } else {
                    let last_off = (count - 1).saturating_mul(size_u);
                    rdi.checked_sub(last_off)
                };
                if let Some(base) = span_base
                    && let Some(host) = mem.host_span(base, byte_len, true)
                {
                    // SAFETY: host_span checked SPC + contiguous host mapping.
                    #[expect(unsafe_code)]
                    unsafe {
                        host_fill_pattern(host, byte_len, pattern, size);
                    }
                    let delta = if step > 0 {
                        byte_len_u
                    } else {
                        byte_len_u.wrapping_neg()
                    };
                    regs.set_rdi(rdi.wrapping_add(delta));
                    regs.set_rcx(regs.rcx().saturating_sub(count));
                    return Ok(true);
                }
            }
        }
        // Forward DF: page-chunked mem.write with a repeated pattern.
        if step > 0 && count > 1 {
            let mut buf = vec![0_u8; 4096];
            fill_pattern(&mut buf, pattern, size);
            let mut done_elems = 0_u64;
            while done_elems < count {
                let remain_elems = count - done_elems;
                let remain_bytes =
                    usize::try_from(remain_elems.saturating_mul(size_u)).unwrap_or(0);
                let chunk = remain_bytes.min(buf.len());
                let aligned = chunk - (chunk % size.max(1));
                if aligned == 0 {
                    break;
                }
                if let Err(e) = mem.write(rdi, &buf[..aligned]) {
                    drop(e);
                    regs.set_rdi(rdi);
                    regs.set_rcx(regs.rcx().saturating_sub(done_elems));
                    write_mem_value(mem, rdi, pattern, size)?;
                    return Ok(false);
                }
                let elems = u64::try_from(aligned / size).unwrap_or(0);
                rdi = rdi.wrapping_add(elems.saturating_mul(size_u));
                done_elems = done_elems.saturating_add(elems);
            }
            regs.set_rdi(rdi);
            regs.set_rcx(regs.rcx().saturating_sub(done_elems));
            return Ok(done_elems > 0);
        }
        while count > 0 {
            write_mem_value(mem, rdi, pattern, size)?;
            rdi = rdi.wrapping_add(step as u64);
            count = count.saturating_sub(1);
            regs.set_rdi(rdi);
            regs.set_rcx(regs.rcx().saturating_sub(1));
        }
        return Ok(true);
    }
    let rdi = regs.rdi();
    write_mem_value(mem, rdi, pattern, size)?;
    regs.set_rdi(rdi.wrapping_add(step as u64));
    Ok(false)
}

fn fill_pattern(buf: &mut [u8], pattern_word: u64, size: usize) {
    let bytes = pattern_word.to_le_bytes();
    let pat = &bytes[..size.min(8)];
    let mut i = 0;
    while i + size <= buf.len() {
        buf[i..i + size].copy_from_slice(pat);
        i += size;
    }
}

pub(super) fn exec_movs(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    size: usize,
) -> Result<(), StepExecError> {
    if is_unusual(instr) {
        return string_unusual(mem, regs, instr, size);
    }
    let stay = string_movs(mem, regs, size, has_any_rep(instr))?;
    apply_string_stay(regs, instr, stay);
    Ok(())
}

fn string_movs(
    mem: &GuestMemory,
    regs: &mut RegFile,
    size: usize,
    rep: bool,
) -> Result<bool, StepExecError> {
    if rep && regs.rcx() == 0 {
        return Ok(false);
    }
    let step = df_step(regs, size);
    if rep {
        let mut count = regs.rcx().min(REP_BULK_MAX);
        let mut rsi = regs.rsi();
        let mut rdi = regs.rdi();
        let size_u = u64::try_from(size).unwrap_or(1);
        let byte_len_u = count.saturating_mul(size_u);
        let byte_len = usize::try_from(byte_len_u).unwrap_or(0);
        // Lowest address of each span (DF=1 starts at the high end).
        let last_off = (count.saturating_sub(1)).saturating_mul(size_u);
        let (src_lo, dst_lo) = if step > 0 {
            (rsi, rdi)
        } else {
            (rsi.wrapping_sub(last_off), rdi.wrapping_sub(last_off))
        };
        let overlap = ranges_overlap(src_lo, dst_lo, byte_len_u);
        // Non-overlapping guest ranges + soft-translated host spans
        // → `copy_nonoverlapping`. Guest-overlapping REP MOVS stays on the
        // element loop (x86 directional copy ≠ host `memmove`).
        if count > 1
            && !overlap
            && byte_len >= REP_HOST_BULK_MIN_BYTES
            && string_host_bulk_enabled()
        {
            let src = mem.host_span(src_lo, byte_len, false);
            let dst = mem.host_span(dst_lo, byte_len, true);
            if let (Some(src_p), Some(dst_p)) = (src, dst)
                && !host_ranges_overlap(src_p, dst_p, byte_len)
            {
                // SAFETY: both spans passed SPC; same len; no overlap; live.
                #[expect(unsafe_code)]
                unsafe {
                    std::ptr::copy_nonoverlapping(src_p, dst_p, byte_len);
                }
                let delta = if step > 0 {
                    byte_len_u
                } else {
                    byte_len_u.wrapping_neg()
                };
                regs.set_rsi(rsi.wrapping_add(delta));
                regs.set_rdi(rdi.wrapping_add(delta));
                regs.set_rcx(regs.rcx().saturating_sub(count));
                return Ok(true);
            }
        }
        // Page-chunked path only for forward DF + non-overlap (existing).
        if step > 0 && count > 1 && !overlap {
            let mut buf = vec![0_u8; 4096];
            let mut done_elems = 0_u64;
            while done_elems < count {
                let remain_elems = count - done_elems;
                let remain_bytes =
                    usize::try_from(remain_elems.saturating_mul(size_u)).unwrap_or(0);
                let chunk = remain_bytes.min(buf.len());
                let aligned = chunk - (chunk % size.max(1));
                if aligned == 0 {
                    break;
                }
                if let Err(e) = mem.read(rsi, &mut buf[..aligned]) {
                    drop(e);
                    regs.set_rsi(rsi);
                    regs.set_rdi(rdi);
                    regs.set_rcx(regs.rcx().saturating_sub(done_elems));
                    let v = read_mem_value(mem, rsi, size)?;
                    write_mem_value(mem, rdi, v, size)?;
                    return Ok(false);
                }
                if let Err(e) = mem.write(rdi, &buf[..aligned]) {
                    drop(e);
                    regs.set_rsi(rsi);
                    regs.set_rdi(rdi);
                    regs.set_rcx(regs.rcx().saturating_sub(done_elems));
                    let v = read_mem_value(mem, rsi, size)?;
                    write_mem_value(mem, rdi, v, size)?;
                    return Ok(false);
                }
                let elems = u64::try_from(aligned / size).unwrap_or(0);
                let delta = elems.saturating_mul(size_u);
                rsi = rsi.wrapping_add(delta);
                rdi = rdi.wrapping_add(delta);
                done_elems = done_elems.saturating_add(elems);
            }
            regs.set_rsi(rsi);
            regs.set_rdi(rdi);
            regs.set_rcx(regs.rcx().saturating_sub(done_elems));
            return Ok(done_elems > 0);
        }
        while count > 0 {
            let v = read_mem_value(mem, rsi, size)?;
            write_mem_value(mem, rdi, v, size)?;
            rsi = rsi.wrapping_add(step as u64);
            rdi = rdi.wrapping_add(step as u64);
            count = count.saturating_sub(1);
            regs.set_rsi(rsi);
            regs.set_rdi(rdi);
            regs.set_rcx(regs.rcx().saturating_sub(1));
        }
        return Ok(true);
    }
    let rsi = regs.rsi();
    let rdi = regs.rdi();
    let v = read_mem_value(mem, rsi, size)?;
    write_mem_value(mem, rdi, v, size)?;
    regs.set_rsi(rsi.wrapping_add(step as u64));
    regs.set_rdi(rdi.wrapping_add(step as u64));
    Ok(false)
}

/// Whether two host ranges of `len` bytes overlap.
fn host_ranges_overlap(a: *mut u8, b: *mut u8, len: usize) -> bool {
    if len == 0 || a.is_null() || b.is_null() {
        return false;
    }
    // `addr()` is the provenance-preserving integer address (usize).
    let a_u = a.addr();
    let b_u = b.addr();
    let end_a = a_u.saturating_add(len.saturating_sub(1));
    let end_b = b_u.saturating_add(len.saturating_sub(1));
    a_u <= end_b && b_u <= end_a
}

fn ranges_overlap(a: u64, b: u64, len: u64) -> bool {
    if len == 0 {
        return false;
    }
    let a_end = a.wrapping_add(len.wrapping_sub(1));
    let b_end = b.wrapping_add(len.wrapping_sub(1));
    a <= b_end && b <= a_end
}

pub(super) fn exec_lods(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    size: usize,
) -> Result<(), StepExecError> {
    if is_unusual(instr) {
        return string_unusual(mem, regs, instr, size);
    }
    // `lods` is the string form whose one memory operand takes an override.
    let segment = match instr.segment_prefix() {
        Register::FS | Register::GS => regs.gs_base(),
        _ => 0,
    };
    let stay = string_lods(mem, regs, segment, size, has_any_rep(instr))?;
    apply_string_stay(regs, instr, stay);
    Ok(())
}

fn string_lods(
    mem: &GuestMemory,
    regs: &mut RegFile,
    segment: u64,
    size: usize,
    rep: bool,
) -> Result<bool, StepExecError> {
    if rep && regs.rcx() == 0 {
        return Ok(false);
    }
    let step = df_step(regs, size);
    if rep {
        let mut count = regs.rcx().min(REP_BULK_MAX);
        let mut rsi = regs.rsi();
        while count > 0 {
            let last = read_mem_value(mem, rsi.wrapping_add(segment), size)?;
            rsi = rsi.wrapping_add(step as u64);
            count = count.saturating_sub(1);
            regs.set_rsi(rsi);
            regs.set_rcx(regs.rcx().saturating_sub(1));
            match size {
                1 => regs.write_reg(Register::AL, last)?,
                2 => regs.write_reg(Register::AX, last)?,
                4 => regs.write_reg(Register::EAX, last)?,
                _ => regs.set_rax(last),
            }
        }
        return Ok(true);
    }
    let rsi = regs.rsi();
    let v = read_mem_value(mem, rsi.wrapping_add(segment), size)?;
    match size {
        1 => regs.write_reg(Register::AL, v)?,
        2 => regs.write_reg(Register::AX, v)?,
        4 => regs.write_reg(Register::EAX, v)?,
        _ => regs.set_rax(v),
    }
    regs.set_rsi(rsi.wrapping_add(step as u64));
    Ok(false)
}

pub(super) fn exec_scas(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    size: usize,
) -> Result<(), StepExecError> {
    if is_unusual(instr) {
        return string_unusual(mem, regs, instr, size);
    }
    let stay = string_scas(
        mem,
        regs,
        size,
        has_any_rep(instr),
        instr.has_repe_prefix(),
        instr.has_repne_prefix(),
    )?;
    apply_string_stay(regs, instr, stay);
    Ok(())
}

fn string_scas(
    mem: &GuestMemory,
    regs: &mut RegFile,
    size: usize,
    rep: bool,
    repe: bool,
    repne: bool,
) -> Result<bool, StepExecError> {
    if rep && regs.rcx() == 0 {
        return Ok(false);
    }
    let step = df_step(regs, size);
    let acc = regs.rax() & regs::size_mask(size);
    if rep {
        let mut count = regs.rcx().min(REP_BULK_MAX);
        let mut rdi = regs.rdi();
        let mut zf_stop = false;
        while count > 0 {
            let v = read_mem_value(mem, rdi, size)? & regs::size_mask(size);
            let result = acc.wrapping_sub(v);
            regs::set_sub_flags(regs, acc, v, result, size);
            rdi = rdi.wrapping_add(step as u64);
            count = count.saturating_sub(1);
            regs.set_rdi(rdi);
            regs.set_rcx(regs.rcx().saturating_sub(1));
            let zf = regs.flag(Rflags::ZF);
            zf_stop = (repe && !zf) || (repne && zf);
            if zf_stop {
                break;
            }
        }
        // ZF early-exit advances RIP; RCX exhaust stays for a follow-up no-op step.
        return Ok(!zf_stop);
    }
    let rdi = regs.rdi();
    let v = read_mem_value(mem, rdi, size)? & regs::size_mask(size);
    let result = acc.wrapping_sub(v);
    regs::set_sub_flags(regs, acc, v, result, size);
    regs.set_rdi(rdi.wrapping_add(step as u64));
    Ok(false)
}

pub(super) fn exec_cmps(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    size: usize,
) -> Result<(), StepExecError> {
    if is_unusual(instr) {
        return string_unusual(mem, regs, instr, size);
    }
    let stay = string_cmps(
        mem,
        regs,
        size,
        has_any_rep(instr),
        instr.has_repe_prefix(),
        instr.has_repne_prefix(),
    )?;
    apply_string_stay(regs, instr, stay);
    Ok(())
}

fn string_cmps(
    mem: &GuestMemory,
    regs: &mut RegFile,
    size: usize,
    rep: bool,
    repe: bool,
    repne: bool,
) -> Result<bool, StepExecError> {
    if rep && regs.rcx() == 0 {
        return Ok(false);
    }
    let step = df_step(regs, size);
    if rep {
        let mut count = regs.rcx().min(REP_BULK_MAX);
        let mut rsi = regs.rsi();
        let mut rdi = regs.rdi();
        let mut zf_stop = false;
        while count > 0 {
            let a = read_mem_value(mem, rsi, size)? & regs::size_mask(size);
            let b = read_mem_value(mem, rdi, size)? & regs::size_mask(size);
            let result = a.wrapping_sub(b);
            regs::set_sub_flags(regs, a, b, result, size);
            rsi = rsi.wrapping_add(step as u64);
            rdi = rdi.wrapping_add(step as u64);
            count = count.saturating_sub(1);
            regs.set_rsi(rsi);
            regs.set_rdi(rdi);
            regs.set_rcx(regs.rcx().saturating_sub(1));
            let zf = regs.flag(Rflags::ZF);
            zf_stop = (repe && !zf) || (repne && zf);
            if zf_stop {
                break;
            }
        }
        return Ok(!zf_stop);
    }
    let rsi = regs.rsi();
    let rdi = regs.rdi();
    let a = read_mem_value(mem, rsi, size)? & regs::size_mask(size);
    let b = read_mem_value(mem, rdi, size)? & regs::size_mask(size);
    let result = a.wrapping_sub(b);
    regs::set_sub_flags(regs, a, b, result, size);
    regs.set_rsi(rsi.wrapping_add(step as u64));
    regs.set_rdi(rdi.wrapping_add(step as u64));
    Ok(false)
}
