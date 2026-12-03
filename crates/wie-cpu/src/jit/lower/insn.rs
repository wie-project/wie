//! Per-instruction lowering (`lower_insn`) with lazy-flag machinery and the
//! deferred-shift/flag state.

use super::emit::MemEnv;
use super::err::LowerError;
use super::flags::{
    FlagState, clear_flags, flag_bit, flags_add, flags_logic, flags_sub, flags_zs_pf, iconst_u64,
    lower_inc_dec_lazy, lower_neg_lazy, lower_not, pack_state, packed_word, replace_flag,
    select_flag,
};
use super::gpr::{
    Arith, flags_adc, flags_sbb, lower_arith_carry_lazy, lower_arith_lazy, lower_bit_test_op,
    lower_bsf, lower_bsr, lower_bswap, lower_cbw, lower_cmp_test_lazy, lower_cmpxchg,
    lower_cmpxchg16b, lower_cqto, lower_cwd, lower_cwde_cdqe, lower_div, lower_imul, lower_lea,
    lower_leave, lower_lzcnt, lower_mov, lower_movx, lower_pop, lower_popfq, lower_push,
    lower_pushfq, lower_xadd, lower_xchg, sext_to_i64,
};
use super::sse::{
    lower_sse_int_binop, lower_sse_mov, lower_sse_movd, lower_sse_movhlps, lower_sse_movhps,
    lower_sse_movlpd, lower_sse_movmsk, lower_sse_movq, lower_sse_pmovmskb, lower_sse_pshufd,
    lower_sse_pshuflw_hw, lower_sse_punpck, lower_sse_punpck_lanes, lower_sse_shufpd, sse_int_op,
    sse_shift_op,
};
use super::sse_fp::{
    FloatBinOp, FloatWidth, lower_sse_bitwise, lower_sse_byte_shift, lower_sse_comis,
    lower_sse_cvt_fp_to_gpr, lower_sse_cvt_gpr_to_fp, lower_sse_cvt_packed,
    lower_sse_cvt_scalar_preserve, lower_sse_cvtdq2pd, lower_sse_cvtpd_packed, lower_sse_cvtps2pd,
    lower_sse_fp_binop_packed, lower_sse_fp_binop_scalar, lower_sse_fp_unop_packed,
    lower_sse_fp_unop_scalar, lower_sse_packed_fp, lower_sse_pshufb, lower_sse_scalar_fp,
    lower_sse_shift,
};
use super::{SseBit, lower_cmov, lower_setcc, lower_shift_lazy};

use crate::exec::{self};
use crate::regs::Rflags;
use cranelift::prelude::*;
use iced_x86::{Instruction, Mnemonic, OpKind};

#[derive(Clone, Copy)]
pub(super) enum ShiftKind {
    Shl,
    Shr,
    Sar,
    Rol,
    Ror,
    Rcl,
    Rcr,
}

/// Deferred flag computation from the last flag-writing ALU (lazy flags).
#[derive(Clone, Copy)]
pub(super) enum PendingFlags {
    None,
    Add {
        a: Value,
        b: Value,
        res: Value,
        bits: u32,
    },
    Sub {
        a: Value,
        b: Value,
        res: Value,
        bits: u32,
    },
    Logic {
        res: Value,
        bits: u32,
        /// The `(d, s, r)` whose AF this logical op **inherits**.
        ///
        /// AF is the one flag a logical op keeps, and it is the one flag a
        /// pending writer knows how to produce. Without this, `cmp; and` lost it:
        /// the `Logic` record overwrites the `Sub` record before the `Sub` was
        /// ever materialised, so AF came from the entry word instead of from the
        /// `cmp`. Measured as interpreter `0x256` vs compiled block `0x246` on
        /// `cmp eax,ebx; and eax,ebx; pushfq` with `eax=1, ebx=2`.
        /// Folded `d ^ s ^ r` of the writer this record replaced.
        af_from: Option<Value>,
    },
    /// ADC: `res = a + b + cf`. Deferred like every other writer — the chain's
    /// next link reads CF from the predicate ([`pending_cf`]), not from the
    /// word, so an `adc` chain never packs one.
    Adc {
        a: Value,
        b: Value,
        /// Carry-in, as a **widened I64 0/1 lane** (`select_flag`), never an i1:
        /// `assign_adc` adds it to an operand.
        cf: Value,
        res: Value,
        bits: u32,
    },
    /// SBB: `res = a - b - cf`.
    Sbb {
        a: Value,
        b: Value,
        cf: Value,
        res: Value,
        bits: u32,
    },
    /// INC: add 1, but **preserve CF** on flush.
    Inc {
        a: Value,
        res: Value,
        bits: u32,
    },
    /// DEC: sub 1, preserve CF.
    Dec {
        a: Value,
        res: Value,
        bits: u32,
    },
    /// Shift/rotate: materialize CF/OF/(ZF/SF/PF) on flush.
    /// `count_mod == 0` is never stored (flags unchanged → leave prior pending).
    Shift {
        kind: ShiftKind,
        dst: Value,
        res: Value,
        count_mod: Value,
        bits: u32,
    },
}

/// Apply the deferred flags to the SSA state **without** building the packed
/// word.
///
/// The word is an observation, not the authority: a block whose flags are only
/// read by its own consumers (a `jcc`, a `setcc`) never needs it, and the edges
/// that do need it (a chain hop, the exit block, a fault) are rare enough to pay
/// for it there. Callers that use `*rflags` afterwards must go through
/// [`packed_word`](super::flags::packed_word), which re-derives it from the
/// state on demand.
pub(super) fn flush_pending_deferred(
    bcx: &mut FunctionBuilder<'_>,
    rflags: &mut Value,
    pending: &mut PendingFlags,
    flag_state: &mut Option<FlagState>,
) {
    flush_pending_impl(bcx, rflags, pending, flag_state, false);
}

pub(super) fn flush_pending(
    bcx: &mut FunctionBuilder<'_>,
    rflags: &mut Value,
    pending: &mut PendingFlags,
    flag_state: &mut Option<FlagState>,
) {
    flush_pending_impl(bcx, rflags, pending, flag_state, true);
    // Callers read `*rflags`. After a deferred flush nothing is pending but the
    // word can still be behind the state, so pack it from the state.
    if let Some(state) = flag_state.as_ref() {
        *rflags = packed_word(bcx, Some(state), *rflags);
    }
}

