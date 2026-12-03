//! Condition materialisation: terminator lowering, `flags` → i1, cmov/setcc and
//! the lazy shift/rotate helpers.
//!
//! Split out of `lower.rs` (file-size policy, ADR-002). The condition evaluators
//! are shared with `region_emit`, which is why they live beside the block
//! terminator rather than inside `insn.rs`.

use super::super::block::BlockTerm;
use super::emit::MemEnv;
use super::err::LowerError;
use super::flags::{FlagState, flag_bit, iconst_u64, mask_width, packed_word, select_flag};
use super::gpr;
use super::gpr::{
    bool_to_i64, effective_addr, flag_set, indirect_branch_target, mark_dirty, op_width_bits,
    read_op_mem, reg_index, sext_to_i64, write_gpr, write_op_mem,
};
use super::insn::{PendingFlags, ShiftKind, flush_pending_deferred};
use super::mem::{call_load, call_store};
use crate::regs::Rflags;
use cranelift::prelude::*;
use iced_x86::{Instruction, Mnemonic, OpKind};

#[derive(Clone, Copy)]
pub(in crate::jit) enum SseBit {
    Xor,
    And,
    Or,
    Andn,
}

// The wide signature is a load-bearing JIT lowering helper carrying the whole lowering env.
#[allow(clippy::too_many_arguments)]
pub(in crate::jit) fn lower_term(
    bcx: &mut FunctionBuilder<'_>,
    term: BlockTerm,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: Value,
    mem: &mut MemEnv,
    term_ip: u64,
    term_instr: Option<&Instruction>,
) -> Result<Value, LowerError> {
    match term {
        BlockTerm::Jmp { target } => Ok(iconst_u64(bcx, target)),
        // Deliberately not lowered here. `emit_body_and_term`'s jcc arm ignores
        // this function's result and calls `lower_jcc_chain`, which builds the
        // two exit edges and derives the condition once; returning
        // `select(cond, taken, not_taken)` here as well meant deriving the
        // condition a second time for a RIP that nothing read.
        BlockTerm::Jcc { .. } => Err(LowerError::verifier(
            "internal: a jcc terminator's rip is built by `lower_jcc_chain`",
        )),
        BlockTerm::Call { target, return_ip } => {
            // push return_ip; exit at target (RSP updated).
            let ret = iconst_u64(bcx, return_ip);
            let rsp = gpr[4];
            let new_rsp = bcx.ins().iadd_imm_s(rsp, -8);
            call_store(bcx, mem, gpr, rflags, new_rsp, 8, ret, term_ip)?;
            gpr[4] = new_rsp;
            mark_dirty(dirty, 4);
            Ok(iconst_u64(bcx, target))
        }
        BlockTerm::CallDyn { return_ip } => {
            // `call r/m64`: read the target from its operand, then push the
            // return address — operand first, because `call [rsp+…]` addresses
            // through the *pre-push* RSP (Intel SDM, and the interpreter's
            // `exec_call` says so explicitly).
            let instr = term_instr.ok_or_else(|| {
                LowerError::verifier("internal: dynamic call without its instruction")
            })?;
            let target = indirect_branch_target(bcx, instr, gpr, mem, term_ip)?;
            let ret = iconst_u64(bcx, return_ip);
            let new_rsp = bcx.ins().iadd_imm_s(gpr[4], -8);
            call_store(bcx, mem, gpr, rflags, new_rsp, 8, ret, term_ip)?;
            gpr[4] = new_rsp;
            mark_dirty(dirty, 4);
            Ok(target)
        }
        BlockTerm::Ret => {
            let rsp = gpr[4];
            let ret = call_load(bcx, mem, gpr, rflags, rsp, 8, term_ip)?;
            gpr[4] = bcx.ins().iadd_imm_s(rsp, 8);
            mark_dirty(dirty, 4);
            Ok(ret)
        }
    }
}

/// Map jcc / cmov / setcc mnemonics to shared condition evaluation.
pub(in crate::jit) fn flag_cond(
    bcx: &mut FunctionBuilder<'_>,
    rflags: Value,
    m: Mnemonic,
) -> Result<Value, LowerError> {
    let zf = flag_set(bcx, rflags, Rflags::ZF);
    let cf = flag_set(bcx, rflags, Rflags::CF);
    let sf = flag_set(bcx, rflags, Rflags::SF);
    let of = flag_set(bcx, rflags, Rflags::OF);
    let pf = flag_set(bcx, rflags, Rflags::PF);
    let zf1 = bool_to_i64(bcx, zf);
    let cf1 = bool_to_i64(bcx, cf);
    let sf1 = bool_to_i64(bcx, sf);
    let of1 = bool_to_i64(bcx, of);
    let pf1 = bool_to_i64(bcx, pf);
    cond_from_bits(bcx, m, zf1, cf1, sf1, of1, pf1)
}

