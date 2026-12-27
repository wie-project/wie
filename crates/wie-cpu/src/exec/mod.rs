//! Instruction execution for the iced x86-64 interpreter.
//!
//! Entry points for the CPU backends: [`step`] / [`execute_one`], the
//! stop-bitmap [`HookWindow`], and the shared operand / control-flow helpers.
//! The decode cache, instruction-class enums, GPR arithmetic, SSE/FP, and REP
//! string execution live in the sibling submodules below.
//!
//! Low-level CPU arithmetic intentionally uses wrapping ops, truncating casts,
//! and direct indexing of fixed-size buffers — clippy pedantic is not useful here.

mod avx;
mod avx_ext;
mod cache;
pub(crate) mod cas128;
mod crypto;
mod gpr;
mod mmx;
mod ops;
mod rare;
mod sse;
mod sse_ext;
mod sse_types;
mod string;
mod x87;

use crate::CpuError;
use crate::consts::{DWORD_BYTES, QWORD_BITS, SHIFT_MASK_32, SHIFT_MASK_64, XMM_BYTES};
use crate::mem::GuestMemory;
use crate::regs::{self, RegFile, Rflags};
use iced_x86::{Instruction, MemorySize, Mnemonic, OpKind, Register};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use cache::{DecodeOutcome, ICED_COUNTERS, ICED_TRACE_ENABLED, decode_at, decode_at_detail};
use gpr::{
    exec_arith, exec_bit, exec_bswap, exec_cmov, exec_div, exec_imul, exec_lea, exec_mov,
    exec_movzx, exec_mul, exec_pop, exec_push, exec_setcc,
};
use ops::{ArithOp, BitOp, ShiftKind, cond_from};
use sse::{
    exec_sse_bitwise, exec_sse_byte_shift, exec_sse_cmp_fp, exec_sse_comis, exec_sse_cvt_fp_to_gpr,
    exec_sse_cvt_gpr_to_fp, exec_sse_cvt_packed, exec_sse_cvtdq2pd, exec_sse_cvtpd2dq,
    exec_sse_cvtpd2ps, exec_sse_cvtps2pd, exec_sse_cvtsd2ss, exec_sse_cvtss2sd, exec_sse_cvttpd2dq,
    exec_sse_int_binop, exec_sse_minmax_packed, exec_sse_minmax_scalar, exec_sse_misc,
    exec_sse_mov, exec_sse_movd, exec_sse_movhlps, exec_sse_movhps, exec_sse_movlpd,
    exec_sse_movmsk, exec_sse_movq, exec_sse_packed_fp, exec_sse_pmovmskb, exec_sse_psadbw,
    exec_sse_pshufb, exec_sse_pshufd, exec_sse_pshuflw_hw, exec_sse_punpck, exec_sse_punpck_lanes,
    exec_sse_rcp_rsqrt, exec_sse_scalar_fp, exec_sse_shift, exec_sse_shufpd, exec_sse_sqrt_packed,
    exec_sse_sqrt_scalar, is_sse_movsd, sse_int_op, sse_shift_op,
};
use sse_types::{FpOp, SseBitOp};
use string::{exec_cmps, exec_lods, exec_movs, exec_scas, exec_stos};

// Re-exports preserving the `exec::` surface for iced_cpu.rs / vm / lib.rs.
#[cfg(test)]
pub(crate) use cache::iced_decode_cache_flush;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(crate) use cache::iced_decode_cache_forget;
pub(crate) use sse_types::{SseCvtOp, SseFpBinOp, SseFpUnOp, SseIntOp, SseShiftOp};

/// Access kind for invalid-memory reporting.
///
/// Encodes to the Unicorn-ish numeric codes consumed by the host
/// ([`crate::InvalidMemoryAccess::access_type`]): 0 = read, 1 = write, 16 = fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AccessType {
    Read,
    Write,
    Fetch,
}