pub(super) fn flush_pending_impl(
    bcx: &mut FunctionBuilder<'_>,
    rflags: &mut Value,
    pending: &mut PendingFlags,
    flag_state: &mut Option<FlagState>,
    materialize: bool,
) {
    match *pending {
        PendingFlags::None => {}
        PendingFlags::Add { a, b, res, bits } => {
            if let Some(fs) = flag_state {
                fs.assign_arith(bcx, a, b, res, bits, false, false);
                if materialize {
                    *rflags = pack_state(bcx, fs);
                }
            } else {
                *rflags = flags_add(bcx, *rflags, a, b, res, bits);
            }
        }
        PendingFlags::Sub { a, b, res, bits } => {
            if let Some(fs) = flag_state {
                fs.assign_arith(bcx, a, b, res, bits, true, false);
                if materialize {
                    *rflags = pack_state(bcx, fs);
                }
            } else {
                *rflags = flags_sub(bcx, *rflags, a, b, res, bits);
            }
        }
        PendingFlags::Logic { res, bits, af_from } => {
            if let Some(fs) = flag_state {
                fs.assign_logic(bcx, res, bits);
                // A logical op keeps AF: take it from the writer this record
                // replaced, which is the only place it exists.
                if let Some(af) = af_from {
                    // Eager for now: the fix costs the five-instruction test here
                    // and is worth it for two engines that agree; the deferral that
                    // moves it to the pack is a separate, measured change.
                    fs.af = crate::jit::lower::flags::af_cond_from(bcx, af);
                }
                if materialize {
                    *rflags = pack_state(bcx, fs);
                }
            } else {
                *rflags = flags_logic(bcx, *rflags, res, bits);
            }
        }
        PendingFlags::Adc {
            a,
            b,
            cf,
            res,
            bits,
        } => {
            if let Some(fs) = flag_state {
                fs.assign_adc(bcx, a, b, cf, res, bits);
                if materialize {
                    *rflags = pack_state(bcx, fs);
                }
            } else {
                *rflags = flags_adc(bcx, *rflags, a, b, cf, res, bits);
            }
        }
        PendingFlags::Sbb {
            a,
            b,
            cf,
            res,
            bits,
        } => {
            if let Some(fs) = flag_state {
                fs.assign_sbb(bcx, a, b, cf, res, bits);
                if materialize {
                    *rflags = pack_state(bcx, fs);
                }
            } else {
                *rflags = flags_sbb(bcx, *rflags, a, b, cf, res, bits);
            }
        }
        PendingFlags::Inc { a, res, bits } => {
            if let Some(fs) = flag_state {
                let one = iconst_u64(bcx, 1);
                // INC preserves CF: assign arith flags but keep the incoming fs.cf.
                fs.assign_arith(bcx, a, one, res, bits, false, true);
                if materialize {
                    *rflags = pack_state(bcx, fs);
                }
            } else {
                let one = iconst_u64(bcx, 1);
                // CF bit value (I64 0/1): live fs.cf (i1) widened, else packed read.
                let cf = flag_bit(bcx, *rflags, Rflags::CF);
                let with = flags_add(bcx, *rflags, a, one, res, bits);
                *rflags = replace_flag(bcx, with, Rflags::CF, cf);
            }
        }
        PendingFlags::Dec { a, res, bits } => {
            if let Some(fs) = flag_state {
                let one = iconst_u64(bcx, 1);
                // DEC preserves CF: assign arith flags but keep the incoming fs.cf.
                fs.assign_arith(bcx, a, one, res, bits, true, true);
                if materialize {
                    *rflags = pack_state(bcx, fs);
                }
            } else {
                let one = iconst_u64(bcx, 1);
                // CF bit value (I64 0/1): live fs.cf (i1) widened, else packed read.
                let cf = flag_bit(bcx, *rflags, Rflags::CF);
                let with = flags_sub(bcx, *rflags, a, one, res, bits);
                *rflags = replace_flag(bcx, with, Rflags::CF, cf);
            }
        }
        PendingFlags::Shift {
            kind,
            dst,
            res,
            count_mod,
            bits,
        } => {
            if let Some(fs) = flag_state {
                // Predicate-direct: shift flags from fs + operands (count_mod==0
                // preserves all fields), pack only for the carrier.
                fs.assign_shift(bcx, kind, dst, res, count_mod, bits);
                if materialize {
                    *rflags = pack_state(bcx, fs);
                }
            } else {
                *rflags = materialize_shift_flags(bcx, *rflags, kind, dst, res, count_mod, bits);
            }
        }
    }
    *pending = PendingFlags::None;
}

/// Materialize shift/rotate flags. If `count_mod == 0`, returns `old_rflags` unchanged.
pub(super) fn materialize_shift_flags(
    bcx: &mut FunctionBuilder<'_>,
    old_rflags: Value,
    kind: ShiftKind,
    dst: Value,
    result: Value,
    count_mod: Value,
    bits: u32,
) -> Value {
    let one = iconst_u64(bcx, 1);
    let zero_c = iconst_u64(bcx, 0);
    let is_zero = bcx.ins().icmp_imm_s(IntCC::Equal, count_mod, 0);
    let is_one = bcx.ins().icmp_imm_s(IntCC::Equal, count_mod, 1);
    let sign = iconst_u64(bcx, 1_u64 << bits.saturating_sub(1).min(63));
    let sb = iconst_u64(bcx, u64::from(bits.saturating_sub(1)));
    // Capture old CF before the match (needed by Rcl/Rcr).
    let old_cf = flag_bit(bcx, old_rflags, Rflags::CF);

    let cf_bit = match kind {
        ShiftKind::Shl => {
            let cm1 = bcx.ins().isub(count_mod, one);
            let t = bcx.ins().ishl(dst, cm1);
            let cf = bcx.ins().ushr(t, sb);
            bcx.ins().band(cf, one)
        }
        ShiftKind::Shr => {
            let cm1 = bcx.ins().isub(count_mod, one);
            let cf = bcx.ins().ushr(dst, cm1);
            bcx.ins().band(cf, one)
        }
        ShiftKind::Sar => {
            let signed = sext_to_i64(bcx, dst, bits);
            let cm1 = bcx.ins().isub(count_mod, one);
            let cf = bcx.ins().ushr(signed, cm1);
            bcx.ins().band(cf, one)
        }
        ShiftKind::Rol => bcx.ins().band(result, one),
        ShiftKind::Ror => {
            let cf = bcx.ins().ushr(result, sb);
            bcx.ins().band(cf, one)
        }
        ShiftKind::Rcl => {
            // Rcl CF = old CF when count_mod==0, else low bit of result
            let rbit = bcx.ins().band(result, one);
            bcx.ins().select(is_zero, old_cf, rbit)
        }
        ShiftKind::Rcr => {
            // Rcr CF = old CF when count_mod==0, else high bit of result
            let rbit = bcx.ins().ushr(result, sb);
            let rbit = bcx.ins().band(rbit, one);
            bcx.ins().select(is_zero, old_cf, rbit)
        }
    };

    let of_cond = match kind {
        ShiftKind::Shl => {
            let x = bcx.ins().bxor(result, dst);
            let b = bcx.ins().band(x, sign);
            bcx.ins().icmp_imm_s(IntCC::NotEqual, b, 0)
        }
        ShiftKind::Shr => {
            let b = bcx.ins().band(dst, sign);
            bcx.ins().icmp_imm_s(IntCC::NotEqual, b, 0)
        }
        ShiftKind::Sar => bcx.ins().icmp_imm_s(IntCC::Equal, zero_c, 1), // false
        ShiftKind::Rol => {
            let hi_sh = bcx.ins().ushr(result, sb);
            let hi = bcx.ins().band(hi_sh, one);
            let lo = bcx.ins().band(result, one);
            bcx.ins().icmp(IntCC::NotEqual, hi, lo)
        }
        ShiftKind::Ror => {
            let hi_sh = bcx.ins().ushr(result, sb);
            let b1 = bcx.ins().band(hi_sh, one);
            let sb2 = iconst_u64(bcx, u64::from(bits.saturating_sub(2)));
            let lo_sh = bcx.ins().ushr(result, sb2);
            let b2 = bcx.ins().band(lo_sh, one);
            bcx.ins().icmp(IntCC::NotEqual, b1, b2)
        }
        ShiftKind::Rcl | ShiftKind::Rcr => {
            // Rcl/Rcr OF = (CF XOR result[63]) when count_mod==1
            let hi = bcx.ins().ushr(result, sb);
            let hi_bit = bcx.ins().band(hi, one);
            bcx.ins().icmp(IntCC::NotEqual, cf_bit, hi_bit)
        }
    };
    let of_new = select_flag(bcx, of_cond, Rflags::OF);
    let old_of = flag_bit(bcx, old_rflags, Rflags::OF);
    let of_merged = bcx.ins().select(is_one, of_new, old_of);

    let mut new_flags = old_rflags;
    let cf_set = bcx.ins().icmp_imm_s(IntCC::NotEqual, cf_bit, 0);
    let cf_on = select_flag(bcx, cf_set, Rflags::CF);
    new_flags = replace_flag(bcx, new_flags, Rflags::CF, cf_on);
    new_flags = replace_flag(bcx, new_flags, Rflags::OF, of_merged);
    if matches!(
        kind,
        ShiftKind::Shl | ShiftKind::Shr | ShiftKind::Sar | ShiftKind::Rcl | ShiftKind::Rcr
    ) {
        new_flags = flags_zs_pf(bcx, new_flags, result, bits);
    }
    // count_mod == 0: architectural flags unchanged
    bcx.ins().select(is_zero, old_rflags, new_flags)
}