/// SSA path: the condition for `jcc`/`cmov`/`setcc` read straight off the
/// [`FlagState`] i1 lanes.
///
/// **Only the flags the mnemonic names are read, and every op stays on i1.**
/// It used to widen all five flags to 0/1 I64 lanes (`bool_to_i64` is a `select`
/// each), negate all five (`bxor` with 1), evaluate the condition, and re-narrow
/// it with `icmp ne 0`: ~26 CLIF ops per consumer, of which at most three are
/// read. At `opt_level = none` every one of those is a real host instruction —
/// which is why it was counted rather than assumed. DOOM Retro's hottest block
/// (`0x140066570`, 25 instructions, `je` terminator) paid for that condition
/// *twice*: once here via `lower_term`, which built an exit RIP the jcc arm then
/// discarded, and once in `lower_jcc_chain` for the actual branch.
///
/// The boolean is identical to [`cond_from_bits`]: same truth table, one written
/// over widened I64 lanes (the packed path that `WIE_JIT_SSA_FLAGS=0` selects,
/// via [`flag_cond`]) and this one over the raw i1s.
pub(in crate::jit) fn flag_cond_fs(
    bcx: &mut FunctionBuilder<'_>,
    fs: &FlagState,
    m: Mnemonic,
) -> Result<Value, LowerError> {
    // `jp`/`jnp` and the `setp`/`cmovp` family are the only *hot-path* readers of
    // PF, so those two arms go through `pf_value`, which emits the deferred
    // parity ladder here instead of at the writer. Nothing else in the condition
    // set touches PF.
    Ok(match m {
        // ZF alone, and its complement. Note `not_i1`, not `bnot`: Cranelift's
        // `bnot` is a *bitwise* NOT, so `bnot(1i8)` is `0xFE`, which is still
        // non-zero and therefore still "true" as a select/brif condition.
        Mnemonic::Je | Mnemonic::Cmove | Mnemonic::Sete => fs.zf,
        Mnemonic::Jne | Mnemonic::Cmovne | Mnemonic::Setne => not_i1(bcx, fs.zf),
        // CF alone, and its complement.
        Mnemonic::Jb | Mnemonic::Cmovb | Mnemonic::Setb => fs.cf,
        Mnemonic::Jae | Mnemonic::Cmovae | Mnemonic::Setae => not_i1(bcx, fs.cf),
        // CF | ZF, and its complement !CF & !ZF.
        Mnemonic::Jbe | Mnemonic::Cmovbe | Mnemonic::Setbe => bcx.ins().bor(fs.cf, fs.zf),
        Mnemonic::Ja | Mnemonic::Cmova | Mnemonic::Seta => {
            let ncf = not_i1(bcx, fs.cf);
            let nzf = not_i1(bcx, fs.zf);
            bcx.ins().band(ncf, nzf)
        }
        // SF != OF is "less than" for a signed compare; ZF decides equality.
        Mnemonic::Jg | Mnemonic::Cmovg | Mnemonic::Setg => {
            let eq = bcx.ins().icmp(IntCC::Equal, fs.sf, fs.of);
            let nzf = not_i1(bcx, fs.zf);
            bcx.ins().band(nzf, eq)
        }
        Mnemonic::Jge | Mnemonic::Cmovge | Mnemonic::Setge => {
            bcx.ins().icmp(IntCC::Equal, fs.sf, fs.of)
        }
        Mnemonic::Jl | Mnemonic::Cmovl | Mnemonic::Setl => {
            bcx.ins().icmp(IntCC::NotEqual, fs.sf, fs.of)
        }
        Mnemonic::Jle | Mnemonic::Cmovle | Mnemonic::Setle => {
            let ne = bcx.ins().icmp(IntCC::NotEqual, fs.sf, fs.of);
            bcx.ins().bor(fs.zf, ne)
        }
        // OF / SF / PF, each with its negation.
        Mnemonic::Jo | Mnemonic::Cmovo | Mnemonic::Seto => fs.of,
        Mnemonic::Jno | Mnemonic::Cmovno | Mnemonic::Setno => not_i1(bcx, fs.of),
        Mnemonic::Js | Mnemonic::Cmovs | Mnemonic::Sets => fs.sf,
        Mnemonic::Jns | Mnemonic::Cmovns | Mnemonic::Setns => not_i1(bcx, fs.sf),
        Mnemonic::Jp | Mnemonic::Cmovp | Mnemonic::Setp => fs.pf_value(bcx),
        Mnemonic::Jnp | Mnemonic::Cmovnp | Mnemonic::Setnp => {
            let pf = fs.pf_value(bcx);
            not_i1(bcx, pf)
        }
        _ => return Err(LowerError::form("condition_mnemonic")),
    })
}