impl AccessType {
    /// Numeric code passed to host memory checks (must match Unicorn encoding).
    #[must_use]
    pub(crate) const fn as_i32(self) -> i32 {
        match self {
            Self::Read => 0,
            Self::Write => 1,
            Self::Fetch => 16,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct InvalidMem {
    pub access_type: AccessType,
    pub address: u64,
    pub size: i32,
    pub value: i64,
}

#[derive(Debug)]
pub(crate) enum StepResult {
    /// Advanced RIP (or branch) normally.
    Continue,
    /// Hit a host-stop hook address (caller should not execute).
    HostStop { address: u64, size: u32 },
    /// Invalid memory during this step.
    InvalidMemory(InvalidMem),
    /// A guest trap (`int3`, `ud2`, `int 0x29`): the host reports it as the
    /// hardware exception Windows would raise, so guest SEH can see it.
    Trap { exception_code: u32 },
}

// ── Unimplemented mnemonics ──────────────────────────────────────────────
//
// An unimplemented mnemonic stops the run, naming the instruction and its
// address. Skipping it instead leaves registers and memory untouched, which
// turns a missing instruction into silently wrong guest data.
// `WIE_DEGRADE=1` opts into skipping, to see how far a guest would get.

/// Decode + execute one instruction at `regs.rip`.
///
/// Lightweight tracer: the first time each mnemonic is interpreted here, it is
/// logged once at `info` level (opt-in: `WIE_EXEC_TRACE=1`). Run with
/// `WIE_EXEC_TRACE=1 7za …` to discover which instructions fall back to the
/// interpreter.
/// Skip unimplemented mnemonics instead of stopping (`WIE_DEGRADE=1`/`true`/`on`).
static DEGRADE_ENABLED: LazyLock<bool> = LazyLock::new(|| false);

/// Total fallback-executed instructions (the Wave 4 coverage metric).
static DEGRADED_INSNS: AtomicU64 = AtomicU64::new(0);

/// One bit per `Mnemonic`, set when that mnemonic's first degrade has been
/// traced.
///
/// This is a **per-instruction** path: every degraded instruction goes through
/// [`degrade_fallback`], so the "trace once per mnemonic" latch must not be a
/// global mutex. It used to be one (`Mutex<foldhash::HashSet<u32>>`), which meant
/// a guest full of a mnemonic nobody implements serialised every thread on one
/// lock to re-discover a bit it had already set — the lock was taken ~20× per
/// microsecond on `degrade_test.exe` (a loop of `fsin`, which the interpreter
/// does not implement).
///
/// The bitset keeps the exactly-once property that the `HashSet::insert`
/// boolean provided: `fetch_or` returns the previous word, so exactly one
/// caller per mnemonic observes its bit clear and emits the warning. iced 1.21
/// has 1894 `Mnemonic` variants (`INVALID = 0` … 1893), so 32 words cover the
/// whole enum with headroom; a variant beyond that range falls back to
/// "always log" rather than being silently suppressed.
static DEGRADED_SEEN: [AtomicU64; 32] = [const { AtomicU64::new(0) }; 32];

/// Bits in [`DEGRADED_SEEN`].
const DEGRADED_SEEN_BITS: u32 = 64 * 32;

/// Total degrade-fallback executions, for the runtime profile report.
#[must_use]
pub fn degraded_insn_count() -> u64 {
    DEGRADED_INSNS.load(Ordering::Relaxed)
}

/// Record `mnemonic` as traced, returning `true` only for the caller that set
/// its bit (i.e. the one that must emit the warning).
pub(crate) fn degrade_first_sighting(mnemonic: Mnemonic) -> bool {
    let idx = mnemonic as u32;
    if idx >= DEGRADED_SEEN_BITS {
        // Unreachable with iced's current enum; logging again is the safe
        // failure direction (a duplicate line, never a missing one).
        return true;
    }
    let word = usize::try_from(idx / 64).unwrap_or(0);
    let bit = 1_u64 << (idx % 64);
    // Relaxed: this latch is a diagnostic. Exactly-once comes from `fetch_or`
    // returning the previous word, not from any ordering against other state.
    DEGRADED_SEEN
        .get(word)
        .is_some_and(|w| w.fetch_or(bit, Ordering::Relaxed) & bit == 0)
}

pub(crate) fn step(
    mem: &GuestMemory,
    regs: &mut RegFile,
    hook: Option<&HookWindow>,
) -> Result<StepResult, CpuError> {
    let rip = regs.rip;

    if let Some(h) = hook
        && h.should_host_stop(rip)
    {
        // Decode first for accurate size when possible (cache-backed).
        let size = decode_at(mem, rip).map_or(1, |(_, len)| len);
        return Ok(StepResult::HostStop { address: rip, size });
    }

    // A failed fetch is a **fetch** condition, never a decode failure: the bytes
    // may be perfectly valid and momentarily unreadable because another thread is
    // mapping/protecting this page. Reporting that as "invalid instruction" is how
    // a lost race became a fatal worker death on `mt_contention.exe`.
    let (instr, _len) = match decode_at_detail(mem, rip) {
        DecodeOutcome::Decoded(instr, len) => (instr, len),
        DecodeOutcome::InvalidEncoding => {
            return Err(CpuError::Message(format!(
                "invalid instruction at {rip:#x}"
            )));
        }
        DecodeOutcome::FetchFailed(e) => {
            if crate::exec::cache::mt_debug_enabled() {
                eprintln!(
                    "[decode] rip={rip:#x} fetch failed, reporting InvalidMemory(Fetch): {e}"
                );
            }
            return Ok(StepResult::InvalidMemory(InvalidMem {
                access_type: AccessType::Fetch,
                address: rip,
                size: 1,
                value: 0,
            }));
        }
    };

    // Tracer: count how many times each mnemonic hits the interpreter.
    // Activated by WIE_EXEC_TRACE=1 (release + debug).
    if *ICED_TRACE_ENABLED {
        let m = instr.mnemonic() as usize;
        if m < ICED_COUNTERS.len() {
            ICED_COUNTERS[m].fetch_add(1, Ordering::Relaxed);
        }
    }

    let next_ip = instr.next_ip();
    // Do not advance RIP until the instruction completes successfully.
    // (Faults must leave RIP at the faulting instruction — Unicorn semantics.)
    match execute_one(mem, regs, &instr, next_ip) {
        Ok(()) => Ok(StepResult::Continue),
        Err(StepExecError::InvalidMemory(inv)) => {
            // Ensure RIP still points at the faulting insn.
            regs.rip = rip;
            Ok(StepResult::InvalidMemory(inv))
        }
        Err(StepExecError::Trap(exception_code)) => {
            // A trap is a fault too: the faulting insn has not retired.
            regs.rip = rip;
            Ok(StepResult::Trap { exception_code })
        }
        Err(StepExecError::Cpu(e)) => {
            regs.rip = rip;
            Err(e)
        }
    }
}

#[derive(Debug)]
pub(crate) enum StepExecError {
    InvalidMemory(InvalidMem),
    /// Guest trap, reported as the Win32 exception code Windows would raise.
    Trap(u32),
    Cpu(CpuError),
}

impl From<CpuError> for StepExecError {
    fn from(e: CpuError) -> Self {
        Self::Cpu(e)
    }
}

/// Hook window + stop bitmap (1 = host stop).
///
/// Bitmap is immutable after `install_runtime_hooks` — wrap as `Arc<[u8]>`
/// so cloning per worker thread is a refcount bump instead of a full
/// Vec copy (was material at spawn time for large fake-API ranges).
#[derive(Debug, Clone)]
pub(crate) struct HookWindow {
    pub begin: u64,
    pub end: u64,
    pub stop_bitmap: std::sync::Arc<[u8]>,
}

impl HookWindow {
    #[must_use]
    pub(crate) fn should_host_stop(&self, address: u64) -> bool {
        if self.stop_bitmap.is_empty() {
            return address >= self.begin && address <= self.end;
        }
        if address < self.begin {
            return false;
        }
        let range_len = self.end.saturating_sub(self.begin).saturating_add(1);
        let offset = address.saturating_sub(self.begin);
        if offset >= range_len {
            return false;
        }
        let bit_index = usize::try_from(offset).unwrap_or(usize::MAX);
        let byte_index = bit_index / 8;
        let bit = bit_index % 8;
        match self.stop_bitmap.get(byte_index) {
            Some(&byte) => (byte & (1_u8 << bit)) != 0,
            None => true,
        }
    }
}

fn execute_one(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    next_ip: u64,
) -> Result<(), StepExecError> {
    // Fall-through RIP; branches / call / ret override. Set only after we know
    // the op will not fault on decode of operands — still set early for LEA/jcc
    // that need next_ip; memory ops that fault restore RIP in `step`.
    regs.rip = next_ip;

    if let Some(res) = mmx::try_exec(mem, regs, instr) {
        return res;
    }

    match instr.mnemonic() {
        // Traps. A guest lands on one of these when it aborts (CRT assert,
        // `__debugbreak`, stack-cookie report, `__fastfail`) or hits an opcode
        // no decoder can honour. Windows turns each into a hardware exception,
        // so report it as one: guest SEH gets a chance, and an unhandled one
        // is diagnosed as the guest's own fault rather than as a WIE gap.
        Mnemonic::Int3 => Err(StepExecError::Trap(crate::exception_code::BREAKPOINT)),
        Mnemonic::Ud0 | Mnemonic::Ud1 | Mnemonic::Ud2 => Err(StepExecError::Trap(
            crate::exception_code::ILLEGAL_INSTRUCTION,
        )),
        // `__fastfail` is `int 0x29` with the fail-fast code in ECX.
        Mnemonic::Int => Err(StepExecError::Trap(if instr.immediate8() == 0x29 {
            crate::exception_code::STACK_BUFFER_OVERRUN
        } else {
            crate::exception_code::ILLEGAL_INSTRUCTION
        })),
        // `syscall`: land on the fake-API slot for the SSN in `eax`, the same
        // host stop the export's own fake VA makes (see [`crate::syscall`]).
        // `rcx` receives the following address, which is what the instruction
        // does and what the session reads back as its resume point; the next
        // `step` sees the slot inside the hook window and stops there.
        Mnemonic::Syscall => {
            let ssn = (regs.rax() & crate::syscall::SYSCALL_SSN_MASK) as u16;
            regs.set_rcx(next_ip);
            regs.rip = crate::syscall::syscall_slot_va(ssn);
            Ok(())
        }
        // No-ops / PE userspace I/O stubs (no real ports).
        Mnemonic::Nop
        | Mnemonic::Reservednop
        // The `wait` prefix of `fstsw`/`fstcw`: nothing is pending here.
        | Mnemonic::Wait
        | Mnemonic::Endbr64
        | Mnemonic::Endbr32
        // CET shadow-stack hint NOPs: no CET, so the register is untouched.
        | Mnemonic::Rdsspd
        | Mnemonic::Rdsspq
        | Mnemonic::Incsspd
        | Mnemonic::Incsspq
        | Mnemonic::Out
        | Mnemonic::Outsb
        | Mnemonic::Outsw
        | Mnemonic::Outsd
        // PAUSE (F3 90): spin-wait hint used inside CRT / std::mutex / spinlocks
        // when the compiler emits contention-friendly busy-waits. On real hardware
        // it hints the pipeline to pause; semantically it's a no-op (iced reports
        // op_count == 0, no used registers/memory, rflags_modified() == 0). Failure
        // mode before this stub was intermittent worker crashes in `cpp_threads`
        // when the CRT lock happened to spin. The VM translator emits a bare
        // `yield` for the same reason: the hint has no architectural effect.
        | Mnemonic::Pause
        // Prefetch hints (0F 18 /0-/3, 0F 0D /1, 0F 0D /2): cache hints with no
        // architectural effect — SDL2's memcpy paths emit them liberally.
        | Mnemonic::Prefetchnta
        | Mnemonic::Prefetcht0
        | Mnemonic::Prefetcht1
        | Mnemonic::Prefetcht2
        | Mnemonic::Prefetchw
        | Mnemonic::Prefetchwt1 => Ok(()),
        // The host is weakly ordered, so a guest's fence has to be one here
        // too. `lfence`/`sfence` order nothing x86 does not already order, and
        // the same full fence covers them.
        Mnemonic::Mfence | Mnemonic::Lfence | Mnemonic::Sfence => {
            std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        Mnemonic::Mov => exec_mov(mem, regs, instr),
        Mnemonic::Movzx => exec_movzx(mem, regs, instr, false),
        Mnemonic::Movsx | Mnemonic::Movsxd => exec_movzx(mem, regs, instr, true),
        Mnemonic::Lea => exec_lea(regs, instr),

        Mnemonic::Push => exec_push(mem, regs, instr),
        Mnemonic::Pop => exec_pop(mem, regs, instr),

        Mnemonic::Add => exec_arith(mem, regs, instr, ArithOp::Add),
        Mnemonic::Adc => exec_arith(mem, regs, instr, ArithOp::Adc),
        Mnemonic::Sub => exec_arith(mem, regs, instr, ArithOp::Sub),
        Mnemonic::Sbb => exec_arith(mem, regs, instr, ArithOp::Sbb),
        Mnemonic::Xor => exec_arith(mem, regs, instr, ArithOp::Xor),
        Mnemonic::Or => exec_arith(mem, regs, instr, ArithOp::Or),
        Mnemonic::And => exec_arith(mem, regs, instr, ArithOp::And),
        Mnemonic::Cmp => exec_arith(mem, regs, instr, ArithOp::Cmp),
        Mnemonic::Test => exec_test(mem, regs, instr),
        Mnemonic::Inc => exec_inc_dec(mem, regs, instr, true),
        Mnemonic::Dec => exec_inc_dec(mem, regs, instr, false),
        Mnemonic::Neg => exec_neg(mem, regs, instr),
        Mnemonic::Not => exec_not(mem, regs, instr),
        Mnemonic::Imul => exec_imul(mem, regs, instr),
        Mnemonic::Mul => exec_mul(mem, regs, instr),
        Mnemonic::Div => exec_div(mem, regs, instr, false),
        Mnemonic::Idiv => exec_div(mem, regs, instr, true),
        Mnemonic::Lzcnt => exec_lzcnt(mem, regs, instr),
        Mnemonic::Tzcnt => exec_tzcnt(mem, regs, instr),
        Mnemonic::Popcnt => exec_popcnt(mem, regs, instr),
        Mnemonic::Andn => exec_bmi_andn(mem, regs, instr),
        Mnemonic::Bextr => exec_bmi_bextr(mem, regs, instr),
        Mnemonic::Blsi | Mnemonic::Blsmsk | Mnemonic::Blsr => exec_bmi_single(mem, regs, instr),
        Mnemonic::Bzhi => exec_bmi_bzhi(mem, regs, instr),
        Mnemonic::Mulx => exec_bmi_mulx(mem, regs, instr),
        Mnemonic::Pdep => exec_bmi_pdep(mem, regs, instr),
        Mnemonic::Pext => exec_bmi_pext(mem, regs, instr),
        Mnemonic::Rorx => exec_bmi_rorx(mem, regs, instr),
        Mnemonic::Sarx | Mnemonic::Shlx | Mnemonic::Shrx => exec_bmi_shiftx(mem, regs, instr),
        // Bsr/Bsf: bit scan reverse / forward — ZF = (src == 0), dst undefined
        // on zero (written 0). mingw SDL2's video init uses Bsr.
        Mnemonic::Bsr => exec_bit_scan(mem, regs, instr, true),
        Mnemonic::Bsf => exec_bit_scan(mem, regs, instr, false),

        Mnemonic::Shl | Mnemonic::Sal => exec_shift(mem, regs, instr, ShiftKind::Shl),
        Mnemonic::Shr => exec_shift(mem, regs, instr, ShiftKind::Shr),
        Mnemonic::Sar => exec_shift(mem, regs, instr, ShiftKind::Sar),
        Mnemonic::Rol => exec_shift(mem, regs, instr, ShiftKind::Rol),
        Mnemonic::Ror => exec_shift(mem, regs, instr, ShiftKind::Ror),
        Mnemonic::Rcl => exec_shift(mem, regs, instr, ShiftKind::Rcl),
        Mnemonic::Rcr => exec_shift(mem, regs, instr, ShiftKind::Rcr),
        Mnemonic::Shld => exec_double_shift(mem, regs, instr, true),
        Mnemonic::Shrd => exec_double_shift(mem, regs, instr, false),

        Mnemonic::Jmp => exec_jmp(mem, regs, instr),
        Mnemonic::Call => exec_call(mem, regs, instr, next_ip),
        Mnemonic::Ret => exec_ret(mem, regs, instr),

        // iced uses one primary name per condition (Je not Jz, etc.).
        m @ (Mnemonic::Je
        | Mnemonic::Jne
        | Mnemonic::Ja
        | Mnemonic::Jae
        | Mnemonic::Jb
        | Mnemonic::Jbe
        | Mnemonic::Jg
        | Mnemonic::Jge
        | Mnemonic::Jl
        | Mnemonic::Jle
        | Mnemonic::Jo
        | Mnemonic::Jno
        | Mnemonic::Js
        | Mnemonic::Jns
        | Mnemonic::Jp
        | Mnemonic::Jnp) => {
            exec_jcc(regs, instr, cond_from(m, regs));
            Ok(())
        }

        m @ (Mnemonic::Cmove
        | Mnemonic::Cmovne
        | Mnemonic::Cmova
        | Mnemonic::Cmovae
        | Mnemonic::Cmovb
        | Mnemonic::Cmovbe
        | Mnemonic::Cmovg
        | Mnemonic::Cmovge
        | Mnemonic::Cmovl
        | Mnemonic::Cmovle
        | Mnemonic::Cmovo
        | Mnemonic::Cmovno
        | Mnemonic::Cmovs
        | Mnemonic::Cmovns
        | Mnemonic::Cmovp
        | Mnemonic::Cmovnp) => exec_cmov(mem, regs, instr, cond_from(m, regs)),

        m @ (Mnemonic::Sete
        | Mnemonic::Setne
        | Mnemonic::Seta
        | Mnemonic::Setae
        | Mnemonic::Setb
        | Mnemonic::Setbe
        | Mnemonic::Setg
        | Mnemonic::Setge
        | Mnemonic::Setl
        | Mnemonic::Setle
        | Mnemonic::Seto
        | Mnemonic::Setno
        | Mnemonic::Sets
        | Mnemonic::Setns
        | Mnemonic::Setp
        | Mnemonic::Setnp) => exec_setcc(mem, regs, instr, cond_from(m, regs)),

        Mnemonic::Xchg => exec_xchg(mem, regs, instr),
        Mnemonic::Xadd => exec_xadd(mem, regs, instr),
        Mnemonic::Cmpxchg => exec_cmpxchg(mem, regs, instr),
        Mnemonic::Cmpxchg16b => cas128::exec_cmpxchg16b(mem, regs, instr),
        Mnemonic::Cmpxchg8b => exec_cmpxchg8b(mem, regs, instr),
        Mnemonic::Bswap => exec_bswap(regs, instr),
        Mnemonic::Bt => exec_bit(mem, regs, instr, BitOp::Bt),
        Mnemonic::Bts => exec_bit(mem, regs, instr, BitOp::Bts),
        Mnemonic::Btr => exec_bit(mem, regs, instr, BitOp::Btr),
        Mnemonic::Btc => exec_bit(mem, regs, instr, BitOp::Btc),

        Mnemonic::Cdqe => {
            let eax = regs.rax() as i32;
            regs.set_rax(i64::from(eax) as u64);
            Ok(())
        }
        Mnemonic::Cwde => {
            let ax = regs.rax() as i16;
            regs.write_reg(Register::EAX, i64::from(ax) as u64 & 0xffff_ffff)?;
            Ok(())
        }
        Mnemonic::Cbw => {
            let al = regs.rax() as i8;
            regs.write_reg(Register::AX, i64::from(al) as u64 & 0xffff)?;
            Ok(())
        }
        Mnemonic::Cdq => {
            let eax = regs.rax() as i32;
            regs.set_rdx(if eax < 0 { 0xffff_ffff } else { 0 });
            Ok(())
        }
        Mnemonic::Cwd => {
            let ax = regs.rax() as i16;
            regs.write_reg(Register::DX, if ax < 0 { 0xffff } else { 0 })?;
            Ok(())
        }
        Mnemonic::Cqo => {
            let rax = regs.rax() as i64;
            regs.set_rdx(if rax < 0 { u64::MAX } else { 0 });
            Ok(())
        }
        Mnemonic::Cld => {
            regs.set_flag(Rflags::DF, false);
            Ok(())
        }
        Mnemonic::Std => {
            regs.set_flag(Rflags::DF, true);
            Ok(())
        }
        Mnemonic::Clc => {
            regs.set_flag(Rflags::CF, false);
            Ok(())
        }
        Mnemonic::Stc => {
            regs.set_flag(Rflags::CF, true);
            Ok(())
        }
        Mnemonic::Cmc => {
            regs.set_flag(Rflags::CF, !regs.flag(Rflags::CF));
            Ok(())
        }
        Mnemonic::Pushfq => {
            push_n(mem, regs, u64::from(regs.rflags), 8)?;
            Ok(())
        }
        Mnemonic::Popfq => {
            let v = pop_n(mem, regs, 8)?;
            // Keep reserved bit 1 set.
            regs.rflags = Rflags::from((v & !u64::from(Rflags::ALWAYS1)) | u64::from(Rflags::ALWAYS1));
            Ok(())
        }
        Mnemonic::Leave => {
            regs.set_rsp(regs.rbp());
            let val = pop64(mem, regs)?;
            regs.set_rbp(val);
            Ok(())
        }

        Mnemonic::Stosb => exec_stos(mem, regs, instr, 1),
        Mnemonic::Stosw => exec_stos(mem, regs, instr, 2),
        Mnemonic::Stosd => exec_stos(mem, regs, instr, 4),
        Mnemonic::Stosq => exec_stos(mem, regs, instr, 8),
        Mnemonic::Movsb => exec_movs(mem, regs, instr, 1),
        Mnemonic::Movsw => exec_movs(mem, regs, instr, 2),
        // Movsd is both string (A5) and SSE2 scalar — disambiguate by XMM use.
        Mnemonic::Movsd => {
            if is_sse_movsd(instr) {
                exec_sse_mov(mem, regs, instr, 8, true)
            } else {
                exec_movs(mem, regs, instr, 4)
            }
        }
        Mnemonic::Movsq => exec_movs(mem, regs, instr, 8),
        Mnemonic::Lodsb => exec_lods(mem, regs, instr, 1),
        Mnemonic::Lodsw => exec_lods(mem, regs, instr, 2),
        Mnemonic::Lodsd => exec_lods(mem, regs, instr, 4),
        Mnemonic::Lodsq => exec_lods(mem, regs, instr, 8),
        Mnemonic::Scasb => exec_scas(mem, regs, instr, 1),
        Mnemonic::Scasw => exec_scas(mem, regs, instr, 2),
        Mnemonic::Scasd => exec_scas(mem, regs, instr, 4),
        Mnemonic::Scasq => exec_scas(mem, regs, instr, 8),
        Mnemonic::Cmpsb => exec_cmps(mem, regs, instr, 1),
        Mnemonic::Cmpsw => exec_cmps(mem, regs, instr, 2),
        Mnemonic::Cmpsq => exec_cmps(mem, regs, instr, 8),

        // Scalar / packed SSE moves (enough for CRT / memcpy helpers).
        Mnemonic::Movss => exec_sse_mov(mem, regs, instr, 4, true),
        Mnemonic::Movaps
        | Mnemonic::Movups
        | Mnemonic::Movdqa
        | Mnemonic::Movdqu
        | Mnemonic::Movapd
        | Mnemonic::Movupd
        // Non-temporal stores: the cache hint has no architectural effect, so
        // they execute as plain 128-bit stores (SDL2's memset/memcpy use them).
        | Mnemonic::Movntps
        | Mnemonic::Movntpd
        | Mnemonic::Movntdq => exec_sse_mov(mem, regs, instr, XMM_BYTES, false),
        Mnemonic::Movq => exec_sse_movq(mem, regs, instr),
        Mnemonic::Pmovmskb => exec_sse_pmovmskb(regs, instr),
        Mnemonic::Xorps | Mnemonic::Xorpd | Mnemonic::Pxor => {
            exec_sse_bitwise(mem, regs, instr, SseBitOp::Xor)
        }
        Mnemonic::Andps | Mnemonic::Andpd | Mnemonic::Pand => {
            exec_sse_bitwise(mem, regs, instr, SseBitOp::And)
        }
        Mnemonic::Orps | Mnemonic::Orpd | Mnemonic::Por => {
            exec_sse_bitwise(mem, regs, instr, SseBitOp::Or)
        }
        Mnemonic::Andnps | Mnemonic::Andnpd | Mnemonic::Pandn => {
            exec_sse_bitwise(mem, regs, instr, SseBitOp::Andn)
        }
        Mnemonic::Movd => exec_sse_movd(mem, regs, instr),
        // Move packed floats between XMM upper/lower halves and memory.
        // MOVHPD (66-prefixed) shares MOVHPS semantics for its two legal
        // memory forms; same for MOVLPS/MOVLPD on the low half.
        Mnemonic::Movhps | Mnemonic::Movhpd => exec_sse_movhps(mem, regs, instr),
        Mnemonic::Movlps | Mnemonic::Movlpd => exec_sse_movlpd(mem, regs, instr),
        Mnemonic::Movhlps | Mnemonic::Movlhps => exec_sse_movhlps(regs, instr),
        // SSE2 unpack / shuffle / compare.
        Mnemonic::Punpcklqdq
        | Mnemonic::Punpckhqdq
        | Mnemonic::Unpcklpd
        | Mnemonic::Unpckhpd => exec_sse_punpck(mem, regs, instr),
        Mnemonic::Punpcklbw
        | Mnemonic::Punpcklwd
        | Mnemonic::Punpckldq
        | Mnemonic::Punpckhbw
        | Mnemonic::Punpckhwd
        | Mnemonic::Punpckhdq => exec_sse_punpck_lanes(mem, regs, instr),
        Mnemonic::Pshufd => exec_sse_pshufd(mem, regs, instr),
        Mnemonic::Pshuflw | Mnemonic::Pshufhw => exec_sse_pshuflw_hw(mem, regs, instr),
        Mnemonic::Pshufb => exec_sse_pshufb(mem, regs, instr),
        // SHUFPD shuffles 64-bit lanes between two sources (the UCRT wcscpy
        // fast path and similar 128-bit copies use it).
        Mnemonic::Shufpd => exec_sse_shufpd(mem, regs, instr),
        Mnemonic::Pminub
        | Mnemonic::Pmaxub
        | Mnemonic::Pminsw
        | Mnemonic::Pmaxsw
        | Mnemonic::Pavgb
        | Mnemonic::Pavgw
        | Mnemonic::Unpcklps
        | Mnemonic::Unpckhps
        | Mnemonic::Shufps => exec_sse_misc(mem, regs, instr),
        // Packed integer arithmetic / compare / pack (SSE2 integer family).
        Mnemonic::Paddb
        | Mnemonic::Paddw
        | Mnemonic::Paddd
        | Mnemonic::Paddq
        | Mnemonic::Psubb
        | Mnemonic::Psubw
        | Mnemonic::Psubd
        | Mnemonic::Psubq
        | Mnemonic::Paddsb
        | Mnemonic::Paddsw
        | Mnemonic::Paddusb
        | Mnemonic::Paddusw
        | Mnemonic::Psubsb
        | Mnemonic::Psubsw
        | Mnemonic::Psubusb
        | Mnemonic::Psubusw
        | Mnemonic::Pmullw
        | Mnemonic::Pmulhw
        | Mnemonic::Pmulhuw
        | Mnemonic::Pmuludq
        | Mnemonic::Pmaddwd
        | Mnemonic::Pcmpeqb
        | Mnemonic::Pcmpeqw
        | Mnemonic::Pcmpeqd
        | Mnemonic::Pcmpgtb
        | Mnemonic::Pcmpgtw
        | Mnemonic::Pcmpgtd
        | Mnemonic::Packsswb
        | Mnemonic::Packssdw
        | Mnemonic::Packuswb => exec_sse_int_binop(mem, regs, instr, sse_int_op(instr.mnemonic())),
        // Packed shifts: imm8 or variable XMM count.
        Mnemonic::Psllw
        | Mnemonic::Pslld
        | Mnemonic::Psllq
        | Mnemonic::Psrlw
        | Mnemonic::Psrld
        | Mnemonic::Psrlq
        | Mnemonic::Psraw
        | Mnemonic::Psrad => exec_sse_shift(mem, regs, instr, sse_shift_op(instr.mnemonic())),
        // Whole-XMM byte shifts (66 0F 73 /3 ib and /7 ib; imm8 count only).
        Mnemonic::Psrldq | Mnemonic::Pslldq => exec_sse_byte_shift(regs, instr),
        Mnemonic::Psadbw => exec_sse_psadbw(mem, regs, instr),
        // FP sqrt / min / max (scalar + packed).
        Mnemonic::Sqrtss => exec_sse_sqrt_scalar(mem, regs, instr, false),
        Mnemonic::Sqrtsd => exec_sse_sqrt_scalar(mem, regs, instr, true),
        Mnemonic::Sqrtps => exec_sse_sqrt_packed(mem, regs, instr, false),
        Mnemonic::Sqrtpd => exec_sse_sqrt_packed(mem, regs, instr, true),
        Mnemonic::Minss => exec_sse_minmax_scalar(mem, regs, instr, SseFpBinOp::Minss),
        Mnemonic::Maxss => exec_sse_minmax_scalar(mem, regs, instr, SseFpBinOp::Maxss),
        Mnemonic::Minsd => exec_sse_minmax_scalar(mem, regs, instr, SseFpBinOp::Minsd),
        Mnemonic::Maxsd => exec_sse_minmax_scalar(mem, regs, instr, SseFpBinOp::Maxsd),
        Mnemonic::Minps => exec_sse_minmax_packed(mem, regs, instr, SseFpBinOp::Minps),
        Mnemonic::Maxps => exec_sse_minmax_packed(mem, regs, instr, SseFpBinOp::Maxps),
        Mnemonic::Minpd => exec_sse_minmax_packed(mem, regs, instr, SseFpBinOp::Minpd),
        Mnemonic::Maxpd => exec_sse_minmax_packed(mem, regs, instr, SseFpBinOp::Maxpd),
        // FP compare → RFLAGS.
        Mnemonic::Comiss | Mnemonic::Ucomiss => exec_sse_comis(mem, regs, instr, false),
        Mnemonic::Comisd | Mnemonic::Ucomisd => exec_sse_comis(mem, regs, instr, true),
        // FP compare → lane masks. CMPSD is ambiguous with the string op:
        // the SSE form carries an imm8 predicate (3 operands); the string
        // form has implicit EDI/ESI operands and no immediate.
        Mnemonic::Cmppd => exec_sse_cmp_fp(mem, regs, instr, true, true),
        Mnemonic::Cmpps => exec_sse_cmp_fp(mem, regs, instr, true, false),
        Mnemonic::Cmpss => exec_sse_cmp_fp(mem, regs, instr, false, false),
        Mnemonic::Cmpsd if instr.op_count() >= 3 => {
            exec_sse_cmp_fp(mem, regs, instr, false, true)
        }
        // Sign-mask extraction.
        Mnemonic::Movmskpd => exec_sse_movmsk(mem, regs, instr, true),
        Mnemonic::Movmskps => exec_sse_movmsk(mem, regs, instr, false),
        // Reciprocal / reciprocal-sqrt (packed + scalar).
        Mnemonic::Rcpps => exec_sse_rcp_rsqrt(mem, regs, instr, true, false),
        Mnemonic::Rcpss => exec_sse_rcp_rsqrt(mem, regs, instr, false, false),
        Mnemonic::Rsqrtps => exec_sse_rcp_rsqrt(mem, regs, instr, true, true),
        Mnemonic::Rsqrtss => exec_sse_rcp_rsqrt(mem, regs, instr, false, true),
        Mnemonic::Cmpsd => exec_cmps(mem, regs, instr, 4),
        // Integer ↔ FP converts.
        Mnemonic::Cvtsi2ss | Mnemonic::Cvtsi2sd => exec_sse_cvt_gpr_to_fp(mem, regs, instr),
        Mnemonic::Cvttss2si
        | Mnemonic::Cvtss2si
        | Mnemonic::Cvttsd2si
        | Mnemonic::Cvtsd2si => exec_sse_cvt_fp_to_gpr(mem, regs, instr),
        Mnemonic::Cvtps2dq | Mnemonic::Cvtdq2ps | Mnemonic::Cvttps2dq => {
            exec_sse_cvt_packed(mem, regs, instr)
        }
        // CVTDQ2PD: two packed dwords (low 64 bits) → two packed doubles.
        Mnemonic::Cvtdq2pd => exec_sse_cvtdq2pd(mem, regs, instr),
        // CVTPS2PD: two packed singles (low 64 bits) → two packed doubles.
        Mnemonic::Cvtps2pd => exec_sse_cvtps2pd(mem, regs, instr),
        // CVTPD2DQ / CVTPD2PS: two packed doubles → dwords / singles.
        Mnemonic::Cvtpd2dq => exec_sse_cvtpd2dq(mem, regs, instr),
        Mnemonic::Cvtpd2ps => exec_sse_cvtpd2ps(mem, regs, instr),
        Mnemonic::Cvttpd2dq => exec_sse_cvttpd2dq(mem, regs, instr),
        // Scalar converts: low lane only, upper destination bits preserved.
        Mnemonic::Cvtsd2ss => exec_sse_cvtsd2ss(mem, regs, instr),
        Mnemonic::Cvtss2sd => exec_sse_cvtss2sd(mem, regs, instr),
        // STMXCSR/LDMXCSR: store/load the MXCSR control register to/from m32.
        // FP semantics use the native ARM64 rounding (default = nearest, which
        // matches the x86 reset value), so only the stored word is tracked.
        Mnemonic::Stmxcsr => {
            let addr = effective_address(regs, instr)?;
            write_mem_value(mem, addr, u64::from(regs.mxcsr()), DWORD_BYTES)?;
            Ok(())
        }
        Mnemonic::Ldmxcsr => {
            let addr = effective_address(regs, instr)?;
            let value = read_mem_value(mem, addr, DWORD_BYTES)?;
            let word = u32::try_from(value)
                .map_err(|_| StepExecError::Cpu(CpuError::Message("ldmxcsr value".into())))?;
            regs.set_mxcsr(word);
            Ok(())
        }
        Mnemonic::Addss => exec_sse_scalar_fp(mem, regs, instr, FpOp::Add, false),
        Mnemonic::Subss => exec_sse_scalar_fp(mem, regs, instr, FpOp::Sub, false),
        Mnemonic::Mulss => exec_sse_scalar_fp(mem, regs, instr, FpOp::Mul, false),
        Mnemonic::Divss => exec_sse_scalar_fp(mem, regs, instr, FpOp::Div, false),
        Mnemonic::Addsd => exec_sse_scalar_fp(mem, regs, instr, FpOp::Add, true),
        Mnemonic::Subsd => exec_sse_scalar_fp(mem, regs, instr, FpOp::Sub, true),
        Mnemonic::Mulsd => exec_sse_scalar_fp(mem, regs, instr, FpOp::Mul, true),
        Mnemonic::Divsd => exec_sse_scalar_fp(mem, regs, instr, FpOp::Div, true),
        Mnemonic::Addps => exec_sse_packed_fp(mem, regs, instr, FpOp::Add, false),
        Mnemonic::Subps => exec_sse_packed_fp(mem, regs, instr, FpOp::Sub, false),
        Mnemonic::Mulps => exec_sse_packed_fp(mem, regs, instr, FpOp::Mul, false),
        Mnemonic::Divps => exec_sse_packed_fp(mem, regs, instr, FpOp::Div, false),
        Mnemonic::Addpd => exec_sse_packed_fp(mem, regs, instr, FpOp::Add, true),
        Mnemonic::Subpd => exec_sse_packed_fp(mem, regs, instr, FpOp::Sub, true),
        Mnemonic::Mulpd => exec_sse_packed_fp(mem, regs, instr, FpOp::Mul, true),
        Mnemonic::Divpd => exec_sse_packed_fp(mem, regs, instr, FpOp::Div, true),

        // Minimal stubs: enough for CRT init that queries the host.
        Mnemonic::Cpuid => {
            let (eax, ebx, ecx, edx) =
                cpuid_leaf(regs.rax() as u32, regs.rcx() as u32);
            regs.set_rax(u64::from(eax));
            regs.set_gpr(3, u64::from(ebx)); // RBX
            regs.set_rcx(u64::from(ecx));
            regs.set_rdx(u64::from(edx));
            Ok(())
        }
        Mnemonic::Rdtsc => {
            // The same counter the VM backend reads out of `cntvct_el0`, at the
            // same rate ([`crate::clock`]): an in-guest clock stub built on
            // `rdtsc` must not pace differently per backend. Not architectural
            // — the origin is the host clock, not the CPU's cycle count.
            let t = crate::clock::counter_ticks();
            regs.set_rax(t & 0xffff_ffff);
            regs.set_rdx(t >> 32);
            Ok(())
        }
        // PE userspace: no real I/O ports — zero reads.
        Mnemonic::In => {
            regs.set_rax(0);
            Ok(())
        }
        Mnemonic::Insb | Mnemonic::Insw | Mnemonic::Insd => {
            // REP IN* rarely used; ignore.
            if instr.has_rep_prefix() {
                regs.set_rcx(0);
            }
            Ok(())
        }

        // Wave 4 x87 subset: the scalar stack ops; anything exec_x87 does not
        // implement flows into the same degrade-not-die fallback.
        Mnemonic::Fld
        | Mnemonic::Fldz
        | Mnemonic::Fld1
        | Mnemonic::Fst
        | Mnemonic::Fstp
        | Mnemonic::Fild
        | Mnemonic::Fist
        | Mnemonic::Fistp
        | Mnemonic::Fadd
        | Mnemonic::Faddp
        | Mnemonic::Fiadd
        | Mnemonic::Fsub
        | Mnemonic::Fsubp
        | Mnemonic::Fsubr
        | Mnemonic::Fsubrp
        | Mnemonic::Fisub
        | Mnemonic::Fisubr
        | Mnemonic::Fmul
        | Mnemonic::Fmulp
        | Mnemonic::Fimul
        | Mnemonic::Fdiv
        | Mnemonic::Fdivp
        | Mnemonic::Fdivr
        | Mnemonic::Fdivrp
        | Mnemonic::Fidiv
        | Mnemonic::Fidivr
        | Mnemonic::Fcom
        | Mnemonic::Fcomp
        | Mnemonic::Fcompp
        | Mnemonic::Ficom
        | Mnemonic::Ficomp
        | Mnemonic::Fucom
        | Mnemonic::Fucomp
        | Mnemonic::Fucompp
        | Mnemonic::Fnstsw
        | Mnemonic::Fstsw
        | Mnemonic::Fnstcw
        | Mnemonic::Fstcw
        | Mnemonic::Fldcw
        | Mnemonic::Fchs
        | Mnemonic::Fabs
        | Mnemonic::Fsqrt
        | Mnemonic::Fxch
        | Mnemonic::Fisttp
        | Mnemonic::Frndint
        | Mnemonic::Fldpi
        | Mnemonic::Fldl2e
        | Mnemonic::Fldl2t
        | Mnemonic::Fldlg2
        | Mnemonic::Fldln2
        | Mnemonic::Fcomi
        | Mnemonic::Fcomip
        | Mnemonic::Fucomi
        | Mnemonic::Fucomip
        | Mnemonic::Fsin
        | Mnemonic::Fcos
        | Mnemonic::Fsincos
        | Mnemonic::Fptan
        | Mnemonic::Fpatan
        | Mnemonic::F2xm1
        | Mnemonic::Fyl2x
        | Mnemonic::Fyl2xp1
        | Mnemonic::Fscale
        | Mnemonic::Fprem
        | Mnemonic::Fprem1
        | Mnemonic::Fxtract
        | Mnemonic::Ftst
        | Mnemonic::Fxam
        | Mnemonic::Fcmovb
        | Mnemonic::Fcmove
        | Mnemonic::Fcmovbe
        | Mnemonic::Fcmovu
        | Mnemonic::Fcmovnb
        | Mnemonic::Fcmovne
        | Mnemonic::Fcmovnbe
        | Mnemonic::Fcmovnu
        | Mnemonic::Fdecstp
        | Mnemonic::Fincstp
        | Mnemonic::Ffree
        | Mnemonic::Ffreep
        | Mnemonic::Fstpnce
        | Mnemonic::Fninit
        | Mnemonic::Finit
        | Mnemonic::Fnclex
        | Mnemonic::Fclex
        | Mnemonic::Fnop => {
            if x87::exec_x87(mem, regs, instr)? {
                Ok(())
            } else {
                degrade_fallback(instr, instr.mnemonic())
            }
        }

        other => {
            if let Some(res) = sse_ext::try_exec(mem, regs, instr) {
                return res;
            }
            if let Some(res) = crypto::try_exec(mem, regs, instr) {
                return res;
            }
            if let Some(res) = avx::try_exec(mem, regs, instr) {
                return res;
            }
            if let Some(res) = avx_ext::try_exec(mem, regs, instr) {
                return res;
            }
            if let Some(res) = rare::try_exec(mem, regs, instr) {
                return res;
            }
            degrade_fallback(instr, other)
        }
    }
}

/// `cpuid` leaf 1 EDX: FPU, TSC, CX8, CMOV, CLFSH, MMX, FXSR, SSE, SSE2.
const LEAF1_EDX: u32 = 0x0788_8111;
/// `cpuid` leaf 1 ECX: SSE3, PCLMULQDQ, SSSE3, FMA, CX16, SSE4.1, SSE4.2,
/// MOVBE, POPCNT, AES, XSAVE, OSXSAVE, AVX. F16C (bit 29) is translated but
/// withheld: with it Skia takes its 256-bit paths, and half of a `ymm` lives in
/// memory here.
///
/// **Advertising a bit has a performance cost until its instructions are
/// translated:** a guest that sees it picks a new code path, and every
/// instruction the a64 translator lacks leaves the VM for one interpreter step
/// (`movntps` alone once took DOOM Retro to ~1 fps). Add a bit only once DOOM
/// Retro's time to frame 100 does not move with it. Measured with the set
/// below: 3.5 s, the same as advertising nothing, with one fallback.
const LEAF1_ECX: u32 = 0x1ED8_3203;
/// `cpuid` leaf 7 EBX: BMI1, AVX2, BMI2, SHA.
const LEAF7_EBX: u32 = 0x2000_0128;

/// Shared CPUID leaf/subleaf values advertised by both the interpreter and VM.
#[must_use]
pub(crate) fn cpuid_leaf(leaf: u32, subleaf: u32) -> (u32, u32, u32, u32) {
    match (leaf, subleaf) {
        // Max standard leaf = 7, vendor = "GenuineIntel".
        (0, _) => (7, 0x756E_6547, 0x6C65_746E, 0x4965_6E69),
        // Family/Model/Stepping (Haswell-class).
        (1, _) => (0x0003_06C3, 0x0001_0800, LEAF1_ECX, LEAF1_EDX),
        (7, 0) => (0, LEAF7_EBX, 0, 0),
        // Max extended leaf = 0x8000_0001.
        (0x8000_0000, _) => (0x8000_0001, 0, 0, 0),
        // Extended features: LAHF_LM | ABM(LZCNT) in ECX; NX | LM in EDX.
        (0x8000_0001, _) => (0, 0, 0x0000_0021, 0x2010_0000),
        _ => (0, 0, 0, 0),
    }
}

/// Stop on an unimplemented mnemonic. Under `WIE_DEGRADE=1`, instead trace it
/// once, count it, and continue with no register or memory effects.
fn degrade_fallback(instr: &Instruction, other: Mnemonic) -> Result<(), StepExecError> {
    if *DEGRADE_ENABLED {
        DEGRADED_INSNS.fetch_add(1, Ordering::Relaxed);
        if degrade_first_sighting(other) {
            tracing::warn!(
                target: "wiecpu",
                ip = format_args!("{:#x}", instr.ip()),
                mnemonic = format!("{other:?}"),
                "unimplemented mnemonic skipped (WIE_DEGRADE=1): guest results may be wrong"
            );
        }
        Ok(())
    } else {
        Err(StepExecError::Cpu(CpuError::Message(format!(
            "unimplemented mnemonic {other:?} at {:#x}",
            instr.ip()
        ))))
    }
}

fn exec_test(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let size = op_size_bytes(instr, 0)?;
    let a = read_op(mem, regs, instr, 0)?;
    let b = read_op(mem, regs, instr, 1)?;
    let result = (a & b) & regs::size_mask(size);
    regs::set_logic_flags(regs, result, size);
    Ok(())
}

fn exec_inc_dec(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    inc: bool,
) -> Result<(), StepExecError> {
    let size = op_size_bytes(instr, 0)?;
    let mask = regs::size_mask(size);
    let src = 1_u64;
    // `LOCK INC` / `LOCK DEC` against memory is a real atomic RMW.
    let locked = is_locked_mem_rmw(instr);
    let dst = if locked {
        locked_mem_rmw(mem, regs, instr, size, |cur| {
            if inc {
                cur.wrapping_add(src)
            } else {
                cur.wrapping_sub(src)
            }
        })?
    } else {
        read_op(mem, regs, instr, 0)? & mask
    };
    let result = if inc {
        dst.wrapping_add(src)
    } else {
        dst.wrapping_sub(src)
    };
    let cf = regs.flag(Rflags::CF); // INC/DEC do not modify CF
    if inc {
        regs::set_add_flags(regs, dst, src, result, size);
    } else {
        regs::set_sub_flags(regs, dst, src, result, size);
    }
    regs.set_flag(Rflags::CF, cf);
    if !locked {
        write_op(mem, regs, instr, 0, result & mask)?;
    }
    Ok(())
}

fn exec_neg(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let size = op_size_bytes(instr, 0)?;
    let mask = regs::size_mask(size);
    let locked = is_locked_mem_rmw(instr);
    let dst = if locked {
        locked_mem_rmw(mem, regs, instr, size, |cur| 0_u64.wrapping_sub(cur))?
    } else {
        read_op(mem, regs, instr, 0)? & mask
    };
    let result = 0_u64.wrapping_sub(dst);
    regs::set_sub_flags(regs, 0, dst, result, size);
    // NEG sets CF if operand was non-zero.
    regs.set_flag(Rflags::CF, dst != 0);
    if !locked {
        write_op(mem, regs, instr, 0, result & mask)?;
    }
    Ok(())
}

fn exec_not(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let size = op_size_bytes(instr, 0)?;
    let mask = regs::size_mask(size);
    // NOT writes no flags, so the old value is needed only as the RMW input.
    let locked = is_locked_mem_rmw(instr);
    let dst = if locked {
        locked_mem_rmw(mem, regs, instr, size, |cur| !cur)?
    } else {
        read_op(mem, regs, instr, 0)? & mask
    };
    if !locked {
        write_op(mem, regs, instr, 0, !dst & mask)?;
    }
    Ok(())
}

/// Lzcnt: count leading zeros of `src` into `dst`.
///
/// A zero `src` yields the operand width (32/64) — the defined difference
/// from Bsr. CF = (src == 0); ZF = (result == 0); other flags undefined
/// (left untouched).
/// `tzcnt`: the trailing zeros, the width when there is no set bit. `CF` says
/// the source was zero and `ZF` that the count is. GCC writes `rep bsf`, which
/// is this encoding, for a plain bit scan.
fn exec_tzcnt(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let size = op_size_bytes(instr, 1)?;
    let bits = regs::size_bits(size);
    let src = read_op(mem, regs, instr, 1)? & regs::size_mask(size);
    let result = u64::from(src.trailing_zeros().min(bits));
    regs.set_flag(Rflags::CF, src == 0);
    regs.set_flag(Rflags::ZF, result == 0);
    write_op(mem, regs, instr, 0, result)?;
    Ok(())
}

fn exec_lzcnt(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let size = op_size_bytes(instr, 1)?;
    let bits = regs::size_bits(size);
    let src = read_op(mem, regs, instr, 1)? & regs::size_mask(size);
    let result = if src == 0 {
        u64::from(bits)
    } else {
        // leading_zeros() counts in 64-bit; a narrower operand masks the top
        // bits to zero, so subtract the 64-bit slack.
        u64::from(src.leading_zeros()).saturating_sub(u64::from(QWORD_BITS.saturating_sub(bits)))
    };
    regs.set_flag(Rflags::CF, src == 0);
    regs.set_flag(Rflags::ZF, result == 0);
    write_op(mem, regs, instr, 0, result)?;
    Ok(())
}

/// POPCNT: count set bits in `src` (16/32/64-bit).
/// ZF = (src == 0); CF/OF/SF/PF/AF are cleared.
fn exec_popcnt(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let size = op_size_bytes(instr, 1)?;
    let src = read_op(mem, regs, instr, 1)? & regs::size_mask(size);
    let result = u64::from(src.count_ones());
    regs.set_flag(Rflags::ZF, src == 0);
    regs.set_flag(Rflags::CF, false);
    regs.set_flag(Rflags::OF, false);
    regs.set_flag(Rflags::SF, false);
    regs.set_flag(Rflags::PF, false);
    regs.set_flag(Rflags::AF, false);
    write_op(mem, regs, instr, 0, result)?;
    Ok(())
}

/// BMI1 ANDN: `dst = (!src1) & src2`. Sets SF/ZF, clears CF/OF.
fn exec_bmi_andn(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let size = op_size_bytes(instr, 0)?;
    let mask = regs::size_mask(size);
    let bits = regs::size_bits(size);
    let src1 = read_op(mem, regs, instr, 1)? & mask;
    let src2 = read_op(mem, regs, instr, 2)? & mask;
    let result = (!src1) & src2 & mask;
    regs.set_flag(Rflags::ZF, result == 0);
    regs.set_flag(Rflags::SF, (result & (1_u64 << (bits - 1))) != 0);
    regs.set_flag(Rflags::CF, false);
    regs.set_flag(Rflags::OF, false);
    write_op(mem, regs, instr, 0, result)?;
    Ok(())
}

/// BMI1 BEXTR: extract `len = src2[15:8]` bits starting at `start = src2[7:0]`.
/// Sets ZF = (result == 0), clears CF/OF.
fn exec_bmi_bextr(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let size = op_size_bytes(instr, 0)?;
    let mask = regs::size_mask(size);
    let bits = regs::size_bits(size);
    let src1 = read_op(mem, regs, instr, 1)? & mask;
    let ctrl = read_op(mem, regs, instr, 2)?;
    let start = (ctrl & 0xff) as u32;
    let len = ((ctrl >> 8) & 0xff) as u32;
    let result = if start >= bits || len == 0 {
        0
    } else {
        let shifted = src1 >> start;
        if len >= bits {
            shifted
        } else {
            shifted & ((1_u64 << len) - 1)
        }
    };
    regs.set_flag(Rflags::ZF, result == 0);
    regs.set_flag(Rflags::SF, (result & (1_u64 << (bits - 1))) != 0);
    regs.set_flag(Rflags::CF, false);
    regs.set_flag(Rflags::OF, false);
    write_op(mem, regs, instr, 0, result)?;
    Ok(())
}

/// BMI1 BLSI / BLSMSK / BLSR.
fn exec_bmi_single(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let size = op_size_bytes(instr, 0)?;
    let mask = regs::size_mask(size);
    let bits = regs::size_bits(size);
    let src = read_op(mem, regs, instr, 1)? & mask;
    let (result, cf) = match instr.mnemonic() {
        Mnemonic::Blsi => (src.isolate_lowest_one() & mask, src != 0),
        Mnemonic::Blsmsk => ((src ^ src.wrapping_sub(1)) & mask, src == 0),
        _ => ((src & src.wrapping_sub(1)) & mask, src == 0),
    };
    regs.set_flag(Rflags::ZF, result == 0);
    regs.set_flag(Rflags::SF, (result & (1_u64 << (bits - 1))) != 0);
    regs.set_flag(Rflags::CF, cf);
    regs.set_flag(Rflags::OF, false);
    write_op(mem, regs, instr, 0, result)?;
    Ok(())
}

/// BMI2 BZHI: zero high bits starting at `index = src2[7:0]`.
fn exec_bmi_bzhi(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let size = op_size_bytes(instr, 0)?;
    let mask = regs::size_mask(size);
    let bits = regs::size_bits(size);
    let src = read_op(mem, regs, instr, 1)? & mask;
    let index = (read_op(mem, regs, instr, 2)? & 0xff) as u32;
    let (result, cf) = if index >= bits {
        (src, true)
    } else {
        (src & ((1_u64 << index) - 1), false)
    };
    regs.set_flag(Rflags::ZF, result == 0);
    regs.set_flag(Rflags::SF, (result & (1_u64 << (bits - 1))) != 0);
    regs.set_flag(Rflags::CF, cf);
    regs.set_flag(Rflags::OF, false);
    write_op(mem, regs, instr, 0, result)?;
    Ok(())
}

/// BMI2 MULX: unsigned multiply `EDX/RDX * src2` into `(op0 = hi, op1 = lo)`, no flags.
fn exec_bmi_mulx(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let size = op_size_bytes(instr, 0)?;
    let mask = regs::size_mask(size);
    let bits = regs::size_bits(size);
    let lhs = u128::from(regs.rdx() & mask);
    let rhs = u128::from(read_op(mem, regs, instr, 2)? & mask);
    let prod = lhs * rhs;
    let lo = (prod as u64) & mask;
    let hi = ((prod >> bits) as u64) & mask;
    // Write lo first so `op0 == op1` receives the high half, per Intel SDM.
    write_op(mem, regs, instr, 1, lo)?;
    write_op(mem, regs, instr, 0, hi)?;
    Ok(())
}

/// BMI2 PDEP: parallel bits deposit from `src1` according to `mask = src2`, no flags.
fn exec_bmi_pdep(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let size = op_size_bytes(instr, 0)?;
    let width_mask = regs::size_mask(size);
    let mut src = read_op(mem, regs, instr, 1)? & width_mask;
    let mut mask = read_op(mem, regs, instr, 2)? & width_mask;
    let mut deposited = 0_u64;
    while mask != 0 {
        let lowest = mask.isolate_lowest_one();
        if src & 1 != 0 {
            deposited |= lowest;
        }
        src >>= 1;
        mask &= mask - 1;
    }
    write_op(mem, regs, instr, 0, deposited)?;
    Ok(())
}

/// BMI2 PEXT: parallel bits extract from `src1` according to `mask = src2`, no flags.
fn exec_bmi_pext(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let size = op_size_bytes(instr, 0)?;
    let width_mask = regs::size_mask(size);
    let src = read_op(mem, regs, instr, 1)? & width_mask;
    let mut mask = read_op(mem, regs, instr, 2)? & width_mask;
    let mut extracted = 0_u64;
    let mut bit = 1_u64;
    while mask != 0 {
        let lowest = mask.isolate_lowest_one();
        if src & lowest != 0 {
            extracted |= bit;
        }
        bit <<= 1;
        mask &= mask - 1;
    }
    write_op(mem, regs, instr, 0, extracted)?;
    Ok(())
}

/// BMI2 RORX: rotate right by immediate, no flags.
fn exec_bmi_rorx(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let size = op_size_bytes(instr, 0)?;
    let bits = regs::size_bits(size);
    let src = read_op(mem, regs, instr, 1)? & regs::size_mask(size);
    let count = u32::from(instr.immediate8()) & (bits - 1);
    let result = if bits == 32 {
        u64::from((src as u32).rotate_right(count))
    } else {
        src.rotate_right(count)
    };
    write_op(mem, regs, instr, 0, result)?;
    Ok(())
}

/// BMI2 SARX / SHLX / SHRX: shift by `src2 & (width - 1)`, no flags.
fn exec_bmi_shiftx(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let size = op_size_bytes(instr, 0)?;
    let bits = regs::size_bits(size);
    let src = read_op(mem, regs, instr, 1)? & regs::size_mask(size);
    let count = (read_op(mem, regs, instr, 2)? as u32) & (bits - 1);
    let result = match (instr.mnemonic(), bits) {
        (Mnemonic::Shlx, 32) => u64::from((src as u32).wrapping_shl(count)),
        (Mnemonic::Shlx, _) => src.wrapping_shl(count),
        (Mnemonic::Shrx, 32) => u64::from((src as u32).wrapping_shr(count)),
        (Mnemonic::Shrx, _) => src.wrapping_shr(count),
        (Mnemonic::Sarx, 32) => u64::from(((src as u32) as i32).wrapping_shr(count) as u32),
        (Mnemonic::Sarx, _) => (src as i64).wrapping_shr(count) as u64,
        _ => 0,
    };
    write_op(mem, regs, instr, 0, result)?;
    Ok(())
}

/// Bsr/Bsf: scan `src` for the most significant (`reverse`) / least
/// significant set bit and write its index into `dst`.
///
/// `src == 0` sets ZF and leaves `dst` undefined (written 0); otherwise ZF is
/// cleared. The 64-bit `leading_zeros`/`trailing_zeros` counts are correct for
/// narrower operands because the masked value's upper bits are zero.
fn exec_bit_scan(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    reverse: bool,
) -> Result<(), StepExecError> {
    let size = op_size_bytes(instr, 1)?;
    let src = read_op(mem, regs, instr, 1)? & regs::size_mask(size);
    let result = if src == 0 {
        0
    } else if reverse {
        // Bsr index = 63 - leading_zeros (the 32-bit slack in the 64-bit
        // count cancels, so the formula is width-independent).
        u64::from(SHIFT_MASK_64).saturating_sub(u64::from(src.leading_zeros()))
    } else {
        u64::from(src.trailing_zeros())
    };
    regs.set_flag(Rflags::ZF, src == 0);
    write_op(mem, regs, instr, 0, result)?;
    Ok(())
}

/// Everything a shift/rotate needs besides the operand value, so the whole
/// computation can be a pure `eval(old) -> (new, carry_out)`.
///
/// That purity is what lets one definition serve both the `LOCK`ed memory path —
/// where it runs inside an `atomic_rmw` closure that may be re-invoked on another
/// engine's value — and the ordinary load/store path. Bundled into a struct rather
/// than passed as eight arguments, so "the operand is the only variable" is
/// structural rather than a convention.
struct ShiftCtx {
    kind: ShiftKind,
    count_mod: u32,
    count_usize: usize,
    bits: usize,
    mask: u64,
    rot_width: u32,
    cf_in: bool,
}

impl ShiftCtx {
    /// `(new value, carry out)` for an operand value. Pure.
    fn eval(&self, dst: u64) -> (u64, bool) {
        let Self {
            kind,
            count_mod,
            count_usize,
            bits,
            mask,
            rot_width,
            cf_in,
        } = *self;
        match kind {
            ShiftKind::Shl => {
                let cf_bit = if count_usize <= bits {
                    ((dst << (count_usize.saturating_sub(1))) >> bits.saturating_sub(1)) & 1
                } else {
                    0
                };
                ((dst << count_mod) & mask, cf_bit != 0)
            }
            ShiftKind::Shr => {
                let cf_bit = (dst >> count_mod.saturating_sub(1)) & 1;
                ((dst >> count_mod) & mask, cf_bit != 0)
            }
            ShiftKind::Sar => {
                let sign_bits = 64_u32.saturating_sub(u32::try_from(bits).unwrap_or(64));
                let signed = ((dst as i64) << sign_bits) >> sign_bits;
                let cf_bit = ((signed as u64) >> count_mod.saturating_sub(1)) & 1;
                let r = ((signed >> count_mod) as u64) & mask;
                (r, cf_bit != 0)
            }
            ShiftKind::Rol => {
                let r = ((dst << count_mod) | (dst >> bits.saturating_sub(count_usize))) & mask;
                let cf_bit = r & 1;
                (r, cf_bit != 0)
            }
            ShiftKind::Ror => {
                let r = ((dst >> count_mod) | (dst << bits.saturating_sub(count_usize))) & mask;
                let cf_bit = (r >> bits.saturating_sub(1)) & 1;
                (r, cf_bit != 0)
            }
            ShiftKind::Rcl => {
                // {CF, dst} as a (width+1)-bit value with CF at bit `width`, rotated left.
                let total = rot_width;
                let t = u128::from(dst) | (u128::from(cf_in) << bits);
                let total_mask = (u128::from(1_u64) << total).wrapping_sub(1);
                let t = ((t << count_mod) | (t >> (total - count_mod))) & total_mask;
                let cf_bit = (t >> bits) & 1;
                ((t as u64) & mask, cf_bit != 0)
            }
            ShiftKind::Rcr => {
                // The same value rotated right.
                let total = rot_width;
                let t = u128::from(dst) | (u128::from(cf_in) << bits);
                let total_mask = (u128::from(1_u64) << total).wrapping_sub(1);
                let t = ((t >> count_mod) | (t << (total - count_mod))) & total_mask;
                let cf_bit = (t >> bits) & 1;
                ((t as u64) & mask, cf_bit != 0)
            }
        }
    }
}

fn exec_shift(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    kind: ShiftKind,
) -> Result<(), StepExecError> {
    let size = op_size_bytes(instr, 0)?;
    let bits = size.saturating_mul(8);
    let mask = regs::size_mask(size);
    let count_raw = read_op(mem, regs, instr, 1)?;
    let count_raw = u32::try_from(count_raw).unwrap_or(0);
    // 64-bit operands mask the count with 0x3F; narrower operands with 0x1F.
    let count_masked = count_raw
        & if u32::try_from(bits).unwrap_or(u32::MAX) >= QWORD_BITS {
            SHIFT_MASK_64
        } else {
            SHIFT_MASK_32
        };
    // Rotate-through-carry treats the operand as `width + 1` bits (CF + data);
    // plain shifts/rotates reduce modulo the operand width.
    let width = u32::try_from(bits).unwrap_or(64);
    let rot_width = if matches!(kind, ShiftKind::Rcl | ShiftKind::Rcr) {
        width.saturating_add(1)
    } else {
        width
    };
    // Only rotates reduce by the operand width. A narrow shift by more than its
    // width really shifts everything out.
    let count_mod = if matches!(kind, ShiftKind::Shl | ShiftKind::Shr | ShiftKind::Sar) {
        count_masked
    } else if rot_width == 0 {
        0
    } else {
        count_masked % rot_width
    };
    if count_mod == 0 {
        // A rotate by a non-zero multiple of the width leaves the value and
        // still copies the bit it brought round into `CF`.
        if count_masked != 0 && matches!(kind, ShiftKind::Rol | ShiftKind::Ror) {
            let value = read_op(mem, regs, instr, 0)? & mask;
            let bit = if matches!(kind, ShiftKind::Rol) {
                0
            } else {
                bits.saturating_sub(1)
            };
            regs.set_flag(Rflags::CF, (value >> bit) & 1 != 0);
        }
        // Otherwise flags are untouched, but a 32-bit register destination is
        // still written, which clears its upper half.
        if size == 4 && instr.op0_kind() == OpKind::Register {
            let value = read_op(mem, regs, instr, 0)?;
            write_op(mem, regs, instr, 0, value & mask)?;
        }
        return Ok(());
    }
    let ctx = ShiftCtx {
        kind,
        count_mod,
        count_usize: usize::try_from(count_mod).unwrap_or(0),
        bits,
        mask,
        rot_width,
        cf_in: regs.flag(Rflags::CF),
    };
    // The old value has to be the RMW's own, not a pre-load: OF compares old
    // against new, so a separate read could compare two different words.
    //
    // **This branch is currently unreachable**, and that is deliberate, not
    // speculative: no member of the shift/rotate group is `LOCK`-able
    // (`Intel SDM` Vol. 2D lists the LOCK-able set and the shifts are not in it),
    // so iced decodes `F0` before every one of `D0`/`D1`/`D2`/`D3`/`C0`/`C1` as
    // `Code::INVALID` and `exec_shift` is never handed a locked shift. It is kept
    // because the alternative is a *silent* hole: should a decoder relaxation ever
    // let one through, the ordinary path below would turn it into a load-then-store
    // pair with no fault and no diagnostic, which is precisely the defect this
    // whole change is about. The guard is two field reads on the interpreter's
    // shift path; the bug it forecloses is a guest spinlock that does not lock.
    let locked = is_locked_mem_rmw(instr);
    let (dst, result) = if locked {
        let old = locked_mem_rmw(mem, regs, instr, size, |cur| ctx.eval(cur).0)?;
        let new = ctx.eval(old).0;
        (old, new)
    } else {
        let d = read_op(mem, regs, instr, 0)? & mask;
        let new = ctx.eval(d).0;
        (d, new)
    };
    let (_, cf) = ctx.eval(dst);
    regs.set_flag(Rflags::CF, cf);
    // ROL/ROR do not update ZF/SF/PF; SHL/SHR/SAR do.
    if matches!(kind, ShiftKind::Shl | ShiftKind::Shr | ShiftKind::Sar) {
        regs.set_flag(Rflags::ZF, result == 0);
        let sign = regs::size_sign_bit(size);
        regs.set_flag(Rflags::SF, (result & sign) != 0);
        regs.set_flag(Rflags::PF, (result as u8).count_ones().is_multiple_of(2));
    }
    if count_mod == 1 {
        let sign = regs::size_sign_bit(size);
        let width = ctx.bits;
        let of = match kind {
            ShiftKind::Shl => ((result ^ dst) & sign) != 0,
            ShiftKind::Shr => (dst & sign) != 0,
            ShiftKind::Sar => false,
            ShiftKind::Rol => ((result >> width.saturating_sub(1)) ^ (result & 1)) != 0,
            ShiftKind::Ror => {
                let top_bit = (result >> width.saturating_sub(1)) & 1;
                let next_bit = (result >> width.saturating_sub(2)) & 1;
                top_bit != next_bit
            }
            ShiftKind::Rcl => (u64::from(cf) ^ ((result >> width.saturating_sub(1)) & 1)) != 0,
            ShiftKind::Rcr => {
                let top_bit = (result >> width.saturating_sub(1)) & 1;
                let next_bit = (result >> width.saturating_sub(2)) & 1;
                top_bit != next_bit
            }
        };
        regs.set_flag(Rflags::OF, of);
    }
    if !locked {
        write_op(mem, regs, instr, 0, result)?;
    }
    Ok(())
}

/// `shld`/`shrd dst, src, count`: shift `dst`, filling the vacated bits from
/// `src`. The count is masked like a plain shift's; a zero count changes no flag.
/// A 16-bit count past the width is architecturally undefined and comes out as
/// the shift of the `dst:src` pair.
fn exec_double_shift(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    left: bool,
) -> Result<(), StepExecError> {
    let size = op_size_bytes(instr, 0)?;
    let bits = u32::try_from(size.saturating_mul(8)).unwrap_or(QWORD_BITS);
    let mask = regs::size_mask(size);
    let count_raw = u32::try_from(read_op(mem, regs, instr, 2)?).unwrap_or(0);
    let count = count_raw
        & if bits >= QWORD_BITS {
            SHIFT_MASK_64
        } else {
            SHIFT_MASK_32
        };
    let dst = read_op(mem, regs, instr, 0)? & mask;
    if count == 0 {
        // Flags untouched; a 32-bit register destination still zero-extends.
        if size == 4 && instr.op0_kind() == OpKind::Register {
            write_op(mem, regs, instr, 0, dst)?;
        }
        return Ok(());
    }
    let src = read_op(mem, regs, instr, 1)? & mask;
    let (result, cf) = if left {
        // `dst:src`, shifted left; the result is the high half.
        let pair = (u128::from(dst) << bits) | u128::from(src);
        let shifted = pair << count;
        let result = ((shifted >> bits) as u64) & mask;
        let cf = (pair >> (2 * bits - count)) & 1 != 0;
        (result, cf)
    } else {
        // `src:dst`, shifted right; the result is the low half.
        let pair = (u128::from(src) << bits) | u128::from(dst);
        let result = ((pair >> count) as u64) & mask;
        let cf = (pair >> (count - 1)) & 1 != 0;
        (result, cf)
    };
    let sign = regs::size_sign_bit(size);
    regs.set_flag(Rflags::CF, cf);
    regs.set_flag(Rflags::ZF, result == 0);
    regs.set_flag(Rflags::SF, (result & sign) != 0);
    regs.set_flag(Rflags::PF, (result as u8).count_ones().is_multiple_of(2));
    if count == 1 {
        regs.set_flag(Rflags::OF, ((result ^ dst) & sign) != 0);
    }
    write_op(mem, regs, instr, 0, result)?;
    Ok(())
}

fn exec_jmp(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let target = branch_target(mem, regs, instr)?;
    regs.rip = target;
    Ok(())
}

fn exec_jcc(regs: &mut RegFile, instr: &Instruction, taken: bool) {
    if taken {
        regs.rip = instr.near_branch_target();
    }
}

fn exec_call(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    return_ip: u64,
) -> Result<(), StepExecError> {
    // EA for `call [rsp+…]` must use RSP *before* the return-address push
    // (Intel SDM / Unicorn). Pushing first made us read [rsp+disp-8].
    let target = branch_target(mem, regs, instr)?;
    push_n(mem, regs, return_ip, 8)?;
    regs.rip = target;
    Ok(())
}

fn exec_ret(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let return_address = pop_n(mem, regs, 8)?;
    // ret imm16: pop then add imm to RSP
    if instr.op_count() >= 1 && instr.op0_kind() == OpKind::Immediate16 {
        let imm = instr.immediate(0);
        regs.set_rsp(regs.rsp().wrapping_add(imm));
    }
    regs.rip = return_address;
    Ok(())
}

/// `XCHG r, r/m` — swap. The memory form is **implicitly locked** on x86-64 even
/// without a `LOCK` prefix, so the memory side must be a single
/// read-modify-write: a plain load followed by a separate store gives a guest
/// spinlock (`pthread_spin_lock` and friends) no mutual exclusion at all, and
/// the lock word ends up `0` ("held") with no holder.
fn exec_xchg(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let kind0 = instr.op0_kind();
    let kind1 = instr.op1_kind();
    if kind0 != OpKind::Memory && kind1 != OpKind::Memory {
        let a = read_op(mem, regs, instr, 0)?;
        let b = read_op(mem, regs, instr, 1)?;
        write_op(mem, regs, instr, 0, b)?;
        write_op(mem, regs, instr, 1, a)?;
        return Ok(());
    }

    // mem,reg / reg,mem — one atomic exchange against the memory operand.
    let (mem_op, reg_op) = if kind0 == OpKind::Memory {
        (0, 1)
    } else {
        (1, 0)
    };
    let size = op_size_bytes(instr, mem_op)?;
    let addr = effective_address(regs, instr)?;
    let mask = regs::size_mask(size);
    let reg_val = read_op(mem, regs, instr, reg_op)? & mask;
    let old = atomic_rmw(mem, addr, size, |_cur| reg_val)?;
    // The register side gets the old memory value; the memory side is done.
    write_op(mem, regs, instr, reg_op, old)?;
    Ok(())
}

/// `XADD r/m, r` — temp = dest; dest = dest + src; src = temp. Flags as ADD.
///
/// `LOCK XADD` with a memory destination is a genuine atomic RMW (this is what
/// `InterlockedIncrement`-style guest code compiles to), so it goes through
/// [`atomic_rmw`] — which, unlike a load/store pair, keeps mutual exclusion for
/// sub-word and unaligned operands too.
fn exec_xadd(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let size = op_size_bytes(instr, 0)?;
    let mask = regs::size_mask(size);
    let src = read_op(mem, regs, instr, 1)? & mask;

    if instr.has_lock_prefix() && instr.op0_kind() == OpKind::Memory {
        let addr = effective_address(regs, instr)?;
        let old = atomic_rmw(mem, addr, size, |cur| cur.wrapping_add(src) & mask)? & mask;
        let sum = old.wrapping_add(src) & mask;
        // Operand 1 is always a register — write original dest value.
        write_op(mem, regs, instr, 1, old)?;
        regs::set_add_flags(regs, old, src, sum, size);
        return Ok(());
    }

    let dest = read_op(mem, regs, instr, 0)? & mask;
    let sum = dest.wrapping_add(src) & mask;
    // The destination is written last (`xadd r, r` keeps the sum) — except a
    // memory one, whose address may use the source register.
    if instr.op0_kind() == OpKind::Memory {
        write_op(mem, regs, instr, 0, sum)?;
        write_op(mem, regs, instr, 1, dest)?;
    } else {
        write_op(mem, regs, instr, 1, dest)?;
        write_op(mem, regs, instr, 0, sum)?;
    }
    regs::set_add_flags(regs, dest, src, sum, size);
    Ok(())
}

/// Whether `instr` is a memory read-modify-write carrying an explicit `LOCK`
/// prefix, and therefore owes the guest a single atomic update.
///
/// This is the interpreter's half of the translator's contract: a `LOCK`ed
/// memory form is left to the interpreter rather than translated, so it must
/// actually be atomic here. Note this tests
/// the **prefix**, not the architectural implicit lock — only `XCHG` and
/// `CMPXCHG` have an implicitly locked memory form, and each of those is
/// unconditional in its own handler. The ALU / unary / shift group is lockable
/// but *not* implicitly locked, so a bare `add [rbx], eax` stays an ordinary load
/// plus store and only `lock add [rbx], eax` takes the path below.
fn is_locked_mem_rmw(instr: &Instruction) -> bool {
    instr.has_lock_prefix() && instr.op0_kind() == OpKind::Memory
}

/// Atomic read-modify-write of the memory destination of `instr`.
///
/// Returns the value the word held **before** `f` updated it. Every caller needs
/// that old value for its flags, and taking it from the RMW rather than from a
/// separate pre-load is the whole point: a pre-load would reintroduce exactly the
/// race this removes. The new value is stored inside `atomic_rmw`, so the caller
/// must not write the destination back.
///
/// `f` may run more than once under contention, so it must be pure. It closes
/// over already-decoded register operands and the carry flag, which are per-engine
/// and cannot change while the lock is held.
fn locked_mem_rmw<F>(
    mem: &GuestMemory,
    regs: &RegFile,
    instr: &Instruction,
    size: usize,
    f: F,
) -> Result<u64, StepExecError>
where
    F: Fn(u64) -> u64,
{
    let addr = effective_address(regs, instr)?;
    let mask = regs::size_mask(size);
    let old = atomic_rmw(mem, addr, size, |cur| f(cur & mask) & mask)?;
    Ok(old & mask)
}

/// The `ADD`/`ADC`/`SUB`/`SBB`/`XOR`/`OR`/`AND` result, as a pure function of the
/// masked operands — so the locked memory path can hand it to [`locked_mem_rmw`]
/// and the unlocked path can call it directly. One definition, two callers.
fn arith_result(op: ArithOp, d: u64, s: u64, cf: u64) -> u64 {
    match op {
        ArithOp::Add => d.wrapping_add(s),
        ArithOp::Adc => d.wrapping_add(s).wrapping_add(cf),
        ArithOp::Sub | ArithOp::Cmp => d.wrapping_sub(s),
        ArithOp::Sbb => d.wrapping_sub(s).wrapping_sub(cf),
        ArithOp::Xor => d ^ s,
        ArithOp::Or => d | s,
        ArithOp::And => d & s,
    }
}

/// Bit-preserving `u32 -> i32` (and back) for the atomic boundary.
///
/// Same `from_le_bytes`/`to_le_bytes` round trip `atomic_rmw`'s 64-bit arms use;
/// endianness cancels, and it keeps the `as_conversions` lint out.
fn bits_i32(v: u64) -> i32 {
    i32::from_le_bytes(u32::try_from(v & 0xffff_ffff).unwrap_or(0).to_le_bytes())
}

fn bits_u32(v: i32) -> u64 {
    u64::from(u32::from_le_bytes(v.to_le_bytes()))
}

fn bits_i64(v: u64) -> i64 {
    i64::from_le_bytes(v.to_le_bytes())
}

fn bits_u64(v: i64) -> u64 {
    u64::from_le_bytes(v.to_le_bytes())
}

/// Host-side locks backing the RMW fallback path (see [`rmw_fallback_lock`]).
///
/// Deliberately a fixed-size striped table rather than a per-address map: the
/// RMW is a handful of instructions wide, so a wrong-but-narrow stripe only
/// costs a little serialisation, whereas a growable map would be a new
/// process-global data structure on the guest's hottest spin path.
const RMW_STRIPES: usize = 256;
static RMW_FALLBACK_LOCKS: [Mutex<()>; RMW_STRIPES] = [const { Mutex::new(()) }; RMW_STRIPES];
/// Serialisation point for a stripe the table cannot supply. Unreachable while
/// `RMW_STRIPES` is a power of two and the index is masked, but present so the
/// fallback can never degrade into an unsynchronised RMW.
static RMW_FALLBACK_OVERFLOW: Mutex<()> = Mutex::new(());

fn lock_unpoisoned(cell: &'static Mutex<()>) -> MutexGuard<'static, ()> {
    // A panicked RMW leaves no invariant to protect: the memory word is still
    // a valid x86 word, so keep going rather than cascade-poison.
    crate::lock::lock_unpoisoned(cell)
}

/// The host lock that serialises the non-`host_span` RMW path for `addr`.
///
/// `host_span` only yields a pointer for a naturally aligned 4/8-byte operand,
/// but x86 permits an atomic RMW at *any* alignment. Those cases (plus RX code
/// pages, which `host_span` refuses to write so SMC goes through `write`) take
/// this lock instead — mutual exclusion is exactly what a guest spinlock needs,
/// and it is strictly stronger than the load-then-store it replaces.
fn rmw_fallback_lock(addr: u64) -> MutexGuard<'static, ()> {
    // Mix the low byte with the page offset so both a single hot lock word and a
    // dense array of small words spread across stripes.
    let mask = u64::try_from(RMW_STRIPES - 1).unwrap_or(u64::MAX);
    let stripe = usize::try_from((addr ^ (addr >> 12)) & mask).unwrap_or(0);
    match RMW_FALLBACK_LOCKS.get(stripe) {
        Some(cell) => lock_unpoisoned(cell),
        None => lock_unpoisoned(&RMW_FALLBACK_OVERFLOW),
    }
}

/// Atomic read-modify-write of the `size`-byte guest word at `addr`.
///
/// Returns the value the word held before the update. `f` computes the new
/// value from the old one and must be pure (it may run more than once under
/// contention).
///
/// **Permission oracle.** The fast path calls `mem.host_span(addr, size, true)`,
/// which runs the software page-permission check (SPC) and arena walk before
/// returning a host pointer, exactly as the previous `atomic_fetch_add` did —
/// the RMW never writes guest memory through a path that skips it. The fallback
/// path takes the host lock and then goes through the ordinary checked
/// `mem.read` / `mem.write`, so a read-only or unmapped word still faults with
/// the access-type-tagged `InvalidMemory` the guest expects.
fn atomic_rmw<F>(mem: &GuestMemory, addr: u64, size: usize, f: F) -> Result<u64, StepExecError>
where
    F: Fn(u64) -> u64,
{
    if let Some(old) = host_atomic_rmw(mem, addr, size, &f) {
        return Ok(old);
    }
    let _guard = rmw_fallback_lock(addr);
    let old = read_mem_value(mem, addr, size)?;
    let new = f(old);
    write_mem_value(mem, addr, new, size)?;
    Ok(old)
}

/// Host-atomic arm of [`atomic_rmw`]: a naturally aligned 4/8-byte word inside a
/// writable `host_span` becomes a real SeqCst RMW. `None` means "not host
/// atomic" (sub-word, unaligned, unmapped, or permission/exec denied) and the
/// caller must take the locked fallback.
fn host_atomic_rmw<F>(mem: &GuestMemory, addr: u64, size: usize, f: &F) -> Option<u64>
where
    F: Fn(u64) -> u64,
{
    use std::sync::atomic::{AtomicI32, AtomicI64, Ordering};
    match size {
        4 if addr.is_multiple_of(4) => {
            let host = mem.host_span(addr, 4, true)?;
            // SAFETY: host_span checked SPC+arena and write permission; the
            // 4-byte alignment the atomic type needs is checked above, and
            // soft-translate preserves it.
            #[expect(unsafe_code)]
            let atom = unsafe { &*(host.cast::<AtomicI32>()) };
            let mut cur = atom.load(Ordering::SeqCst);
            loop {
                let new = bits_i32(f(bits_u32(cur)));
                match atom.compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst) {
                    Ok(_) => return Some(bits_u32(cur)),
                    // Another guest engine won the race: retry on its value.
                    Err(actual) => cur = actual,
                }
            }
        }
        8 if addr.is_multiple_of(8) => {
            let host = mem.host_span(addr, 8, true)?;
            // SAFETY: as the 4-byte arm — 8-byte alignment checked above.
            #[expect(unsafe_code)]
            let atom = unsafe { &*(host.cast::<AtomicI64>()) };
            let mut cur = atom.load(Ordering::SeqCst);
            loop {
                let new = bits_i64(f(bits_u64(cur)));
                match atom.compare_exchange(cur, new, Ordering::SeqCst, Ordering::SeqCst) {
                    Ok(_) => return Some(bits_u64(cur)),
                    Err(actual) => cur = actual,
                }
            }
        }
        // 8/16-bit and unaligned lock RMW: rare, and taken under the host lock.
        _ => None,
    }
}

/// Atomic compare-and-exchange of the `size`-byte guest word at `addr`:
/// store `new` iff the word currently equals `expected`.
///
/// Returns the value the word actually held (equal to `expected` on success),
/// never a torn or stale read. `expected` and `new` must already be masked to
/// `size` bytes — only the low `size` bytes are compared and stored, matching
/// x86. Used by `CMPXCHG r/m, r`, which is implicitly locked on x86-64 just
/// like `XCHG`.
fn atomic_cas(
    mem: &GuestMemory,
    addr: u64,
    size: usize,
    expected: u64,
    new: u64,
) -> Result<u64, StepExecError> {
    use std::sync::atomic::{AtomicI32, AtomicI64, Ordering};
    // Host-atomic arm: aligned 4/8-byte word, permissions checked by host_span.
    let host = match size {
        4 if addr.is_multiple_of(4) => mem.host_span(addr, 4, true).map(|h| {
            // SAFETY: host_span checked SPC+arena and write permission; the
            // 4-byte alignment the atomic type needs is checked above.
            #[expect(unsafe_code)]
            let atom = unsafe { &*(h.cast::<AtomicI32>()) };
            match atom.compare_exchange(
                bits_i32(expected),
                bits_i32(new),
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                // CAS success: the word held `expected`.
                Ok(_) => Ok(expected),
                Err(actual) => Ok(bits_u32(actual)),
            }
        }),
        8 if addr.is_multiple_of(8) => mem.host_span(addr, 8, true).map(|h| {
            // SAFETY: as the 4-byte arm — 8-byte alignment checked above.
            #[expect(unsafe_code)]
            let atom = unsafe { &*(h.cast::<AtomicI64>()) };
            match atom.compare_exchange(
                bits_i64(expected),
                bits_i64(new),
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                // CAS success: the word held `expected`.
                Ok(_) => Ok(expected),
                Err(actual) => Ok(bits_u64(actual)),
            }
        }),
        // Sub-word, unaligned, unmapped or exec-page: locked fallback.
        _ => None,
    };
    if let Some(outcome) = host {
        return outcome;
    }

    // Locked fallback: still mutually exclusive, still permission-checked.
    let _guard = rmw_fallback_lock(addr);
    let old = read_mem_value(mem, addr, size)?;
    if old == expected {
        write_mem_value(mem, addr, new, size)?;
    }
    Ok(old)
}

/// `CMPXCHG8B m64` — compare `EDX:EAX` with the operand; if equal store
/// `ECX:EBX` and set `ZF`, else load the operand into `EDX:EAX` and clear it.
/// No other flag changes, and a match leaves `RAX` and `RDX` whole.
fn exec_cmpxchg8b(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let low = u64::from(u32::MAX);
    let pair = |lo: u64, hi: u64| (lo & low) | (hi << 32);
    let addr = effective_address(regs, instr)?;
    let expected = pair(regs.gpr(0), regs.gpr(2));
    let new = pair(regs.gpr(3), regs.gpr(1));
    let old = atomic_cas(mem, addr, 8, expected, new)?;
    regs.set_flag(Rflags::ZF, old == expected);
    if old != expected {
        regs.set_gpr(0, old & low);
        regs.set_gpr(2, old >> 32);
    }
    Ok(())
}

/// `CMPXCHG r/m, r` — compare ACC with dest; if equal write src→dest and ZF=1, else dest→ACC and ZF=0.
///
/// Flags follow a CMP of ACC vs dest (same width). The memory form is a true
/// read-modify-write on x86-64 (implicitly locked, like `XCHG`), so it goes
/// through [`atomic_cas`] rather than a load/store pair — the guest is 1:1 on
/// host threads now, so a non-atomic CAS has no mutual exclusion either.
fn exec_cmpxchg(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let size = op_size_bytes(instr, 0)?;
    let mask = regs::size_mask(size);
    let acc = accumulator_value(regs, size)? & mask;
    let src = read_op(mem, regs, instr, 1)? & mask;
    let mem_dest = instr.op0_kind() == OpKind::Memory;

    // Perform the RMW first, then derive the flags from it: a speculative
    // compare before the exchange would race with the other engines.
    let dest = (if mem_dest {
        let addr = effective_address(regs, instr)?;
        atomic_cas(mem, addr, size, acc, src)?
    } else {
        read_op(mem, regs, instr, 0)?
    }) & mask;

    // Flags as if CMP ACC, dest.
    let result = acc.wrapping_sub(dest);
    regs::set_sub_flags(regs, acc, dest, result, size);

    if regs.flag(Rflags::ZF) {
        // The memory form already stored `src` inside `atomic_cas`; a register
        // destination still needs it written (ACC takes the source, not itself).
        if !mem_dest {
            write_op(mem, regs, instr, 0, src)?;
        }
    } else {
        write_accumulator(regs, size, dest)?;
    }
    Ok(())
}

fn accumulator_value(regs: &RegFile, size: usize) -> Result<u64, StepExecError> {
    match size {
        1 => Ok(regs.read_reg(Register::AL)?),
        2 => Ok(regs.read_reg(Register::AX)?),
        4 => Ok(regs.read_reg(Register::EAX)?),
        _ => Ok(regs.rax()),
    }
}

fn write_accumulator(regs: &mut RegFile, size: usize, value: u64) -> Result<(), StepExecError> {
    match size {
        1 => Ok(regs.write_reg(Register::AL, value)?),
        2 => Ok(regs.write_reg(Register::AX, value)?),
        4 => Ok(regs.write_reg(Register::EAX, value)?),
        _ => {
            regs.set_rax(value);
            Ok(())
        }
    }
}

/// Shared renderer for mnemonic-keyed diagnostic histograms.
///
/// Scans `counts` (indexed by iced mnemonic discriminant), sorts nonzero
/// entries by count descending, and renders up to 60 rows
/// (`count  tenths-of-a-percent%  name`), an overflow note, and the
/// `--- end ---` footer, bracketed by `make_header(total)`. Returns an empty
/// Vec when every counter is zero and `omit_if_empty` is set (a sampled
/// histogram stays quiet until samples exist; the interpreter dump always prints
/// its bracket lines).
pub(crate) fn render_mnemonic_histogram(
    counts: &[AtomicU64],
    omit_if_empty: bool,
    make_header: impl FnOnce(u64) -> String,
) -> Vec<String> {
    let mut pairs: Vec<(u64, usize)> = Vec::new();
    for (i, c) in counts.iter().enumerate() {
        let count = c.load(Ordering::Relaxed);
        if count > 0 {
            pairs.push((count, i));
        }
    }
    if omit_if_empty && pairs.is_empty() {
        return Vec::new();
    }
    pairs.sort_by_key(|a| std::cmp::Reverse(a.0));
    let total: u64 = pairs.iter().map(|(c, _)| *c).sum();
    let mut lines = vec![make_header(total)];
    let show = pairs.len().min(60);
    for (count, idx) in pairs.iter().take(show) {
        let name = Mnemonic::try_from(*idx)
            .map_or_else(|_| format!("Mnemonic({idx})"), |m| format!("{m:?}"));
        // Integer tenths of a percent (avoid f64 cast_precision_loss).
        let pct = count.saturating_mul(1000).checked_div(total).unwrap_or(0);
        lines.push(format!("{count:>10}  {:3}.{}%  {name}", pct / 10, pct % 10));
    }
    if pairs.len() > show {
        lines.push(format!("  … {} more mnemonics", pairs.len() - show));
    }
    lines.push("--- end ---".to_owned());
    lines
}

/// Dump iced-interpreter mnemonic counters to stderr (sorted by count).
/// Activated by `WIE_EXEC_TRACE=1`. Call after a guest session ends.
pub fn dump_iced_counters() {
    if !*ICED_TRACE_ENABLED {
        return;
    }
    for line in render_mnemonic_histogram(&ICED_COUNTERS, false, |total| {
        format!("--- iced-interp mnemonic counts (total={total}) ---")
    }) {
        tracing::error!("{line}");
    }
}

fn branch_target(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<u64, StepExecError> {
    match instr.op0_kind() {
        OpKind::NearBranch64 | OpKind::NearBranch32 | OpKind::NearBranch16 => {
            Ok(instr.near_branch_target())
        }
        OpKind::Register => Ok(regs.read_reg(instr.op_register(0))?),
        OpKind::Memory => read_op(mem, regs, instr, 0),
        other => Err(StepExecError::Cpu(CpuError::Message(format!(
            "unsupported branch op kind {other:?}"
        )))),
    }
}

fn push_n(
    mem: &GuestMemory,
    regs: &mut RegFile,
    value: u64,
    size: usize,
) -> Result<(), StepExecError> {
    let new_rsp = regs.rsp().wrapping_sub(u64::try_from(size).unwrap_or(8));
    write_mem_value(mem, new_rsp, value, size)?;
    regs.set_rsp(new_rsp);
    Ok(())
}

fn pop_n(mem: &GuestMemory, regs: &mut RegFile, size: usize) -> Result<u64, StepExecError> {
    let rsp = regs.rsp();
    let popped = read_mem_value(mem, rsp, size)?;
    regs.set_rsp(rsp.wrapping_add(u64::try_from(size).unwrap_or(8)));
    Ok(popped)
}

fn pop64(mem: &GuestMemory, regs: &mut RegFile) -> Result<u64, StepExecError> {
    pop_n(mem, regs, 8)
}

fn read_op(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    op: u32,
) -> Result<u64, StepExecError> {
    match instr.op_kind(op) {
        OpKind::Register => Ok(regs.read_reg(instr.op_register(op))?),
        OpKind::Memory => {
            let addr = effective_address(regs, instr)?;
            let size = memory_op_size(instr)?;
            read_mem_value(mem, addr, size)
        }
        OpKind::Immediate8
        | OpKind::Immediate8_2nd
        | OpKind::Immediate16
        | OpKind::Immediate32
        | OpKind::Immediate64
        | OpKind::Immediate8to16
        | OpKind::Immediate8to32
        | OpKind::Immediate8to64
        | OpKind::Immediate32to64 => Ok(instr.immediate(op)),
        other => Err(StepExecError::Cpu(CpuError::Message(format!(
            "unsupported op kind {other:?} for read"
        )))),
    }
}

fn write_op(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    op: u32,
    value: u64,
) -> Result<(), StepExecError> {
    let size = op_size_bytes(instr, op)?;
    write_op_sized(mem, regs, instr, op, value, size)
}

fn write_op_sized(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    op: u32,
    value: u64,
    size: usize,
) -> Result<(), StepExecError> {
    match instr.op_kind(op) {
        OpKind::Register => {
            let reg = instr.op_register(op);
            // write_reg applies 8/16 merge and 32-bit zero-extend from reg.size().
            let _ = size;
            regs.write_reg(reg, value)?;
            Ok(())
        }
        OpKind::Memory => {
            let addr = effective_address(regs, instr)?;
            write_mem_value(mem, addr, value, size)
        }
        other => Err(StepExecError::Cpu(CpuError::Message(format!(
            "unsupported op kind {other:?} for write"
        )))),
    }
}

fn op_size_bytes(instr: &Instruction, op: u32) -> Result<usize, StepExecError> {
    match instr.op_kind(op) {
        OpKind::Register => Ok(instr.op_register(op).size()),
        OpKind::Memory => memory_op_size(instr),
        OpKind::Immediate8 | OpKind::Immediate8_2nd => Ok(1),
        OpKind::Immediate16 | OpKind::Immediate8to16 => Ok(2),
        OpKind::Immediate32 | OpKind::Immediate8to32 => Ok(4),
        OpKind::Immediate64 | OpKind::Immediate8to64 | OpKind::Immediate32to64 => Ok(8),
        other => Err(StepExecError::Cpu(CpuError::Message(format!(
            "cannot size op kind {other:?}"
        )))),
    }
}

fn memory_op_size(instr: &Instruction) -> Result<usize, StepExecError> {
    let size = match instr.memory_size() {
        MemorySize::UInt8 | MemorySize::Int8 => 1,
        MemorySize::UInt16 | MemorySize::Int16 => 2,
        MemorySize::UInt32 | MemorySize::Int32 => 4,
        MemorySize::UInt64 | MemorySize::Int64 | MemorySize::QwordOffset | MemorySize::SegPtr64 => {
            8
        }
        other => {
            // Fallback: use size of the other operand if register.
            if instr.op_count() > 0 && instr.op0_kind() == OpKind::Register {
                return Ok(instr.op_register(0).size());
            }
            if instr.op_count() > 1 && instr.op1_kind() == OpKind::Register {
                return Ok(instr.op_register(1).size());
            }
            return Err(StepExecError::Cpu(CpuError::Message(format!(
                "unsupported memory size {other:?}"
            ))));
        }
    };
    Ok(size)
}

pub(crate) fn effective_address(regs: &RegFile, instr: &Instruction) -> Result<u64, StepExecError> {
    // iced stores the absolute address for RIP/EIP-relative in memory_displacement64().
    // For other bases, displacement is a signed offset added to base+index*scale.
    let base = instr.memory_base();
    if base == Register::RIP || base == Register::EIP {
        return Ok(instr.memory_displacement64());
    }

    let mut addr = instr.memory_displacement64();
    // Mirror iced's virtual_address path: it adds the raw displacement, then
    // masks to the address size.
    if base != Register::None {
        addr = addr.wrapping_add(regs.read_reg(base)?);
    }
    let index = instr.memory_index();
    if index != Register::None {
        let scale = u64::from(instr.memory_index_scale());
        let idx_val = regs.read_reg(index)?;
        addr = addr.wrapping_add(idx_val.wrapping_mul(scale));
    }
    // A `67h` address wraps at 32 bits.
    if base.is_gpr32() || index.is_gpr32() {
        addr &= u64::from(u32::MAX);
    }

    // FS/GS segment overrides (x64: FS and GS are the only meaningful segments).
    // Windows x64 uses GS:0 as the per-thread TEB base, which lives at
    // `regs.gs_base()` — the engine's bound TEB page, NOT a process-wide
    // constant. The base is added to the offset *after* it has wrapped.
    // `lea` takes no segment base, whatever its prefix says.
    let seg = instr.memory_segment();
    if (seg == Register::GS || seg == Register::FS) && instr.mnemonic() != Mnemonic::Lea {
        addr = addr.wrapping_add(regs.gs_base());
    }
    Ok(addr)
}

pub(crate) fn read_mem_value(
    mem: &GuestMemory,
    addr: u64,
    size: usize,
) -> Result<u64, StepExecError> {
    if size == 0 || size > 8 {
        return Err(StepExecError::Cpu(CpuError::Message(format!(
            "bad mem read size {size}"
        ))));
    }
    let mut buf = [0_u8; 8];
    let slice = buf
        .get_mut(..size)
        .ok_or_else(|| StepExecError::Cpu(CpuError::Message("mem read buffer".into())))?;
    if let Err(e) = mem.read(addr, slice) {
        drop(e);
        return Err(StepExecError::InvalidMemory(InvalidMem {
            access_type: AccessType::Read,
            address: addr,
            size: i32::try_from(size).unwrap_or(0),
            value: 0,
        }));
    }
    Ok(match size {
        1 => u64::from(buf[0]),
        2 => u64::from(u16::from_le_bytes([buf[0], buf[1]])),
        4 => u64::from(u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]])),
        8 => u64::from_le_bytes(buf),
        _ => 0,
    })
}

pub(crate) fn write_mem_value(
    mem: &GuestMemory,
    addr: u64,
    value: u64,
    size: usize,
) -> Result<(), StepExecError> {
    if size == 0 || size > 8 {
        return Err(StepExecError::Cpu(CpuError::Message(format!(
            "bad mem write size {size}"
        ))));
    }
    let bytes = value.to_le_bytes();
    let slice = bytes
        .get(..size)
        .ok_or_else(|| StepExecError::Cpu(CpuError::Message("mem write buffer".into())))?;
    if let Err(e) = mem.write(addr, slice) {
        drop(e);
        return Err(StepExecError::InvalidMemory(InvalidMem {
            access_type: AccessType::Write,
            address: addr,
            size: i32::try_from(size).unwrap_or(0),
            value: i64::try_from(value).unwrap_or(0),
        }));
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod address_size_tests {
    use super::*;
    use iced_x86::{Decoder, DecoderOptions};

    fn address_of(code: &[u8], regs: &RegFile) -> u64 {
        let instr = Decoder::with_ip(64, code, 0x1000, DecoderOptions::NONE).decode();
        effective_address(regs, &instr).expect("address")
    }

    #[test]
    fn a_32_bit_address_wraps_before_the_segment_base() {
        let mut regs = RegFile::new();
        regs.set_gpr_public(1, 0xffff_ffff_ffff_fff0); // rcx
        regs.set_gpr_public(2, 0x4000_0001); // rdx
        // `lea rax,[ecx+edx*4+0x20]`
        assert_eq!(
            address_of(&[0x67, 0x48, 0x8d, 0x44, 0x91, 0x20], &regs),
            0x14
        );
        // `lea eax,[ecx-8]`: a negative displacement under the same wrap.
        assert_eq!(address_of(&[0x67, 0x8d, 0x41, 0xf8], &regs), 0xffff_ffe8);
        // `mov eax,gs:[ecx+0x20]`: the base is added to the wrapped offset.
        regs.set_gs_base(0x7fff_0000_0000);
        assert_eq!(
            address_of(&[0x65, 0x67, 0x8b, 0x41, 0x20], &regs),
            0x7fff_0000_0010
        );
        // A 64-bit address does not wrap.
        assert_eq!(address_of(&[0x48, 0x8d, 0x41, 0x20], &regs), 0x10);
        // `lea rax,gs:[ecx+0x20]` takes no segment base.
        assert_eq!(
            address_of(&[0x65, 0x67, 0x48, 0x8d, 0x41, 0x20], &regs),
            0x10
        );
    }
}