// The wide signature is a load-bearing JIT lowering helper carrying the whole lowering env.
/// The six arithmetic flags (`CF PF AF ZF SF OF`) in iced's `RflagsBits`.
const ARITH_FLAGS: u32 = iced_x86::RflagsBits::CF
    | iced_x86::RflagsBits::PF
    | iced_x86::RflagsBits::AF
    | iced_x86::RflagsBits::ZF
    | iced_x86::RflagsBits::SF
    | iced_x86::RflagsBits::OF;

/// For each instruction of a straight-line block body: is every arithmetic flag
/// *dead* after it — overwritten by a later instruction of the same body before
/// anything can read it?
///
/// The scan walks forward from the instruction and stops with a verdict at the
/// first of:
/// - an instruction that **reads** a still-needed flag (`jcc`, `cmovcc`, `adc`,
///   `pushfq`, …) — live;
/// - one that leaves the block (`jmp`, `call`, `ret`, a string op's loop) — live,
///   because the successor is unknown;
/// - a stack, string or `div`/`idiv` instruction — live. These fault on
///   addresses/values the guest cannot predict and are the instructions whose
///   fault edge is pinned to report the *architectural* flags
///   (`a_fault_on_an_implicit_stack_access_reports_the_writers_flags`);
/// - one that **defines** every flag still needed — dead.
///
/// "Defines" is `written | cleared | set` only. An architecturally *undefined*
/// flag is **not** treated as overwritten: `imul`, shifts and `inc` leave the
/// previous writer's ZF/SF/AF/PF/OF in place and the interpreter keeps that
/// value, which is what the flag-consumer tests pin (`jcc_after_an_imul_reads_the_earlier_cmp`,
/// `writers_that_keep_af_do_not_reset_it`). So those instructions are transparent
/// to the scan, not kills.
///
/// Reaching the end of the body is "live": the terminator and the successors
/// are not part of the body.
pub(super) fn flags_dead_after_table(body: &[&Instruction]) -> Vec<bool> {
    flags_dead_after_table_live(body, ARITH_FLAGS)
}

/// What one instruction does to the six arithmetic flags, as a backward scan sees
/// it. The **single** predicate behind both the block-local dead-flag table and
/// the region's cross-block liveness, so the two cannot disagree about which
/// instructions are transparent, which kill and which are opaque.
#[derive(Clone, Copy)]
pub(super) enum FlagEffect {
    /// Anything may observe the flags here (a stack, string or `div` instruction,
    /// a variable-count shift, an instruction that leaves the block): every flag
    /// is live before it.
    Opaque,
    /// `read` flags are consumed; `kill` flags are overwritten whole. Everything
    /// else passes through.
    Transfer { read: u32, kill: u32 },
}

/// Whether `instr` is a shift or rotate whose count is not an immediate.
///
/// A count of zero leaves every flag as it was, so the instruction defines none of
/// them for certain. iced lists them as written; the scan must not believe it.
fn is_variable_count_shift(instr: &Instruction) -> bool {
    use iced_x86::OpKind;
    matches!(
        instr.mnemonic(),
        Mnemonic::Shl
            | Mnemonic::Shr
            | Mnemonic::Sar
            | Mnemonic::Sal
            | Mnemonic::Rol
            | Mnemonic::Ror
            | Mnemonic::Rcl
            | Mnemonic::Rcr
            | Mnemonic::Shld
            | Mnemonic::Shrd
    ) && instr.op_count() >= 2
        && instr.op_kind(instr.op_count() - 1) == OpKind::Register
}

pub(super) fn flag_effect(instr: &Instruction) -> FlagEffect {
    use iced_x86::FlowControl;
    if instr.flow_control() != FlowControl::Next
        || instr.is_stack_instruction()
        || instr.is_string_instruction()
        || matches!(instr.mnemonic(), Mnemonic::Div | Mnemonic::Idiv)
        || is_variable_count_shift(instr)
    {
        return FlagEffect::Opaque;
    }
    FlagEffect::Transfer {
        read: instr.rflags_read() & ARITH_FLAGS,
        kill: (instr.rflags_written() | instr.rflags_cleared() | instr.rflags_set()) & ARITH_FLAGS,
    }
}

/// The flags a block *terminator* consumes: a `jcc` reads its condition, a `jmp`
/// reads none. It is not [`FlagEffect::Opaque`] because its successors' needs are
/// accounted for separately, edge by edge.
pub(super) fn terminator_flag_reads(instr: &Instruction) -> u32 {
    instr.rflags_read() & ARITH_FLAGS
}

/// The flags live **before** `insns` given the flags live after them.
pub(super) fn flags_live_before(insns: &[&Instruction], live_after: u32) -> u32 {
    insns
        .iter()
        .rev()
        .fold(live_after & ARITH_FLAGS, |live, instr| {
            match flag_effect(instr) {
                FlagEffect::Opaque => ARITH_FLAGS,
                FlagEffect::Transfer { read, kill } => (live & !kill) | read,
            }
        })
}