/// Boolean NOT of a Cranelift `i1`/`I8` flag lane: `0` → `1`, `1` → `0`.
///
/// `bnot` is the wrong tool here — it is a *bitwise* complement, so `bnot(1i8)`
/// is `0xFE`, which a `select`/`brif` condition still reads as true. `x == 0`
/// is one instruction and is exactly the boolean negation.
fn not_i1(bcx: &mut FunctionBuilder<'_>, v: Value) -> Value {
    bcx.ins().icmp_imm_s(IntCC::Equal, v, 0)
}

/// Shared jcc/cmov/setcc condition over the five flag bits as I64 values.
fn cond_from_bits(
    bcx: &mut FunctionBuilder<'_>,
    m: Mnemonic,
    zf1: Value,
    cf1: Value,
    sf1: Value,
    of1: Value,
    pf1: Value,
) -> Result<Value, LowerError> {
    let zero = iconst_u64(bcx, 0);
    let one = iconst_u64(bcx, 1);
    let not_zf = bcx.ins().bxor(zf1, one);
    let not_cf = bcx.ins().bxor(cf1, one);
    let not_of = bcx.ins().bxor(of1, one);
    let not_sf = bcx.ins().bxor(sf1, one);
    let not_pf = bcx.ins().bxor(pf1, one);

    let cond_i64 = match m {
        Mnemonic::Je | Mnemonic::Cmove | Mnemonic::Sete => zf1,
        Mnemonic::Jne | Mnemonic::Cmovne | Mnemonic::Setne => not_zf,
        Mnemonic::Ja | Mnemonic::Cmova | Mnemonic::Seta => bcx.ins().band(not_cf, not_zf),
        Mnemonic::Jae | Mnemonic::Cmovae | Mnemonic::Setae => not_cf,
        Mnemonic::Jb | Mnemonic::Cmovb | Mnemonic::Setb => cf1,
        Mnemonic::Jbe | Mnemonic::Cmovbe | Mnemonic::Setbe => bcx.ins().bor(cf1, zf1),
        Mnemonic::Jg | Mnemonic::Cmovg | Mnemonic::Setg => {
            let eq = bcx.ins().icmp(IntCC::Equal, sf1, of1);
            let eq1 = bool_to_i64(bcx, eq);
            bcx.ins().band(not_zf, eq1)
        }
        Mnemonic::Jge | Mnemonic::Cmovge | Mnemonic::Setge => {
            let eq = bcx.ins().icmp(IntCC::Equal, sf1, of1);
            bool_to_i64(bcx, eq)
        }
        Mnemonic::Jl | Mnemonic::Cmovl | Mnemonic::Setl => {
            let ne = bcx.ins().icmp(IntCC::NotEqual, sf1, of1);
            bool_to_i64(bcx, ne)
        }
        Mnemonic::Jle | Mnemonic::Cmovle | Mnemonic::Setle => {
            let ne = bcx.ins().icmp(IntCC::NotEqual, sf1, of1);
            let ne1 = bool_to_i64(bcx, ne);
            bcx.ins().bor(zf1, ne1)
        }
        Mnemonic::Jo | Mnemonic::Cmovo | Mnemonic::Seto => of1,
        Mnemonic::Jno | Mnemonic::Cmovno | Mnemonic::Setno => not_of,
        Mnemonic::Js | Mnemonic::Cmovs | Mnemonic::Sets => sf1,
        Mnemonic::Jns | Mnemonic::Cmovns | Mnemonic::Setns => not_sf,
        Mnemonic::Jp | Mnemonic::Cmovp | Mnemonic::Setp => pf1,
        Mnemonic::Jnp | Mnemonic::Cmovnp | Mnemonic::Setnp => not_pf,
        _ => return Err(LowerError::form("condition_mnemonic")),
    };
    Ok(bcx.ins().icmp(IntCC::NotEqual, cond_i64, zero))
}