/// All six arithmetic flags, in iced's bit numbering.
pub(super) const ALL_ARITH_FLAGS: u32 = ARITH_FLAGS;

/// Whether the dead-flag machinery is on (`WIE_JIT_DEAD_FLAGS=0` is the
/// kill-switch). Off, no writer is dropped and a region carries all six flags on
/// every edge, exactly as before the elimination existed.
pub(super) fn dead_flags_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        !matches!(
            std::env::var("WIE_JIT_DEAD_FLAGS")
                .as_deref()
                .map(str::trim),
            Ok("0" | "false" | "off" | "no")
        )
    })
}

/// [`flags_dead_after_table`] with the flags live at the end of the body given
/// instead of assumed: a flag is dead after an instruction when it is overwritten
/// before anything reads it **and** is not in `live_out`.
pub(super) fn flags_dead_after_table_live(body: &[&Instruction], live_out: u32) -> Vec<bool> {
    if !dead_flags_enabled() {
        return vec![false; body.len()];
    }
    (0..body.len())
        .map(|i| {
            let mut need = ARITH_FLAGS;
            for next in &body[i + 1..] {
                match flag_effect(next) {
                    FlagEffect::Opaque => return false,
                    FlagEffect::Transfer { read, kill } => {
                        if read & need != 0 {
                            return false;
                        }
                        need &= !kill;
                        if need == 0 {
                            return true;
                        }
                    }
                }
            }
            need & live_out == 0
        })
        .collect()
}

thread_local! {
    /// Set by the block loops, per instruction, from [`flags_dead_after_table`];
    /// consumed (and cleared) by [`lower_insn`]. A thread-local rather than a
    /// `MemEnv` field so that every other caller of `lower_insn` — which never
    /// sets it — gets `false`, the always-safe answer.
    static FLAGS_DEAD_AFTER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(super) fn set_flags_dead_after(dead: bool) {
    FLAGS_DEAD_AFTER.with(|cell| cell.set(dead));
}

fn flags_dead_after() -> bool {
    FLAGS_DEAD_AFTER.with(std::cell::Cell::get)
}

/// Whether `instr` writes any arithmetic flag and reads none — the shape the
/// dead-flag rule in [`lower_insn`] applies to.
fn is_pure_flag_writer(instr: &Instruction) -> bool {
    instr.rflags_read() == 0
        && (instr.rflags_written() | instr.rflags_cleared() | instr.rflags_set()) & ARITH_FLAGS != 0
}

/// Lower one instruction, applying the dead-flag rule.
///
/// When every flag is dead after `instr` (`MemEnv::flags_dead_after`, set by the
/// block loop from [`flags_dead_after_table`]) and `instr` only *writes* flags, the
/// previous writer's flags are unobservable — the instruction either overwrites
/// them or, for a partial writer such as a shift, preserves values nobody will
/// read — so they are dropped instead of materialised, and `instr`'s own flags
/// are dropped after lowering for the same reason. On DOOM Retro's scaled-blit
/// loop (`add rdx,r10; shr rcx,16; …; add rax,4; sub r8d,1; jne`) this removes
/// the `adds`/`cset`/AF/ZF/SF work of every writer but the last: about 25 host
/// instructions each, per iteration.
///
/// The fault snapshot is taken first, so a faulting `instr` still hands the
/// guest the flags that were architectural before it.
#[allow(clippy::too_many_arguments)]
pub(super) fn lower_insn(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: &mut Value,
    pending: &mut PendingFlags,
    flag_state: &mut Option<FlagState>,
    mem: &mut MemEnv,
    xmm: &mut [Value; 32],
) -> Result<(), LowerError> {
    let dead = flags_dead_after() && is_pure_flag_writer(instr);
    let result = lower_insn_inner(
        bcx, instr, gpr, dirty, rflags, pending, flag_state, mem, xmm,
    );
    if dead {
        *pending = PendingFlags::None;
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn lower_insn_inner(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: &mut Value,
    pending: &mut PendingFlags,
    flag_state: &mut Option<FlagState>,
    mem: &mut MemEnv,
    xmm: &mut [Value; 32],
) -> Result<(), LowerError> {
    // A fault on this instruction's memory operand hands the guest its
    // architectural flags, and that hands them over as a *value*: the fault edge
    // is `check_fault_after_ucrt`'s branch into the exit block, whose `rflags`
    // parameter is the word. A faulting instruction does not retire, so the word
    // it observes is the **pre-instruction** state — including a flag writer
    // that is still pending (`FlagState` assigned but not materialised).
    //
    // Recording the state here and packing it in the fault block (rather than
    // flushing before the access) is what keeps the pack off the hot path: the
    // block that a fault never takes pays nothing, and a writer whose flags nothing
    // in the block reads no longer materialises a word for the guard to skip over.
    mem.fault_flags = *flag_state;
    mem.fault_pending = *pending;
    if flags_dead_after() && is_pure_flag_writer(instr) {
        // Every flag is dead after this writer, so the writer still pending in
        // front of it is unobservable (the snapshot above already holds what a
        // fault in this instruction must report).
        *pending = PendingFlags::None;
    }
    match instr.mnemonic() {
        // True no-ops: NOP/endbranch, PAUSE and the prefetch cache hints
        // (no arch state). PAUSE (F3 90) is a pipeline hint: iced reports
        // op_count == 0, empty used_registers/used_memory and
        // rflags_modified() == 0, so dropping it is exact. See
        // `jit::tests::pause_tests::pause_is_architecturally_a_noop`, which
        // pins that contract against a future iced upgrade.
        Mnemonic::Nop
        | Mnemonic::Pause
        | Mnemonic::Endbr64
        | Mnemonic::Endbr32
        | Mnemonic::Prefetchnta
        | Mnemonic::Prefetcht0
        | Mnemonic::Prefetcht1
        | Mnemonic::Prefetcht2
        | Mnemonic::Prefetchw
        | Mnemonic::Prefetchwt1 => Ok(()),
        // Non-flag ops: leave pending (may be overwritten later).
        Mnemonic::Mov => lower_mov(bcx, instr, gpr, dirty, *rflags, mem),
        Mnemonic::Movzx => lower_movx(bcx, instr, gpr, dirty, *rflags, mem, false),
        Mnemonic::Movsx | Mnemonic::Movsxd => {
            lower_movx(bcx, instr, gpr, dirty, *rflags, mem, true)
        }
        // Sign-extend helpers on the accumulator family.
        Mnemonic::Cwde | Mnemonic::Cdqe => lower_cwde_cdqe(bcx, instr, gpr, dirty),
        Mnemonic::Cbw => lower_cbw(bcx, gpr, dirty),
        Mnemonic::Cwd => lower_cwd(bcx, gpr, dirty),
        Mnemonic::Cqo => lower_cqto(bcx, gpr, dirty),
        Mnemonic::Lea => lower_lea(bcx, instr, gpr, dirty, mem),
        Mnemonic::Push => lower_push(bcx, instr, gpr, dirty, *rflags, mem),
        Mnemonic::Pop => lower_pop(bcx, instr, gpr, dirty, *rflags, mem),
        // PUSHFQ/POPFQ/LEAVE: need live flags (push) or overwrite them (pop).
        Mnemonic::Pushfq => {
            flush_pending(bcx, rflags, pending, flag_state);
            lower_pushfq(bcx, gpr, dirty, *rflags, mem, instr.ip())
        }
        Mnemonic::Popfq => {
            // Overwrites full RFLAGS — drop pending without materializing.
            *pending = PendingFlags::None;
            lower_popfq(bcx, gpr, dirty, rflags, mem, instr.ip())?;
            if let Some(fs) = flag_state {
                fs.resync(bcx, *rflags);
            }
            Ok(())
        }
        Mnemonic::Leave => lower_leave(bcx, gpr, dirty, *rflags, mem, instr.ip()),
        Mnemonic::Cld => {
            // DF only; pending ALU flags stay deferred.
            *rflags = clear_flags(bcx, *rflags, Rflags::DF);
            if let Some(fs) = flag_state {
                fs.resync(bcx, *rflags);
            }
            Ok(())
        }
        Mnemonic::Std => {
            // Set DF; preserve all other flags (including deferred pending).
            let bit = iconst_u64(bcx, u64::from(Rflags::DF));
            let cleared = clear_flags(bcx, *rflags, Rflags::DF);
            *rflags = bcx.ins().bor(cleared, bit);
            if let Some(fs) = flag_state {
                fs.resync(bcx, *rflags);
            }
            Ok(())
        }
        Mnemonic::Bswap => lower_bswap(bcx, instr, gpr, dirty),
        Mnemonic::Xchg => lower_xchg(bcx, instr, gpr, dirty, *rflags, mem),
        Mnemonic::Not => lower_not(bcx, instr, gpr, dirty, *rflags, mem),
        // Bit test ops: flush pending flags, set CF directly.
        Mnemonic::Bt | Mnemonic::Bts | Mnemonic::Btr | Mnemonic::Btc => {
            flush_pending(bcx, rflags, pending, flag_state);
            lower_bit_test_op(bcx, instr, gpr, dirty, rflags, mem)?;
            // Eager writer: re-derive fs from the freshly packed carrier.
            if let Some(fs) = flag_state {
                fs.resync(bcx, *rflags);
            }
            Ok(())
        }
        // Xadd: exchange and add — flush flags, swap dst↔src, set flags as ADD.
        Mnemonic::Xadd => {
            flush_pending(bcx, rflags, pending, flag_state);
            lower_xadd(bcx, instr, gpr, dirty, rflags, mem)?;
            // Eager writer: re-derive fs from the freshly packed carrier.
            if let Some(fs) = flag_state {
                fs.resync(bcx, *rflags);
            }
            Ok(())
        }
        // CmpXchg: compare and exchange — flush flags, atomically compare with accumulator.
        Mnemonic::Cmpxchg => {
            flush_pending(bcx, rflags, pending, flag_state);
            lower_cmpxchg(bcx, instr, gpr, dirty, rflags, mem)?;
            // Eager writer: re-derive fs from the freshly packed carrier.
            if let Some(fs) = flag_state {
                fs.resync(bcx, *rflags);
            }
            Ok(())
        }
        // Cmpxchg16b: 16-byte CAS through a host helper; writes ZF only.
        Mnemonic::Cmpxchg16b => {
            flush_pending(bcx, rflags, pending, flag_state);
            lower_cmpxchg16b(bcx, instr, gpr, dirty, rflags, mem)?;
            // Eager writer: re-derive fs from the freshly packed carrier.
            if let Some(fs) = flag_state {
                fs.resync(bcx, *rflags);
            }
            Ok(())
        }
        // Bsr/Bsf: bit scans — flush flags, scan for the set-bit index.
        Mnemonic::Bsr => {
            flush_pending(bcx, rflags, pending, flag_state);
            lower_bsr(bcx, instr, gpr, dirty, rflags, mem)?;
            // Eager writer: re-derive fs from the freshly packed carrier.
            if let Some(fs) = flag_state {
                fs.resync(bcx, *rflags);
            }
            Ok(())
        }
        Mnemonic::Bsf => {
            flush_pending(bcx, rflags, pending, flag_state);
            lower_bsf(bcx, instr, gpr, dirty, rflags, mem)?;
            // Eager writer: re-derive fs from the freshly packed carrier.
            if let Some(fs) = flag_state {
                fs.resync(bcx, *rflags);
            }
            Ok(())
        }
        // Lzcnt: count leading zeros — flush flags, zero src yields width.
        Mnemonic::Lzcnt => {
            flush_pending(bcx, rflags, pending, flag_state);
            lower_lzcnt(bcx, instr, gpr, dirty, rflags, mem)?;
            // Eager writer: re-derive fs from the freshly packed carrier.
            if let Some(fs) = flag_state {
                fs.resync(bcx, *rflags);
            }
            Ok(())
        }
        // Lazy-capable ALU (overwrite pending without materializing).
        Mnemonic::Add => lower_arith_lazy(bcx, instr, gpr, dirty, rflags, pending, mem, Arith::Add),
        Mnemonic::Sub => lower_arith_lazy(bcx, instr, gpr, dirty, rflags, pending, mem, Arith::Sub),
        Mnemonic::Xor => lower_arith_lazy(bcx, instr, gpr, dirty, rflags, pending, mem, Arith::Xor),
        Mnemonic::And => lower_arith_lazy(bcx, instr, gpr, dirty, rflags, pending, mem, Arith::And),
        Mnemonic::Or => lower_arith_lazy(bcx, instr, gpr, dirty, rflags, pending, mem, Arith::Or),
        Mnemonic::Cmp => lower_cmp_test_lazy(bcx, instr, gpr, rflags, pending, mem, true),
        Mnemonic::Test => lower_cmp_test_lazy(bcx, instr, gpr, rflags, pending, mem, false),
        // ADC/SBB read one bit of the previous writer (CF) and overwrite the
        // other five, so they are a *lazy* reader and a *lazy* writer both: the
        // carry comes from the pending predicate, and the result's flags stay
        // pending. This arm used to flush (applying six predicates to the SSA
        // state, then packing the 20-instruction word) for a consumer that reads
        // CF, then pack again for its own result — 2 x 14 instructions per
        // `adc` on the block body, per iteration, in the measured hot block.
        Mnemonic::Adc | Mnemonic::Sbb => lower_arith_carry_lazy(
            bcx,
            instr,
            gpr,
            dirty,
            rflags,
            pending,
            flag_state,
            mem,
            if instr.mnemonic() == Mnemonic::Adc {
                Arith::Adc
            } else {
                Arith::Sbb
            },
        ),
        // Inc/dec: lazy with CF preserved on flush (Intel: INC/DEC do not touch CF).
        Mnemonic::Inc => lower_inc_dec_lazy(
            bcx, instr, gpr, dirty, rflags, pending, flag_state, mem, true,
        ),
        Mnemonic::Dec => lower_inc_dec_lazy(
            bcx, instr, gpr, dirty, rflags, pending, flag_state, mem, false,
        ),
        Mnemonic::Neg => {
            // Neg is 0-sub; can lazy as Sub{0,a,res}.
            lower_neg_lazy(bcx, instr, gpr, dirty, rflags, pending, mem)
        }
        Mnemonic::Imul => {
            // IMUL defines CF/OF only and keeps the other four. With SSA flags the
            // previous writer is handed to the state (`flush_pending_deferred`)
            // and `lower_imul` mirrors CF/OF into it, so no word is packed and
            // nothing is re-derived; without them the word is the carrier.
            if flag_state.is_some() {
                flush_pending_deferred(bcx, rflags, pending, flag_state);
            } else {
                flush_pending(bcx, rflags, pending, flag_state);
            }
            lower_imul(bcx, instr, gpr, dirty, rflags, flag_state.as_mut(), mem)
        }
        Mnemonic::Div | Mnemonic::Idiv => {
            // DIV/IDIV leave every flag undefined and the interpreter leaves them
            // unchanged, so with SSA flags the state simply keeps the previous
            // writer: no pack in front, no `resync` behind.
            if flag_state.is_some() {
                flush_pending_deferred(bcx, rflags, pending, flag_state);
            } else {
                flush_pending(bcx, rflags, pending, flag_state);
            }
            lower_div(bcx, instr, gpr, dirty, rflags, mem)
        }
        // Shift/rotate: compute result now; defer flag packing (unless count_mod==0).
        Mnemonic::Shl | Mnemonic::Sal => lower_shift_lazy(
            bcx,
            instr,
            gpr,
            dirty,
            rflags,
            pending,
            flag_state,
            mem,
            ShiftKind::Shl,
        ),
        Mnemonic::Shr => lower_shift_lazy(
            bcx,
            instr,
            gpr,
            dirty,
            rflags,
            pending,
            flag_state,
            mem,
            ShiftKind::Shr,
        ),
        Mnemonic::Sar => lower_shift_lazy(
            bcx,
            instr,
            gpr,
            dirty,
            rflags,
            pending,
            flag_state,
            mem,
            ShiftKind::Sar,
        ),
        Mnemonic::Rol => lower_shift_lazy(
            bcx,
            instr,
            gpr,
            dirty,
            rflags,
            pending,
            flag_state,
            mem,
            ShiftKind::Rol,
        ),
        Mnemonic::Ror => lower_shift_lazy(
            bcx,
            instr,
            gpr,
            dirty,
            rflags,
            pending,
            flag_state,
            mem,
            ShiftKind::Ror,
        ),
        Mnemonic::Rcl => lower_shift_lazy(
            bcx,
            instr,
            gpr,
            dirty,
            rflags,
            pending,
            flag_state,
            mem,
            ShiftKind::Rcl,
        ),
        Mnemonic::Rcr => lower_shift_lazy(
            bcx,
            instr,
            gpr,
            dirty,
            rflags,
            pending,
            flag_state,
            mem,
            ShiftKind::Rcr,
        ),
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
        | Mnemonic::Cmovnp) => {
            // Reads individual flag bits, so the word is not packed here. A
            // memory operand needs it for its fault edge.
            flush_pending_deferred(bcx, rflags, pending, flag_state);
            let word = if instr.op_kinds().any(|k| k == OpKind::Memory) {
                packed_word(bcx, flag_state.as_ref(), *rflags)
            } else {
                *rflags
            };
            lower_cmov(bcx, instr, gpr, dirty, word, flag_state.as_ref(), mem, m)
        }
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
        | Mnemonic::Setnp) => {
            // Reads individual flag bits, so the word is not packed here. A
            // memory operand needs it for its fault edge.
            flush_pending_deferred(bcx, rflags, pending, flag_state);
            let word = if instr.op_kinds().any(|k| k == OpKind::Memory) {
                packed_word(bcx, flag_state.as_ref(), *rflags)
            } else {
                *rflags
            };
            lower_setcc(bcx, instr, gpr, dirty, word, flag_state.as_ref(), mem, m)
        }
        Mnemonic::Movaps
        | Mnemonic::Movups
        | Mnemonic::Movdqa
        | Mnemonic::Movdqu
        | Mnemonic::Movapd
        | Mnemonic::Movupd => lower_sse_mov(bcx, instr, gpr, *rflags, mem, xmm, 16, false),
        Mnemonic::Movss => lower_sse_mov(bcx, instr, gpr, *rflags, mem, xmm, 4, true),
        Mnemonic::Movsd => lower_sse_mov(bcx, instr, gpr, *rflags, mem, xmm, 8, true),
        Mnemonic::Movq => lower_sse_movq(bcx, instr, gpr, dirty, *rflags, mem, xmm),
        Mnemonic::Movd => lower_sse_movd(bcx, instr, gpr, dirty, *rflags, mem, xmm),
        // Pmovmskb/Vpmovmskb: pack 16 xmm byte sign bits into the low GPR half.
        Mnemonic::Pmovmskb | Mnemonic::Vpmovmskb => lower_sse_pmovmskb(bcx, instr, gpr, dirty, xmm),
        // Movmskpd/Movmskps: pack FP element sign bits into the low GPR bits.
        Mnemonic::Movmskpd => lower_sse_movmsk(bcx, instr, gpr, dirty, *rflags, mem, xmm, true),
        Mnemonic::Movmskps => lower_sse_movmsk(bcx, instr, gpr, dirty, *rflags, mem, xmm, false),
        Mnemonic::Movhps | Mnemonic::Movhpd => {
            lower_sse_movhps(bcx, instr, gpr, dirty, *rflags, mem, xmm)
        }
        Mnemonic::Movlps | Mnemonic::Movlpd => {
            lower_sse_movlpd(bcx, instr, gpr, dirty, *rflags, mem, xmm)
        }
        Mnemonic::Movhlps | Mnemonic::Movlhps => lower_sse_movhlps(bcx, instr, xmm, mem),
        Mnemonic::Xorps | Mnemonic::Xorpd | Mnemonic::Pxor => {
            lower_sse_bitwise(bcx, instr, gpr, *rflags, mem, xmm, SseBit::Xor)
        }
        Mnemonic::Andps | Mnemonic::Andpd | Mnemonic::Pand => {
            lower_sse_bitwise(bcx, instr, gpr, *rflags, mem, xmm, SseBit::And)
        }
        Mnemonic::Orps | Mnemonic::Orpd | Mnemonic::Por => {
            lower_sse_bitwise(bcx, instr, gpr, *rflags, mem, xmm, SseBit::Or)
        }
        Mnemonic::Andnps | Mnemonic::Andnpd | Mnemonic::Pandn => {
            lower_sse_bitwise(bcx, instr, gpr, *rflags, mem, xmm, SseBit::Andn)
        }
        // Scalar/packed FP arithmetic: map mnemonic → (op, width) once, then
        // dispatch on the scalar/packed suffix to the shared lowerings.
        m @ (Mnemonic::Addss
        | Mnemonic::Addps
        | Mnemonic::Subss
        | Mnemonic::Subps
        | Mnemonic::Mulss
        | Mnemonic::Mulps
        | Mnemonic::Divss
        | Mnemonic::Divps
        | Mnemonic::Addsd
        | Mnemonic::Addpd
        | Mnemonic::Subsd
        | Mnemonic::Subpd
        | Mnemonic::Mulsd
        | Mnemonic::Mulpd
        | Mnemonic::Divsd
        | Mnemonic::Divpd) => {
            let (bin_op, width) = match m {
                Mnemonic::Addss | Mnemonic::Addps => (FloatBinOp::Add, FloatWidth::F32),
                Mnemonic::Subss | Mnemonic::Subps => (FloatBinOp::Sub, FloatWidth::F32),
                Mnemonic::Mulss | Mnemonic::Mulps => (FloatBinOp::Mul, FloatWidth::F32),
                Mnemonic::Divss | Mnemonic::Divps => (FloatBinOp::Div, FloatWidth::F32),
                Mnemonic::Addsd | Mnemonic::Addpd => (FloatBinOp::Add, FloatWidth::F64),
                Mnemonic::Subsd | Mnemonic::Subpd => (FloatBinOp::Sub, FloatWidth::F64),
                Mnemonic::Mulsd | Mnemonic::Mulpd => (FloatBinOp::Mul, FloatWidth::F64),
                Mnemonic::Divsd | Mnemonic::Divpd => (FloatBinOp::Div, FloatWidth::F64),
                _ => return Err(LowerError::unsupported()),
            };
            let scalar = !matches!(
                m,
                Mnemonic::Addps
                    | Mnemonic::Subps
                    | Mnemonic::Mulps
                    | Mnemonic::Divps
                    | Mnemonic::Addpd
                    | Mnemonic::Subpd
                    | Mnemonic::Mulpd
                    | Mnemonic::Divpd
            );
            if scalar {
                lower_sse_scalar_fp(bcx, instr, gpr, *rflags, mem, xmm, bin_op, width)
            } else {
                lower_sse_packed_fp(bcx, instr, gpr, *rflags, mem, xmm, bin_op, width)
            }
        }
        Mnemonic::Punpcklqdq | Mnemonic::Punpckhqdq | Mnemonic::Unpcklpd | Mnemonic::Unpckhpd => {
            lower_sse_punpck(bcx, instr, xmm, mem)
        }
        Mnemonic::Punpcklbw
        | Mnemonic::Punpcklwd
        | Mnemonic::Punpckldq
        | Mnemonic::Punpckhbw
        | Mnemonic::Punpckhwd
        | Mnemonic::Punpckhdq => lower_sse_punpck_lanes(bcx, instr, gpr, *rflags, mem, xmm),
        Mnemonic::Pshufd => lower_sse_pshufd(bcx, instr, gpr, *rflags, mem, xmm),
        Mnemonic::Shufpd => lower_sse_shufpd(bcx, instr, gpr, *rflags, mem, xmm),
        Mnemonic::Pshuflw | Mnemonic::Pshufhw => {
            lower_sse_pshuflw_hw(bcx, instr, gpr, *rflags, mem, xmm)
        }
        Mnemonic::Pshufb => lower_sse_pshufb(bcx, instr, gpr, *rflags, mem, xmm),
        // Packed integer arithmetic / compare / pack.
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
        | Mnemonic::Packuswb
        | Mnemonic::Psadbw => {
            // Every mnemonic in the arm above has a `sse_int_op` row; a miss here
            // is not "the JIT does not do this instruction", it is this table and
            // that one having drifted apart (`Psadbw` was: 2048's `gameEnded`
            // loop refused for months because of it). Report it as the internal
            // invariant break it is — `Verifier` stays at WARN and names a bug,
            // where `Unsupported` reads as a design limit.
            let op = sse_int_op(instr.mnemonic())
                .ok_or_else(|| LowerError::verifier("sse_int_op has no row for this mnemonic"))?;
            lower_sse_int_binop(bcx, instr, gpr, *rflags, mem, xmm, op)
        }
        // Packed shifts (imm8 or variable XMM count).
        Mnemonic::Psllw
        | Mnemonic::Pslld
        | Mnemonic::Psllq
        | Mnemonic::Psrlw
        | Mnemonic::Psrld
        | Mnemonic::Psrlq
        | Mnemonic::Psraw
        | Mnemonic::Psrad => {
            let op = sse_shift_op(instr.mnemonic()).ok_or_else(LowerError::unsupported)?;
            lower_sse_shift(bcx, instr, gpr, *rflags, mem, xmm, op)
        }
        // Whole-XMM byte shifts (imm8 count).
        Mnemonic::Psrldq | Mnemonic::Pslldq => {
            lower_sse_byte_shift(bcx, instr, gpr, *rflags, mem, xmm)
        }
        // Scalar FP sqrt / min / max.
        Mnemonic::Sqrtss => {
            lower_sse_fp_unop_scalar(bcx, instr, gpr, *rflags, mem, xmm, exec::SseFpUnOp::Sqrtss)
        }
        Mnemonic::Sqrtsd => {
            lower_sse_fp_unop_scalar(bcx, instr, gpr, *rflags, mem, xmm, exec::SseFpUnOp::Sqrtsd)
        }
        Mnemonic::Sqrtps => {
            lower_sse_fp_unop_packed(bcx, instr, gpr, *rflags, mem, xmm, exec::SseFpUnOp::Sqrtps)
        }
        Mnemonic::Sqrtpd => {
            lower_sse_fp_unop_packed(bcx, instr, gpr, *rflags, mem, xmm, exec::SseFpUnOp::Sqrtpd)
        }
        Mnemonic::Minss => {
            lower_sse_fp_binop_scalar(bcx, instr, gpr, *rflags, mem, xmm, exec::SseFpBinOp::Minss)
        }
        Mnemonic::Maxss => {
            lower_sse_fp_binop_scalar(bcx, instr, gpr, *rflags, mem, xmm, exec::SseFpBinOp::Maxss)
        }
        Mnemonic::Minsd => {
            lower_sse_fp_binop_scalar(bcx, instr, gpr, *rflags, mem, xmm, exec::SseFpBinOp::Minsd)
        }
        Mnemonic::Maxsd => {
            lower_sse_fp_binop_scalar(bcx, instr, gpr, *rflags, mem, xmm, exec::SseFpBinOp::Maxsd)
        }
        Mnemonic::Minps => {
            lower_sse_fp_binop_packed(bcx, instr, gpr, *rflags, mem, xmm, exec::SseFpBinOp::Minps)
        }
        Mnemonic::Maxps => {
            lower_sse_fp_binop_packed(bcx, instr, gpr, *rflags, mem, xmm, exec::SseFpBinOp::Maxps)
        }
        Mnemonic::Minpd => {
            lower_sse_fp_binop_packed(bcx, instr, gpr, *rflags, mem, xmm, exec::SseFpBinOp::Minpd)
        }
        Mnemonic::Maxpd => {
            lower_sse_fp_binop_packed(bcx, instr, gpr, *rflags, mem, xmm, exec::SseFpBinOp::Maxpd)
        }
        // FP compare → RFLAGS (flush deferred ALU flags first).
        Mnemonic::Comiss | Mnemonic::Ucomiss | Mnemonic::Comisd | Mnemonic::Ucomisd => {
            flush_pending(bcx, rflags, pending, flag_state);
            let is_double = matches!(instr.mnemonic(), Mnemonic::Comisd | Mnemonic::Ucomisd);
            lower_sse_comis(bcx, instr, gpr, rflags, mem, xmm, is_double)?;
            // Eager 6-bit writer: re-derive fs from the freshly packed carrier.
            if let Some(fs) = flag_state {
                fs.resync(bcx, *rflags);
            }
            Ok(())
        }
        // Integer ↔ FP converts.
        Mnemonic::Cvtsi2ss | Mnemonic::Cvtsi2sd => {
            let is_double = instr.mnemonic() == Mnemonic::Cvtsi2sd;
            lower_sse_cvt_gpr_to_fp(bcx, instr, gpr, dirty, *rflags, mem, xmm, is_double)
        }
        Mnemonic::Cvttss2si | Mnemonic::Cvtss2si | Mnemonic::Cvttsd2si | Mnemonic::Cvtsd2si => {
            let is_double = matches!(instr.mnemonic(), Mnemonic::Cvttsd2si | Mnemonic::Cvtsd2si);
            let trunc = matches!(instr.mnemonic(), Mnemonic::Cvttss2si | Mnemonic::Cvttsd2si);
            lower_sse_cvt_fp_to_gpr(bcx, instr, gpr, dirty, *rflags, mem, xmm, is_double, trunc)
        }
        Mnemonic::Cvtps2dq | Mnemonic::Cvtdq2ps | Mnemonic::Cvttps2dq => {
            let op = match instr.mnemonic() {
                Mnemonic::Cvtps2dq => exec::SseCvtOp::Cvtps2dq,
                Mnemonic::Cvtdq2ps => exec::SseCvtOp::Cvtdq2ps,
                _ => exec::SseCvtOp::Cvttps2dq,
            };
            lower_sse_cvt_packed(bcx, instr, gpr, *rflags, mem, xmm, op)
        }
        // CVTDQ2PD: two dwords → two doubles (native f64 conversion).
        Mnemonic::Cvtdq2pd => lower_sse_cvtdq2pd(bcx, instr, gpr, *rflags, mem, xmm),
        // CVTPS2PD: two singles → two doubles (native f32→f64 promote).
        Mnemonic::Cvtps2pd => lower_sse_cvtps2pd(bcx, instr, gpr, *rflags, mem, xmm),
        // CVTPD2DQ / CVTPD2PS: two doubles → dwords / singles (host helper).
        Mnemonic::Cvtpd2dq => {
            lower_sse_cvtpd_packed(bcx, instr, gpr, *rflags, mem, xmm, exec::SseCvtOp::Cvtpd2dq)
        }
        Mnemonic::Cvtpd2ps => {
            lower_sse_cvtpd_packed(bcx, instr, gpr, *rflags, mem, xmm, exec::SseCvtOp::Cvtpd2ps)
        }
        // CVTTPD2DQ: two doubles → two dwords (truncated, host helper).
        Mnemonic::Cvttpd2dq => lower_sse_cvtpd_packed(
            bcx,
            instr,
            gpr,
            *rflags,
            mem,
            xmm,
            exec::SseCvtOp::Cvttpd2dq,
        ),
        // Scalar converts: low lane only, upper destination bits preserved.
        Mnemonic::Cvtsd2ss => lower_sse_cvt_scalar_preserve(
            bcx,
            instr,
            gpr,
            *rflags,
            mem,
            xmm,
            exec::SseCvtOp::Cvtsd2ss,
            8,
        ),
        Mnemonic::Cvtss2sd => lower_sse_cvt_scalar_preserve(
            bcx,
            instr,
            gpr,
            *rflags,
            mem,
            xmm,
            exec::SseCvtOp::Cvtss2sd,
            4,
        ),
        // Bucket JIT-unlowerable mnemonics into the SAME histogram the iced
        // residue feeds, so one `WIE_JIT_OPCODE_HISTO=1` report shows both
        // residues — a mnemonic the JIT can never lower is otherwise a silent
        // permanent `mark_never` (pipeline `mark_never`), running at interpreter
        // speed forever with no signal. Deliberately does NOT bump
        // `OPCODE_SAMPLES`: that counter is the 1/64 denominator, and a
        // rejected block is compiled at most once per VA, so sampling here
        // would hide the signal it exists to surface.
        // No arm: the JIT does not implement this instruction. The *reason* is
        // recorded once, where the failing instruction is still in hand
        // (`emit::emit_body_and_term` → `err::note_refusal`), because that is
        // also where an `unsupported operand form` refusal is recorded — the
        // two must land in the same place to be comparable. `refusal_reason`
        // keeps the pre-existing split between "the gate never admits this
        // mnemonic" and "the gate admits it and this dispatch has no arm"
        // (ADR-0007 drift) without either of them being a formatted string here.
        _ => Err(LowerError::unsupported()),
    }
}

#[cfg(test)]
mod flag_effect_tests {
    use super::*;
    use iced_x86::{Decoder, DecoderOptions};

    fn effect(bytes: &[u8]) -> FlagEffect {
        flag_effect(&Decoder::with_ip(64, bytes, 0x1000, DecoderOptions::NONE).decode())
    }

    /// A shift by `cl` may shift by zero, which changes no flag, so iced's "written"
    /// list cannot be trusted and the scan must treat the instruction as opaque.
    #[test]
    fn a_variable_count_shift_is_opaque() {
        for bytes in [
            &[0xD3, 0xE0][..],
            &[0xD3, 0xE8][..],
            &[0x48, 0xD3, 0xF8][..],
        ] {
            assert!(matches!(effect(bytes), FlagEffect::Opaque), "{bytes:02x?}");
        }
    }

    /// An immediate count is known, and iced already reports no flags for one that
    /// masks to zero (`shl eax, 32`), so those need no special case.
    #[test]
    fn an_immediate_count_shift_is_a_known_transfer() {
        let FlagEffect::Transfer { kill, .. } = effect(&[0xC1, 0xE0, 0x03]) else {
            panic!("shl eax, 3 must be a transfer");
        };
        assert_ne!(kill, 0, "shl eax, 3 defines flags");
        for bytes in [&[0xC1, 0xE0, 0x20][..], &[0x48, 0xC1, 0xE0, 0x40][..]] {
            let FlagEffect::Transfer { kill, read } = effect(bytes) else {
                panic!("a masked-to-zero immediate shift must be a transfer");
            };
            assert_eq!((kill, read), (0, 0), "{bytes:02x?} defines no flag");
        }
    }
}