// The wide signature is a load-bearing JIT lowering helper carrying the whole lowering env.
#[allow(clippy::too_many_arguments)]
pub(in crate::jit) fn lower_cmov(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: Value,
    flag_state: Option<&FlagState>,
    mem: &mut MemEnv,
    m: Mnemonic,
) -> Result<(), LowerError> {
    let cond = match flag_state {
        Some(fs) => flag_cond_fs(bcx, fs, m)?,
        None => flag_cond(bcx, rflags, m)?,
    };
    let src = read_op_mem(bcx, instr, 1, gpr, rflags, mem)?;
    let reg = instr.op_register(0);
    let idx = reg_index(reg)?;
    // Simulate both outcomes in temp slots. Not taken still writes the
    // destination to itself, which clears the upper half of a 32-bit register.
    let kept = gpr::read_gpr(gpr, reg)?;
    let mut gpr_t = *gpr;
    let mut gpr_f = *gpr;
    let mut dirty_t = [false; 16];
    write_gpr(bcx, &mut gpr_t, &mut dirty_t, reg, src)?;
    write_gpr(bcx, &mut gpr_f, &mut dirty_t, reg, kept)?;
    gpr[idx] = bcx.ins().select(cond, gpr_t[idx], gpr_f[idx]);
    mark_dirty(dirty, idx);
    Ok(())
}

// The wide signature is a load-bearing JIT lowering helper carrying the whole lowering env.
#[allow(clippy::too_many_arguments)]
pub(in crate::jit) fn lower_setcc(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: Value,
    flag_state: Option<&FlagState>,
    mem: &mut MemEnv,
    m: Mnemonic,
) -> Result<(), LowerError> {
    let cond = match flag_state {
        Some(fs) => flag_cond_fs(bcx, fs, m)?,
        None => flag_cond(bcx, rflags, m)?,
    };
    let one = iconst_u64(bcx, 1);
    let zero = iconst_u64(bcx, 0);
    let val = bcx.ins().select(cond, one, zero);
    match instr.op0_kind() {
        OpKind::Register => write_gpr(bcx, gpr, dirty, instr.op_register(0), val),
        OpKind::Memory => {
            let addr = effective_addr(bcx, instr, gpr, mem)?;
            call_store(bcx, mem, gpr, rflags, addr, 1, val, instr.ip())
        }
        _ => Err(LowerError::form("setcc_form")),
    }
}

/// Compute shift result now; pack flags lazily via [`PendingFlags::Shift`].
// The wide signature is a load-bearing JIT lowering helper carrying the whole lowering env.
#[allow(clippy::too_many_arguments)]
pub(in crate::jit) fn lower_shift_lazy(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: &mut Value,
    pending: &mut PendingFlags,
    flag_state: &mut Option<FlagState>,
    mem: &mut MemEnv,
    kind: ShiftKind,
) -> Result<(), LowerError> {
    // Prior ALU flags go into the SSA state, **not** into the carrier: the shift
    // reads the flags it preserves (`fs.cf` for Rcl/Rcr, `fs.of` when
    // `count_mod != 1`) as `i1`s from `FlagState`, and the only other consumer of
    // `*rflags` here is the fault edge of a *memory* operand read below, which
    // hands out whatever word was last materialised — the same fidelity every
    // other mid-block fault edge already has.
    //
    // This was the eager `flush_pending`, and it is the 39-instruction pack
    // measured at `0x17bb480fc-0x17bb48194` in SDL2's scaled-blit block: the
    // `add` before a `shr` was packed into the word, and the only reader of that
    // word was the next writer's clear-flag mask, which clears exactly the bits
    // it had just inserted. Removing it moves the pack to the block's exit edge
    // (`emit_body_and_term`), where it belongs.
    flush_pending_deferred(bcx, rflags, pending, flag_state);

    // A **memory** operand read below has a fault edge, and that edge hands the
    // guest its architectural flags — so it is the one place in this instruction
    // that needs the word. It pays for it only when the shape can fault there:
    // a register-operand shift (the hot shape, and every shift in the blit
    // block) leaves `*rflags` as the last materialised word and builds nothing.
    let fault_word = if matches!(instr.op_kind(0), OpKind::Memory)
        || matches!(instr.op_kind(1), OpKind::Memory)
    {
        packed_word(bcx, flag_state.as_ref(), *rflags)
    } else {
        *rflags
    };
    let bits = op_width_bits(instr, 0)?;
    // Left to the interpreter: rotates through carry, and a narrow rotate that
    // may come round to where it started, which still writes `CF`.
    if matches!(kind, ShiftKind::Rcl | ShiftKind::Rcr) {
        return Err(LowerError::form("rotate_through_carry"));
    }
    if matches!(kind, ShiftKind::Rol | ShiftKind::Ror) && bits < 32 {
        let full_turn = match instr.op1_kind() {
            OpKind::Register => true,
            _ => {
                let count = instr.immediate(1) & 0x1f;
                count != 0 && count.is_multiple_of(u64::from(bits))
            }
        };
        if full_turn {
            return Err(LowerError::form("rotate_full_turn"));
        }
    }
    let dst_raw = read_op_mem(bcx, instr, 0, gpr, fault_word, mem)?;
    let dst = mask_width(bcx, dst_raw, bits);
    let count_raw = read_op_mem(bcx, instr, 1, gpr, fault_word, mem)?;
    // x86 takes six count bits for a 64-bit operand and five otherwise. Only
    // rotates then reduce by the operand width.
    let count_mask = iconst_u64(bcx, if bits >= 64 { 0x3f } else { 0x1f });
    let count_masked = bcx.ins().band(count_raw, count_mask);
    let bits_v = iconst_u64(bcx, u64::from(bits));
    let plain_shift = matches!(kind, ShiftKind::Shl | ShiftKind::Shr | ShiftKind::Sar);
    let count_mod = if bits >= 64 || plain_shift {
        count_masked
    } else {
        bcx.ins().urem(count_masked, bits_v)
    };
    let is_zero = bcx.ins().icmp_imm_s(IntCC::Equal, count_mod, 0);

    let result_raw = match kind {
        ShiftKind::Shl => bcx.ins().ishl(dst, count_mod),
        ShiftKind::Shr => bcx.ins().ushr(dst, count_mod),
        ShiftKind::Sar => {
            let signed = sext_to_i64(bcx, dst, bits);
            bcx.ins().sshr(signed, count_mod)
        }
        ShiftKind::Rol => {
            let left = bcx.ins().ishl(dst, count_mod);
            let right_amt = bcx.ins().isub(bits_v, count_mod);
            let right = bcx.ins().ushr(dst, right_amt);
            bcx.ins().bor(left, right)
        }
        ShiftKind::Ror => {
            let right = bcx.ins().ushr(dst, count_mod);
            let left_amt = bcx.ins().isub(bits_v, count_mod);
            let left = bcx.ins().ishl(dst, left_amt);
            bcx.ins().bor(left, right)
        }
        ShiftKind::Rcl => {
            // Rcl: CF into LSB, shift left by count, MSB into CF
            let cf_val = if let Some(fs) = flag_state.as_ref() {
                select_flag(bcx, fs.cf, Rflags::CF)
            } else {
                flag_bit(bcx, *rflags, Rflags::CF)
            };
            let left = bcx.ins().ishl(dst, count_mod);
            let right_amt = bcx.ins().isub(bits_v, count_mod);
            let right = bcx.ins().ushr(dst, right_amt);
            let cf_shift = bcx.ins().ishl(cf_val, right_amt);
            let tmp = bcx.ins().bor(left, right);
            bcx.ins().bor(tmp, cf_shift)
        }
        ShiftKind::Rcr => {
            // Rcr: CF into MSB, shift right by count
            let cf_val = if let Some(fs) = flag_state.as_ref() {
                select_flag(bcx, fs.cf, Rflags::CF)
            } else {
                flag_bit(bcx, *rflags, Rflags::CF)
            };
            let right = bcx.ins().ushr(dst, count_mod);
            let left_amt = bcx.ins().isub(bits_v, count_mod);
            let left = bcx.ins().ishl(dst, left_amt);
            let cf_shift = bcx.ins().ishl(cf_val, left_amt);
            let tmp = bcx.ins().bor(left, right);
            bcx.ins().bor(tmp, cf_shift)
        }
    };
    let result = mask_width(bcx, result_raw, bits);
    let final_res = bcx.ins().select(is_zero, dst, result);
    write_op_mem(bcx, instr, 0, gpr, dirty, *rflags, mem, final_res, bits)?;

    // Defer flag packing; materialize_shift_flags keeps old rflags when count_mod==0.
    *pending = PendingFlags::Shift {
        kind,
        dst,
        res: result,
        count_mod,
        bits,
    };
    Ok(())
}
