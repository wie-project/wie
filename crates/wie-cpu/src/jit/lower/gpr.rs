//! GPR operand helpers (read/write, effective-address) and the
//! mov/ALU/shift/push/pop/imul/div/cmpxchg lowering family.
//!
//! The inline mem fast path (the direct-mapped refill probe) lives in
//! [`super::mem`], next to the load/store stages that emit it.

use super::OFF_GS_BASE;
use super::emit::MemEnv;
use super::flags::{
    FlagState, PredSource, add_sub_preds, clear_flags, flags_add, flags_sub, iconst_u64,
    mask_width, pack_add_sub, pending_cf, replace_flag, select_flag,
};
use super::insn::PendingFlags;
use super::mem::{call_load, call_store};

use super::super::block::mem_width_bytes;
use super::err::LowerError;

use crate::regs::Rflags;
use cranelift::prelude::*;
use iced_x86::{Instruction, Mnemonic, OpKind, Register};

pub(super) fn sext_to_i64(bcx: &mut FunctionBuilder<'_>, v: Value, bits: u32) -> Value {
    match bits {
        8 => {
            let t = bcx.ins().ireduce(types::I8, v);
            bcx.ins().sextend(types::I64, t)
        }
        16 => {
            let t = bcx.ins().ireduce(types::I16, v);
            bcx.ins().sextend(types::I64, t)
        }
        32 => {
            let t = bcx.ins().ireduce(types::I32, v);
            bcx.ins().sextend(types::I64, t)
        }
        _ => v,
    }
}

/// Widened 0/1 lane for an i1.
///
/// `uextend` is the whole conversion: a Cranelift `i1` is an `I8` holding exactly
/// 0 or 1, so the value is already the answer and the aarch64 backend emits one
/// `uxtb`. `select(b, 1, 0)` — what this used to be — costs `mov`,`mov`,`csel`
/// for the same number, and every `adc`/`sbb` link and every carry-in widening
/// pays it.
pub(super) fn bool_to_i64(bcx: &mut FunctionBuilder<'_>, b: Value) -> Value {
    bcx.ins().uextend(types::I64, b)
}

pub(super) fn flag_set(bcx: &mut FunctionBuilder<'_>, rflags: Value, bit: Rflags) -> Value {
    let m = iconst_u64(bcx, u64::from(bit));
    let v = bcx.ins().band(rflags, m);
    bcx.ins().icmp_imm_s(IntCC::NotEqual, v, 0)
}

#[derive(Clone, Copy)]
pub(super) enum Arith {
    Add,
    Adc,
    Sub,
    Sbb,
    Xor,
    And,
    Or,
}

pub(super) fn reg_index(reg: Register) -> Result<usize, LowerError> {
    let full = match reg.full_register() {
        Register::RAX => 0,
        Register::RCX => 1,
        Register::RDX => 2,
        Register::RBX => 3,
        Register::RSP => 4,
        Register::RBP => 5,
        Register::RSI => 6,
        Register::RDI => 7,
        Register::R8 => 8,
        Register::R9 => 9,
        Register::R10 => 10,
        Register::R11 => 11,
        Register::R12 => 12,
        Register::R13 => 13,
        Register::R14 => 14,
        Register::R15 => 15,
        _ => return Err(LowerError::form("gpr_register")),
    };
    Ok(full)
}

pub(super) fn reg_size_bits(reg: Register) -> u32 {
    match reg.size() {
        1 => 8,
        2 => 16,
        4 => 32,
        _ => 64,
    }
}

pub(super) fn read_gpr(gpr: &[Value; 16], reg: Register) -> Result<Value, LowerError> {
    let i = reg_index(reg)?;
    Ok(gpr[i])
}

/// Read the logical value of `reg` from the cached GPR pair array.
///
/// Legacy high-byte registers (AH/BH/CH/DH) live at bits 8..15 of the full
/// register: shift down so the logical byte value surfaces (plain `read_gpr`
/// would expose AL's lane). Shared by store paths and operand reads.
pub(super) fn read_gpr_logical(
    bcx: &mut FunctionBuilder<'_>,
    reg: Register,
    gpr: &[Value; 16],
) -> Result<Value, LowerError> {
    let v = read_gpr(gpr, reg)?;
    if reg.size() == 1
        && matches!(
            reg,
            Register::AH | Register::BH | Register::CH | Register::DH
        )
    {
        let sh = bcx.ins().iconst(types::I64, 8);
        Ok(bcx.ins().ushr(v, sh))
    } else {
        Ok(v)
    }
}

/// Compose the value a `mov r/m8..64, reg` store must write for `reg`.
///
/// Helpers consume the LOW bytes of `value`, so a high byte must be shifted
/// down before the store. Without this, `movb %ah, mem` stores AL.
pub(super) fn store_value_from_gpr(
    bcx: &mut FunctionBuilder<'_>,
    reg: Register,
    gpr: &[Value; 16],
) -> Result<Value, LowerError> {
    read_gpr_logical(bcx, reg, gpr)
}

pub(super) fn write_gpr(
    bcx: &mut FunctionBuilder<'_>,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    reg: Register,
    val: Value,
) -> Result<(), LowerError> {
    let i = reg_index(reg)?;
    let bits = reg_size_bits(reg);
    let new_v = if bits == 64 {
        val
    } else if bits == 32 {
        let lo = bcx.ins().ireduce(types::I32, val);
        bcx.ins().uextend(types::I64, lo)
    } else if bits == 16 {
        let old = gpr[i];
        let mask = bcx.ins().iconst(types::I64, !0xffff_i64);
        let cleared = bcx.ins().band(old, mask);
        let low_mask = bcx.ins().iconst(types::I64, 0xffff);
        let low = bcx.ins().band(val, low_mask);
        bcx.ins().bor(cleared, low)
    } else {
        // Legacy high-byte registers (AH/BH/CH/DH) live at bits 8..15 of the
        // full register: merge `val & 0xFF` into that byte.
        if matches!(
            reg,
            Register::AH | Register::BH | Register::CH | Register::DH
        ) {
            let old = gpr[i];
            let keep = bcx.ins().iconst(types::I64, !0xff00_i64);
            let cleared = bcx.ins().band(old, keep);
            let low_mask = bcx.ins().iconst(types::I64, 0xff);
            let low = bcx.ins().band(val, low_mask);
            let shift = bcx.ins().iconst(types::I64, 8);
            let shifted = bcx.ins().ishl(low, shift);
            let new_v = bcx.ins().bor(cleared, shifted);
            gpr[i] = new_v;
            dirty[i] = true;
            return Ok(());
        }
        let old = gpr[i];
        let mask = bcx.ins().iconst(types::I64, !0xff_i64);
        let cleared = bcx.ins().band(old, mask);
        let low_mask = bcx.ins().iconst(types::I64, 0xff);
        let low = bcx.ins().band(val, low_mask);
        bcx.ins().bor(cleared, low)
    };
    gpr[i] = new_v;
    dirty[i] = true;
    Ok(())
}

#[inline]
pub(super) fn mark_dirty(dirty: &mut [bool; 16], idx: usize) {
    dirty[idx] = true;
}

/// Whether `k` is any immediate operand kind (for `imm8`-style SSE immediates).
pub(super) fn is_imm_kind(k: OpKind) -> bool {
    matches!(
        k,
        OpKind::Immediate8
            | OpKind::Immediate8_2nd
            | OpKind::Immediate16
            | OpKind::Immediate32
            | OpKind::Immediate64
            | OpKind::Immediate8to16
            | OpKind::Immediate8to32
            | OpKind::Immediate8to64
            | OpKind::Immediate32to64
    )
}

pub(super) fn read_imm(bcx: &mut FunctionBuilder<'_>, instr: &Instruction, op: u32) -> Value {
    let imm = instr.immediate(op);
    bcx.ins()
        .iconst(types::I64, i64::from_ne_bytes(imm.to_ne_bytes()))
}

pub(super) fn read_op(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    op: u32,
    gpr: &[Value; 16],
) -> Result<Value, LowerError> {
    match instr.op_kind(op) {
        OpKind::Register => {
            let reg = instr.op_register(op);
            // read_gpr_logical shifts AH/BH/CH/DH down so the logical byte
            // value surfaces (mirrors read_op_mem's register handling).
            read_gpr_logical(bcx, reg, gpr)
        }
        OpKind::Immediate8
        | OpKind::Immediate8_2nd
        | OpKind::Immediate16
        | OpKind::Immediate32
        | OpKind::Immediate64
        | OpKind::Immediate8to16
        | OpKind::Immediate8to32
        | OpKind::Immediate8to64
        | OpKind::Immediate32to64 => Ok(read_imm(bcx, instr, op)),
        _ => Err(LowerError::form("operand_kind")),
    }
}

/// Read the branch target of a near **indirect** branch (`call r64`,
/// `call [r/m64]`) as a runtime value.
///
/// The exit path already carries a runtime RIP (`ret` leaves a block that way),
/// so an indirect call needs nothing more than this value: the operand is read
/// here, before the caller pushes the return address, which is the order
/// `call [rsp+disp]` requires.
pub(super) fn indirect_branch_target(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &[Value; 16],
    mem: &mut MemEnv,
    ip: u64,
) -> Result<Value, LowerError> {
    match instr.op0_kind() {
        OpKind::Register => read_gpr(gpr, instr.op_register(0)),
        OpKind::Memory => {
            let addr = effective_addr(bcx, instr, gpr, mem)?;
            let rflags = iconst_u64(bcx, 0);
            call_load(bcx, mem, gpr, rflags, addr, 8, ip)
        }
        _ => Err(LowerError::form("branch_target")),
    }
}

pub(super) fn effective_addr(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &[Value; 16],
    mem: &MemEnv,
) -> Result<Value, LowerError> {
    let base = instr.memory_base();
    let disp = instr.memory_displacement64();
    if let Some(sites) = mem.sites.as_ref() {
        sites.note_operand(base, instr.memory_index(), disp);
    }
    let disp_c = iconst_u64(bcx, disp);
    // RIP-relative: iced already folded next_ip+disp into displacement64.
    if base == Register::RIP || base == Register::EIP {
        return Ok(disp_c);
    }
    let mut addr = disp_c;
    // The decoder reports a segment either as `memory_segment` (override) or as
    // the base register (segment-base addressing); the latter is not a value to
    // read here.
    if base != Register::None && base != Register::GS && base != Register::FS {
        let b = read_gpr(gpr, base)?;
        addr = bcx.ins().iadd(b, addr);
    }
    let index = instr.memory_index();
    if index != Register::None {
        let idx = read_gpr(gpr, index)?;
        let scale = instr.memory_index_scale();
        let scaled = if scale <= 1 {
            idx
        } else if scale.is_power_of_two() {
            // `ishl`, not `imul`. Both compute the same address — x86's SIB scale
            // is 1/2/4/8 and multiplication by a power of two is exactly a left
            // shift modulo 2^64 — but only the shift is foldable: Cranelift's
            // aarch64 addressing-mode matcher turns `iadd(base, ishl(idx, k))`
            // into `[base, index, lsl #k]`, so the scale costs *nothing* at run
            // time and the scale constant never materialises. `imul` by the same
            // constant matched nothing: it kept an `iconst` and emitted a `mul`,
            // which is what the G0 census saw as `imul v106, v111` on the hot
            // path of every scaled guest access.
            let k = i64::from(scale.trailing_zeros());
            bcx.ins().ishl_imm_u(idx, k)
        } else {
            // Unreachable for x86 SIB, kept so a future caller cannot get a
            // silently wrong address from a non-power-of-two scale.
            let s = iconst_u64(bcx, u64::from(scale));
            bcx.ins().imul(idx, s)
        };
        addr = bcx.ins().iadd(addr, scaled);
    }
    // A `67h` address wraps at 32 bits, before any segment base.
    if base.is_gpr32() || index.is_gpr32() {
        addr = bcx.ins().band_imm_u(addr, i64::from(u32::MAX));
    }
    // FS/GS segment overrides: Windows x64 uses GS:0 as the TEB base, so a
    // segment-relative access (gs:[0x30] → TEB.Self) addresses the TEB page
    // bound to the executing engine, never absolute zero. Mirrors the iced
    // interpreter's `effective_address`. The base is loaded from `JitCtx` at
    // run time (`ctx.gs_base`), not baked in at compile time, so the shared
    // compiled-code cache stays correct when a worker engine binds a
    // different TEB page. `lea` takes no segment base.
    let seg = instr.memory_segment();
    let segmented =
        seg == Register::GS || seg == Register::FS || base == Register::GS || base == Register::FS;
    if segmented && instr.mnemonic() != Mnemonic::Lea {
        let gs_p = bcx.ins().iadd_imm_s(mem.ctx_ptr, i64::from(OFF_GS_BASE));
        let gs = bcx.ins().load(types::I64, mem.flags, gs_p, 0);
        addr = bcx.ins().iadd(addr, gs);
    }
    Ok(addr)
}

/// Operand size in bits for ALU (from reg or memory width).
pub(super) fn op_width_bits(instr: &Instruction, op: u32) -> Result<u32, LowerError> {
    match instr.op_kind(op) {
        OpKind::Register => Ok(reg_size_bits(instr.op_register(op))),
        OpKind::Memory => Ok(mem_width_bytes(instr)?.saturating_mul(8)),
        _ => {
            // Immediate: use peer operand size.
            if op == 1 && instr.op0_kind() == OpKind::Register {
                Ok(reg_size_bits(instr.op_register(0)))
            } else if op == 1 && instr.op0_kind() == OpKind::Memory {
                Ok(mem_width_bytes(instr)?.saturating_mul(8))
            } else {
                Ok(64)
            }
        }
    }
}

pub(super) fn read_op_mem(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    op: u32,
    gpr: &[Value; 16],
    rflags: Value,
    mem: &mut MemEnv,
) -> Result<Value, LowerError> {
    match instr.op_kind(op) {
        OpKind::Register => {
            let reg = instr.op_register(op);
            // read_gpr_logical shifts AH/BH/CH/DH down so width masking
            // selects them.
            read_gpr_logical(bcx, reg, gpr)
        }
        OpKind::Memory => {
            let addr = effective_addr(bcx, instr, gpr, mem)?;
            let width = mem_width_bytes(instr)?;
            call_load(bcx, mem, gpr, rflags, addr, width, instr.ip())
        }
        OpKind::Immediate8
        | OpKind::Immediate8_2nd
        | OpKind::Immediate16
        | OpKind::Immediate32
        | OpKind::Immediate64
        | OpKind::Immediate8to16
        | OpKind::Immediate8to32
        | OpKind::Immediate8to64
        | OpKind::Immediate32to64 => Ok(read_imm(bcx, instr, op)),
        _ => Err(LowerError::form("operand_kind")),
    }
}

pub(super) fn lower_mov(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: Value,
    mem: &mut MemEnv,
) -> Result<(), LowerError> {
    let k0 = instr.op0_kind();
    let k1 = instr.op1_kind();
    let ip = instr.ip();
    match (k0, k1) {
        (OpKind::Register, OpKind::Memory) => {
            let addr = effective_addr(bcx, instr, gpr, mem)?;
            let width = mem_width_bytes(instr)?;
            let val = call_load(bcx, mem, gpr, rflags, addr, width, ip)?;
            write_gpr(bcx, gpr, dirty, instr.op_register(0), val)
        }
        (OpKind::Memory, OpKind::Register) => {
            let addr = effective_addr(bcx, instr, gpr, mem)?;
            let width = mem_width_bytes(instr)?;
            let val = store_value_from_gpr(bcx, instr.op_register(1), gpr)?;
            call_store(bcx, mem, gpr, rflags, addr, width, val, ip)
        }
        (OpKind::Memory, _) => {
            let addr = effective_addr(bcx, instr, gpr, mem)?;
            let width = mem_width_bytes(instr)?;
            let val = read_op(bcx, instr, 1, gpr)?;
            call_store(bcx, mem, gpr, rflags, addr, width, val, ip)
        }
        (OpKind::Register, _) => {
            let src = read_op(bcx, instr, 1, gpr)?;
            write_gpr(bcx, gpr, dirty, instr.op_register(0), src)
        }
        _ => Err(LowerError::form("mov_form")),
    }
}

pub(super) fn lower_movx(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: Value,
    mem: &mut MemEnv,
    signed: bool,
) -> Result<(), LowerError> {
    let src_bits = if instr.op1_kind() == OpKind::Memory {
        mem_width_bytes(instr)?.saturating_mul(8)
    } else {
        reg_size_bits(instr.op_register(1))
    };
    let src = if instr.op1_kind() == OpKind::Memory {
        let addr = effective_addr(bcx, instr, gpr, mem)?;
        let width = mem_width_bytes(instr)?;
        call_load(bcx, mem, gpr, rflags, addr, width, instr.ip())?
    } else {
        // read_op shifts AH/BH/CH/DH down so extend_value sees the logical
        // source byte (plain read_gpr would ireduce AL out of the full reg).
        read_op(bcx, instr, 1, gpr)?
    };
    let val = extend_value(bcx, src, src_bits, signed);
    write_gpr(bcx, gpr, dirty, instr.op_register(0), val)
}

pub(super) fn extend_value(
    bcx: &mut FunctionBuilder<'_>,
    src: Value,
    src_bits: u32,
    signed: bool,
) -> Value {
    if signed {
        sext_to_i64(bcx, src, src_bits)
    } else {
        match src_bits {
            8 => {
                let m = bcx.ins().iconst(types::I64, 0xff);
                bcx.ins().band(src, m)
            }
            16 => {
                let m = bcx.ins().iconst(types::I64, 0xffff);
                bcx.ins().band(src, m)
            }
            32 => {
                let m = bcx.ins().iconst(types::I64, 0xffff_ffff);
                bcx.ins().band(src, m)
            }
            _ => src,
        }
    }
}

/// Cwde: sign-extend AX (16-bit) to EAX (32-bit).
/// Cdqe: sign-extend EAX (32-bit) to RAX (64-bit).
/// Both are implicit-accumulator, register-only operations.
pub(super) fn lower_cwde_cdqe(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
) -> Result<(), LowerError> {
    let rax = gpr[0]; // RAX
    let val = if instr.mnemonic() == Mnemonic::Cwde {
        // Cwde: sign-extend AX (bottom 16 bits) to 32-bit EAX (bottom 32 bits).
        // Read RAX, ireduce to I16, sextend to I64 (which zeros upper 32 bits
        // in Cranelift's 64-bit representation), then mask into RAX.
        let low16 = bcx.ins().ireduce(types::I16, rax);
        let ext = bcx.ins().sextend(types::I64, low16);
        // Merge: keep RAX[63:32] unchanged, replace RAX[31:0] with ext[31:0].
        // Since ext is sign-extended, its upper 32 bits are copies of bit 31.
        // But x86 Cwde zero-extends into EAX (upper 32 bits of RAX unchanged).
        // Actually on x86-64, Cwde writes to EAX which zero-extends to RAX.
        // So RAX = zero_extend(sign_extend(AX)).
        ext
    } else {
        // Cdqe: sign-extend EAX (bottom 32 bits) to RAX (full 64 bits).
        // On x86-64, Cdqe writes to RAX (full 64-bit dest).
        let low32 = bcx.ins().ireduce(types::I32, rax);
        bcx.ins().sextend(types::I64, low32)
    };
    write_gpr(bcx, gpr, dirty, Register::RAX, val)
}

/// Cbw: sign-extend AL → AX (upper bytes of RAX unchanged above AX).
pub(super) fn lower_cbw(
    bcx: &mut FunctionBuilder<'_>,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
) -> Result<(), LowerError> {
    let rax = gpr[0];
    let al = bcx.ins().ireduce(types::I8, rax);
    let ax = bcx.ins().sextend(types::I16, al);
    let ax64 = bcx.ins().uextend(types::I64, ax);
    write_gpr(bcx, gpr, dirty, Register::AX, ax64)
}

/// Cwd: sign-extend AX → DX:AX (write DX only; AX unchanged).
pub(super) fn lower_cwd(
    bcx: &mut FunctionBuilder<'_>,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
) -> Result<(), LowerError> {
    let rax = gpr[0];
    let ax = bcx.ins().ireduce(types::I16, rax);
    // DX = 0xFFFF if AX < 0, else 0.
    let ax_s = bcx.ins().sextend(types::I32, ax);
    let is_neg = bcx.ins().icmp_imm_s(IntCC::SignedLessThan, ax_s, 0);
    let ffff = iconst_u64(bcx, 0xffff);
    let zero = iconst_u64(bcx, 0);
    let dx = bcx.ins().select(is_neg, ffff, zero);
    write_gpr(bcx, gpr, dirty, Register::DX, dx)
}

/// Cqto: RDX = (RAX < 0) ? 0xFFFF_FFFF_FFFF_FFFF : 0 (sign-extend RAX into
/// RDX:RAX). Required by SDL2's tick math (`cqto` + `idivq`).
pub(super) fn lower_cqto(
    bcx: &mut FunctionBuilder<'_>,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
) -> Result<(), LowerError> {
    let rax = gpr[0];
    // Arithmetic shift by 63 yields all-ones for negative, zero otherwise —
    // exactly the Cqo RDX value, as plain IR (no select/iconst needed).
    let dx = bcx.ins().sshr_imm_u(rax, 63);
    write_gpr(bcx, gpr, dirty, Register::RDX, dx)
}

/// Bswap r32/r64: reverse bytes. r32 write zero-extends into the full GPR.
pub(super) fn lower_bswap(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
) -> Result<(), LowerError> {
    let reg = instr.op_register(0);
    let bits = reg_size_bits(reg);
    let val = read_gpr(gpr, reg)?;
    let swapped = match bits {
        32 => {
            let lo = bcx.ins().ireduce(types::I32, val);
            let s = bcx.ins().bswap(lo);
            bcx.ins().uextend(types::I64, s)
        }
        64 => bcx.ins().bswap(val),
        _ => return Err(LowerError::form("bswap_width")),
    };
    write_gpr(bcx, gpr, dirty, reg, swapped)
}

/// Leave: RSP ← RBP; RBP ← [RSP]; RSP += 8 (pop frame).
pub(super) fn lower_leave(
    bcx: &mut FunctionBuilder<'_>,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: Value,
    mem: &mut MemEnv,
    ip: u64,
) -> Result<(), LowerError> {
    // MOV RSP, RBP
    gpr[4] = gpr[5];
    mark_dirty(dirty, 4);
    // POP RBP
    let rsp = gpr[4];
    let val = call_load(bcx, mem, gpr, rflags, rsp, 8, ip)?;
    let new_rsp = bcx.ins().iadd_imm_s(rsp, 8);
    gpr[4] = new_rsp;
    mark_dirty(dirty, 4);
    gpr[5] = val;
    mark_dirty(dirty, 5);
    Ok(())
}

/// Pushfq: push full RFLAGS (64-bit) onto the stack.
pub(super) fn lower_pushfq(
    bcx: &mut FunctionBuilder<'_>,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: Value,
    mem: &mut MemEnv,
    ip: u64,
) -> Result<(), LowerError> {
    let rsp = gpr[4];
    let new_rsp = bcx.ins().iadd_imm_s(rsp, -8);
    call_store(bcx, mem, gpr, rflags, new_rsp, 8, rflags, ip)?;
    gpr[4] = new_rsp;
    mark_dirty(dirty, 4);
    Ok(())
}

/// Popfq: pop into RFLAGS; force reserved bit 1 (ALWAYS1).
pub(super) fn lower_popfq(
    bcx: &mut FunctionBuilder<'_>,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: &mut Value,
    mem: &mut MemEnv,
    ip: u64,
) -> Result<(), LowerError> {
    let rsp = gpr[4];
    let val = call_load(bcx, mem, gpr, *rflags, rsp, 8, ip)?;
    let new_rsp = bcx.ins().iadd_imm_s(rsp, 8);
    gpr[4] = new_rsp;
    mark_dirty(dirty, 4);
    // Keep ALWAYS1 set; clear it first then OR so the bit is definite.
    let cleared = clear_flags(bcx, val, Rflags::ALWAYS1);
    let always1 = iconst_u64(bcx, u64::from(Rflags::ALWAYS1));
    *rflags = bcx.ins().bor(cleared, always1);
    Ok(())
}

pub(super) fn lower_lea(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    mem: &MemEnv,
) -> Result<(), LowerError> {
    let addr = effective_addr(bcx, instr, gpr, mem)?;
    write_gpr(bcx, gpr, dirty, instr.op_register(0), addr)
}

/// 64-bit push (Intel: value of RSP before decrement is what `push rsp` stores).
pub(super) fn lower_push(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: Value,
    mem: &mut MemEnv,
) -> Result<(), LowerError> {
    let size = 8_u32;
    let val = match instr.op0_kind() {
        OpKind::Register => read_gpr(gpr, instr.op_register(0))?,
        OpKind::Memory => {
            let addr = effective_addr(bcx, instr, gpr, mem)?;
            let width = mem_width_bytes(instr)?;
            call_load(bcx, mem, gpr, rflags, addr, width, instr.ip())?
        }
        _ => read_imm(bcx, instr, 0),
    };
    let rsp = gpr[4];
    let new_rsp = bcx.ins().iadd_imm_s(rsp, -i64::from(size));
    call_store(bcx, mem, gpr, rflags, new_rsp, size, val, instr.ip())?;
    gpr[4] = new_rsp;
    mark_dirty(dirty, 4);
    Ok(())
}

pub(super) fn lower_pop(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: Value,
    mem: &mut MemEnv,
) -> Result<(), LowerError> {
    let size = 8_u32;
    let rsp = gpr[4];
    let val = call_load(bcx, mem, gpr, rflags, rsp, size, instr.ip())?;
    let new_rsp = bcx.ins().iadd_imm_s(rsp, i64::from(size));
    gpr[4] = new_rsp;
    mark_dirty(dirty, 4);
    match instr.op0_kind() {
        OpKind::Register => {
            // pop rsp: write the popped value (already advanced rsp).
            write_gpr(bcx, gpr, dirty, instr.op_register(0), val)
        }
        OpKind::Memory => {
            let addr = effective_addr(bcx, instr, gpr, mem)?;
            let width = mem_width_bytes(instr)?;
            call_store(bcx, mem, gpr, rflags, addr, width, val, instr.ip())
        }
        _ => Err(LowerError::form("pop_form")),
    }
}

/// The AF recipe a *logic* writer inherits from the pending record it replaces.
///
/// AF is the one flag `and`/`or`/`xor`/`test` keep, so the record they overwrite
/// is the only place it exists. Arithmetic records carry their own operands;
/// a chain of logic writers hands the recipe straight on; anything that has
/// already materialised its flags (or never described them) contributes nothing.
fn inherited_af(bcx: &mut FunctionBuilder<'_>, pending: &PendingFlags) -> Option<Value> {
    match *pending {
        PendingFlags::Add { a, b, res, .. }
        | PendingFlags::Sub { a, b, res, .. }
        | PendingFlags::Adc { a, b, res, .. }
        | PendingFlags::Sbb { a, b, res, .. } => {
            Some(crate::jit::lower::flags::af_fold(bcx, a, b, res))
        }
        PendingFlags::Logic { af_from, .. } => af_from,
        // INC/DEC are `add`/`sub` by 1 but carry no `b` operand here, and a
        // shift's AF is the *incoming* one; both are left for a follow-up rather
        // than guessed — a wrong AF recipe is worse than a missing one.
        PendingFlags::Inc { .. } | PendingFlags::Dec { .. } | PendingFlags::Shift { .. } => None,
        PendingFlags::None => None,
    }
}

/// Lazy ALU: defer flag packing; overwrite previous pending (last writer wins).
// The wide signature is a load-bearing JIT lowering helper carrying the whole lowering env.
#[allow(clippy::too_many_arguments)]
pub(super) fn lower_arith_lazy(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: &mut Value,
    pending: &mut PendingFlags,
    mem: &mut MemEnv,
    op: Arith,
) -> Result<(), LowerError> {
    let bits = op_width_bits(instr, 0)?;
    let a_raw = read_op_mem(bcx, instr, 0, gpr, *rflags, mem)?;
    let b_raw = read_op_mem(bcx, instr, 1, gpr, *rflags, mem)?;
    let a = mask_width(bcx, a_raw, bits);
    let b = mask_width(bcx, b_raw, bits);
    let res = match op {
        Arith::Add => bcx.ins().iadd(a, b),
        Arith::Sub => bcx.ins().isub(a, b),
        Arith::Xor => bcx.ins().bxor(a, b),
        Arith::And => bcx.ins().band(a, b),
        Arith::Or => bcx.ins().bor(a, b),
        Arith::Adc | Arith::Sbb => return Err(LowerError::form("lazy_arith_op")),
    };
    let res_m = mask_width(bcx, res, bits);
    write_op_mem(bcx, instr, 0, gpr, dirty, *rflags, mem, res_m, bits)?;
    *pending = match op {
        Arith::Add => PendingFlags::Add {
            a,
            b,
            res: res_m,
            bits,
        },
        Arith::Sub => PendingFlags::Sub {
            a,
            b,
            res: res_m,
            bits,
        },
        Arith::Xor | Arith::And | Arith::Or => PendingFlags::Logic {
            res: res_m,
            bits,
            af_from: inherited_af(bcx, pending),
        },
        Arith::Adc | Arith::Sbb => PendingFlags::None,
    };
    Ok(())
}

pub(super) fn lower_cmp_test_lazy(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    rflags: &mut Value,
    pending: &mut PendingFlags,
    mem: &mut MemEnv,
    is_cmp: bool,
) -> Result<(), LowerError> {
    let bits = op_width_bits(instr, 0)?;
    let a_raw = read_op_mem(bcx, instr, 0, gpr, *rflags, mem)?;
    let b_raw = read_op_mem(bcx, instr, 1, gpr, *rflags, mem)?;
    let a = mask_width(bcx, a_raw, bits);
    let b = mask_width(bcx, b_raw, bits);
    if is_cmp {
        let res_raw = bcx.ins().isub(a, b);
        let res = mask_width(bcx, res_raw, bits);
        *pending = PendingFlags::Sub { a, b, res, bits };
    } else {
        let res_raw = bcx.ins().band(a, b);
        let res = mask_width(bcx, res_raw, bits);
        *pending = PendingFlags::Logic {
            res,
            bits,
            af_from: inherited_af(bcx, pending),
        };
    }
    Ok(())
}

/// ADC/SBB: the carry-in read from the **pending** flags, the result written
/// now, the flags deferred like every other writer.
///
/// This replaces the eager pair `flush_pending` + `lower_arith`. Between them,
/// an `adc` in a chain paid: the pending writer's six flag predicates, a
/// 20-instruction pack of the carrier (`mov x, #-0x8d6`, `and`, six
/// `uxtb`/`orr`), then the `adc`'s own six predicates and a *second* pack. Of
/// all that, the next link of the chain reads **one bit**: CF. Four of the six
/// flags the flush computes are dead by construction, because `adc`/`sbb` define
/// all six — nothing between the previous writer and this instruction can
/// observe the other five.
///
/// So: read CF from the pending predicate ([`pending_cf`]), write the result,
/// and leave the new flags pending. A chain of `adc`s now costs one CF predicate
/// per link and packs once, at the block edge, where the word is observed.
///
/// Fidelity: the flags this instruction *produces* are assigned by
/// `assign_adc`/`assign_sbb` at flush time, from the same operands and the same
/// carry-in lane as before — the `PredSource::CarryIn` distinction (`sbb`'s OF
/// is the OF of `d - s - cf`, which is not the OF of `d - s`) is untouched,
/// because the assignment is untouched.
// The wide signature is a load-bearing JIT lowering helper carrying the whole lowering env.
#[allow(clippy::too_many_arguments)]
pub(super) fn lower_arith_carry_lazy(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: &mut Value,
    pending: &mut PendingFlags,
    flag_state: &mut Option<FlagState>,
    mem: &mut MemEnv,
    op: Arith,
) -> Result<(), LowerError> {
    let bits = op_width_bits(instr, 0)?;
    // Before the operand reads: a `Shift` pending state flushes here (without
    // packing), and the fault edge of a memory operand should see the word from
    // after that.
    let cf_val = pending_cf(bcx, rflags, pending, flag_state);
    let a_raw = read_op_mem(bcx, instr, 0, gpr, *rflags, mem)?;
    let b_raw = read_op_mem(bcx, instr, 1, gpr, *rflags, mem)?;
    let a = mask_width(bcx, a_raw, bits);
    let b = mask_width(bcx, b_raw, bits);
    let res = match op {
        Arith::Adc => {
            let t = bcx.ins().iadd(a, b);
            bcx.ins().iadd(t, cf_val)
        }
        Arith::Sbb => {
            let t = bcx.ins().isub(a, b);
            bcx.ins().isub(t, cf_val)
        }
        _ => return Err(LowerError::form("carry_lazy_arith_op")),
    };
    let res_m = mask_width(bcx, res, bits);
    write_op_mem(bcx, instr, 0, gpr, dirty, *rflags, mem, res_m, bits)?;
    *pending = match op {
        Arith::Adc => PendingFlags::Adc {
            a,
            b,
            cf: cf_val,
            res: res_m,
            bits,
        },
        _ => PendingFlags::Sbb {
            a,
            b,
            cf: cf_val,
            res: res_m,
            bits,
        },
    };
    Ok(())
}

/// SBB flags: match iced full-width borrow CF (do not mask `s+cf` before CF test).
pub(super) fn flags_sbb(
    bcx: &mut FunctionBuilder<'_>,
    old: Value,
    d: Value,
    s: Value,
    cf: Value,
    result: Value,
    bits: u32,
) -> Value {
    // Base ZF/SF/PF/AF/OF from (d - s) then correct CF/OF for carry-in.
    let mut f = flags_sub(bcx, old, d, s, result, bits);
    // CF = d < s + cf (full width; s+cf may exceed operand size).
    let s_plus_cf = bcx.ins().iadd(s, cf);
    let cf_b = if bits >= 64 {
        // For 64-bit: overflow of s+cf means always borrow; else d < s+cf.
        let c_ov = bcx.ins().icmp(IntCC::UnsignedLessThan, s_plus_cf, s); // s+cf wrapped
        let c_lt = bcx.ins().icmp(IntCC::UnsignedLessThan, d, s_plus_cf);
        let c_ovi = bool_to_i64(bcx, c_ov);
        let c_lti = bool_to_i64(bcx, c_lt);
        let any = bcx.ins().bor(c_ovi, c_lti);
        let zero = iconst_u64(bcx, 0);
        bcx.ins().icmp(IntCC::NotEqual, any, zero)
    } else {
        // `s`/`d` masked to operand width; `s+cf` may be 2^bits — then CF is always set.
        bcx.ins().icmp(IntCC::UnsignedLessThan, d, s_plus_cf)
    };
    // For bits < 64, s_plus_cf may have bits above `bits` set (when s=mask and cf=1).
    // `d` is masked so d < s_plus_cf is correct when s_plus_cf > mask.
    let cf_on = select_flag(bcx, cf_b, Rflags::CF);
    f = replace_flag(bcx, f, Rflags::CF, cf_on);
    f
}

/// ADC flags: match iced `set_add_flags(d, s, result)` then CF from wide add.
pub(super) fn flags_adc(
    bcx: &mut FunctionBuilder<'_>,
    old: Value,
    d: Value,
    s: Value,
    cf: Value,
    result: Value,
    bits: u32,
) -> Value {
    // `CarryIn`: OF must be read from `result`, which includes the carry.
    let (carry, overflow, aux) =
        add_sub_preds(bcx, d, s, result, bits, false, PredSource::CarryIn, false);
    let mut f = pack_add_sub(bcx, old, carry, overflow, aux, result, bits);
    if bits >= 64 {
        let sum_ds = bcx.ins().iadd(d, s);
        let c1 = bcx.ins().icmp(IntCC::UnsignedLessThan, sum_ds, d);
        let sum = bcx.ins().iadd(sum_ds, cf);
        let c2 = bcx.ins().icmp(IntCC::UnsignedLessThan, sum, sum_ds);
        let c1i = bool_to_i64(bcx, c1);
        let c2i = bool_to_i64(bcx, c2);
        let any = bcx.ins().bor(c1i, c2i);
        let zero = iconst_u64(bcx, 0);
        let any_b = bcx.ins().icmp(IntCC::NotEqual, any, zero);
        let cf_on = select_flag(bcx, any_b, Rflags::CF);
        f = replace_flag(bcx, f, Rflags::CF, cf_on);
    } else {
        let t = bcx.ins().iadd(d, s);
        let sum = bcx.ins().iadd(t, cf);
        let sh = iconst_u64(bcx, u64::from(bits));
        let shifted = bcx.ins().ushr(sum, sh);
        let zero = iconst_u64(bcx, 0);
        let cf_b = bcx.ins().icmp(IntCC::NotEqual, shifted, zero);
        let cf_on = select_flag(bcx, cf_b, Rflags::CF);
        f = replace_flag(bcx, f, Rflags::CF, cf_on);
    }
    f
}

pub(super) fn lower_imul(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: &mut Value,
    flag_state: Option<&mut FlagState>,
    mem: &mut MemEnv,
) -> Result<(), LowerError> {
    let nops = instr.op_count();
    let bits = op_width_bits(instr, 0)?;
    if nops == 1 {
        return lower_imul_widening32(bcx, instr, gpr, dirty, rflags, flag_state, mem);
    }
    let (a_raw, b_raw) = match nops {
        2 => (
            read_op_mem(bcx, instr, 0, gpr, *rflags, mem)?,
            read_op_mem(bcx, instr, 1, gpr, *rflags, mem)?,
        ),
        3 => (
            read_op_mem(bcx, instr, 1, gpr, *rflags, mem)?,
            read_imm(bcx, instr, 2),
        ),
        _ => return Err(LowerError::form("imul_operand_count")),
    };
    let a_m = mask_width(bcx, a_raw, bits);
    let b_m = mask_width(bcx, b_raw, bits);
    let a = sext_to_i64(bcx, a_m, bits);
    let b = sext_to_i64(bcx, b_m, bits);
    let (lo, overflow) = if bits >= 64 {
        let lo = bcx.ins().imul(a, b);
        let hi = bcx.ins().smulhi(a, b);
        let sh = iconst_u64(bcx, 63);
        let sign = bcx.ins().sshr(lo, sh);
        let ov = bcx.ins().icmp(IntCC::NotEqual, hi, sign);
        (lo, ov)
    } else {
        let product = bcx.ins().imul(a, b);
        let lo = mask_width(bcx, product, bits);
        let expected = sext_to_i64(bcx, lo, bits);
        let ov = bcx.ins().icmp(IntCC::NotEqual, product, expected);
        (lo, ov)
    };
    write_op_mem(bcx, instr, 0, gpr, dirty, *rflags, mem, lo, bits)?;
    set_mul_flags(bcx, rflags, flag_state, overflow);
    Ok(())
}

/// Record IMUL's CF = OF = `overflow`.
///
/// With SSA flags the state is the authority and the word is only rebuilt by a
/// pack at an edge that needs it, so the two flags go straight into the state
/// and nothing is packed here: the caller flushed the previous writer with
/// `flush_pending_deferred`, not `flush_pending`, which is what removes the full
/// pack of six flags (parity chain included) that used to sit in front of every
/// `imul`. Without SSA flags the word is the carrier and is updated bit-wise.
fn set_mul_flags(
    bcx: &mut FunctionBuilder<'_>,
    rflags: &mut Value,
    flag_state: Option<&mut FlagState>,
    overflow: Value,
) {
    if let Some(fs) = flag_state {
        fs.assign_mul_keep(overflow);
        return;
    }
    let cf_on = select_flag(bcx, overflow, Rflags::CF);
    let of_on = select_flag(bcx, overflow, Rflags::OF);
    let f = replace_flag(bcx, *rflags, Rflags::CF, cf_on);
    *rflags = replace_flag(bcx, f, Rflags::OF, of_on);
}

/// One-operand `imul r/m32`: `EDX:EAX = EAX * r/m32` (signed), CF = OF = the
/// high half is not the sign-extension of the low half.
///
/// The 64-bit product of two sign-extended 32-bit values is exact in an `i64`,
/// so one `imul` gives both halves. The other four flags are undefined for
/// IMUL, which is why the SSA mirror only needs CF/OF (see `assign_mul_keep`).
/// Other widths are rejected by `imul_is_lowerable` and stay in the interpreter.
fn lower_imul_widening32(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: &mut Value,
    flag_state: Option<&mut FlagState>,
    mem: &mut MemEnv,
) -> Result<(), LowerError> {
    if op_width_bits(instr, 0)? != 32 {
        return Err(LowerError::form("imul1_width"));
    }
    let src_raw = read_op_mem(bcx, instr, 0, gpr, *rflags, mem)?;
    let src_m = mask_width(bcx, src_raw, 32);
    let eax_m = mask_width(bcx, read_gpr(gpr, Register::EAX)?, 32);
    let a = sext_to_i64(bcx, eax_m, 32);
    let b = sext_to_i64(bcx, src_m, 32);
    let product = bcx.ins().imul(a, b);
    let lo = mask_width(bcx, product, 32);
    let sh = iconst_u64(bcx, 32);
    let hi = bcx.ins().sshr(product, sh);
    let expected = sext_to_i64(bcx, lo, 32);
    let overflow = bcx.ins().icmp(IntCC::NotEqual, product, expected);
    write_gpr(bcx, gpr, dirty, Register::EAX, lo)?;
    write_gpr(bcx, gpr, dirty, Register::EDX, hi)?;
    set_mul_flags(bcx, rflags, flag_state, overflow);
    Ok(())
}

/// Lower `div`/`idiv` (32- and 64-bit).
///
/// x86 32-bit division: dividend = EDX:EAX (64-bit), divisor = r/m32,
/// quotient → EAX, remainder → EDX.  64-bit: dividend = RDX:RAX (128-bit),
/// divisor = r/m64, quotient → RAX, remainder → RDX.  `div` is unsigned,
/// `idiv` signed.
///
/// Zero divisor: the iced interpreter raises `DivideByZero`.  Cranelift's
/// `udiv`/`sdiv` trap on zero, which would abort the host process, so the
/// divisor is guarded (clamped to 1) and the result forced to 0 when the
/// original divisor was zero — matching AArch64 hardware `udiv`/`sdiv`
/// semantics.  Only affects buggy guests that divide by zero.
/// Signed 64-bit INT_MIN/-1 (also a hardware #DE) is likewise forced to
/// q=INT_MIN, r=0 instead of trapping.
/// 64-bit DIV/IDIV host helper: dividend = hi:lo (128-bit), divisor = dv.
/// `op` bit 0: 0 = unsigned, 1 = signed. `op` bit 1: 0 = return the quotient,
/// 1 = return the remainder. (The helper used to pack both into one `u64` as
/// `(r << 64) | q`, but a 64-bit shift by 64 is a shift by 0, so it returned
/// `r | q` and every 64-bit `div`/`idiv` with a non-zero remainder produced
/// garbage in both RAX and RDX. One half per call cannot be mispacked.)
/// Zero divisor → 0. Signed INT_MIN/-1 (hardware #DE) → 0.
pub(crate) extern "C" fn wie_div64(op: u64, hi: u64, lo: u64, dv: u64) -> u64 {
    if dv == 0 {
        return 0;
    }
    let want_rem = op & 2 != 0;
    if op & 1 == 0 {
        let n = ((hi as u128) << 64) | lo as u128;
        let d = dv as u128;
        if want_rem {
            (n % d) as u64
        } else {
            (n / d) as u64 // >64-bit quotient wraps low half (hw would #DE)
        }
    } else {
        let n = (((hi as i64) as i128) << 64) | lo as i128;
        let d = dv as i64 as i128;
        if d == -1 && n == i128::MIN {
            return 0; // hardware #DE; benign fallback q=0,r=0
        }
        if want_rem {
            ((n % d) as i64) as u64
        } else {
            ((n / d) as i64) as u64
        }
    }
}

pub(super) fn lower_div(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: &mut Value,
    mem: &mut MemEnv,
) -> Result<(), LowerError> {
    let signed = instr.mnemonic() == Mnemonic::Idiv;
    let bits = op_width_bits(instr, 0)?;
    if bits != 32 && bits != 64 {
        return Err(LowerError::form("div_width"));
    }
    if bits == 64 {
        // ── 64-bit path: host helper (dividend = RDX:RAX 128-bit) ──
        let rax = read_gpr(gpr, Register::RAX)?;
        let rdx = read_gpr(gpr, Register::RDX)?;
        let div_op = read_op_mem(bcx, instr, 0, gpr, *rflags, mem)?; // I64
        let cref = mem
            .div64_ref
            .ok_or_else(|| LowerError::verifier("internal: div64 helper not declared"))?;
        // Two calls, one half each: both read RDX:RAX before either write.
        let q_op = iconst_u64(bcx, u64::from(signed));
        let q_call = bcx.ins().call(cref, &[q_op, rdx, rax, div_op]);
        let q64 = bcx.inst_results(q_call)[0];
        let r_op = iconst_u64(bcx, u64::from(signed) | 2);
        let r_call = bcx.ins().call(cref, &[r_op, rdx, rax, div_op]);
        let r64 = bcx.inst_results(r_call)[0];
        // RDX, not EDX: a 64-bit remainder is 64 bits wide (`Register::EDX`
        // would zero-extend its low half and drop the rest).
        write_gpr(bcx, gpr, dirty, Register::RAX, q64)?;
        write_gpr(bcx, gpr, dirty, Register::RDX, r64)?;
        return Ok(());
    }

    // Dividend = EDX:EAX as 64-bit (signed for idiv, unsigned for div).
    let eax = mask_width(bcx, read_gpr(gpr, Register::EAX)?, 32);
    let edx = mask_width(bcx, read_gpr(gpr, Register::EDX)?, 32);
    let eax32 = bcx.ins().ireduce(types::I32, eax);
    let eax64 = bcx.ins().uextend(types::I64, eax32);
    let edx64 = if signed {
        let edx32 = bcx.ins().ireduce(types::I32, edx);
        bcx.ins().sextend(types::I64, edx32)
    } else {
        let edx32 = bcx.ins().ireduce(types::I32, edx);
        bcx.ins().uextend(types::I64, edx32)
    };
    let sh = iconst_u64(bcx, 32);
    let hi = bcx.ins().ishl(edx64, sh);
    let dividend = bcx.ins().bor(hi, eax64);

    // Divisor = operand 0, sign/zero-extended to 64.
    let divisor_operand = read_op_mem(bcx, instr, 0, gpr, *rflags, mem)?;
    let div_raw = mask_width(bcx, divisor_operand, 32);
    let divisor = if signed {
        let d32 = bcx.ins().ireduce(types::I32, div_raw);
        bcx.ins().sextend(types::I64, d32)
    } else {
        let d32 = bcx.ins().ireduce(types::I32, div_raw);
        bcx.ins().uextend(types::I64, d32)
    };

    // Zero-divisor guard: clamp to 1 for the division, then force q=r=0 when
    // the original divisor was zero (Cranelift traps on zero divisor).
    let zero = iconst_u64(bcx, 0);
    let one = iconst_u64(bcx, 1);
    let is_zero = bcx.ins().icmp(IntCC::Equal, divisor, zero);
    let divisor_safe = bcx.ins().select(is_zero, one, divisor);

    // One hardware divide, not two: the remainder is `n - q * d`. `sdiv`/`srem`
    // each lower to their own divide plus trap checks, and a DOOM Retro column
    // drawer runs `idiv edi` once per pixel — about half of that loop's time.
    // For truncating division (`sdiv`/`udiv`, which is what x86 does) the
    // identity is exact in 64 bits, because the dividend is at most 2^63 and the
    // product `q * d` never exceeds it in magnitude.
    let q = if signed {
        bcx.ins().sdiv(dividend, divisor_safe)
    } else {
        bcx.ins().udiv(dividend, divisor_safe)
    };
    let product = bcx.ins().imul(q, divisor_safe);
    let r = bcx.ins().isub(dividend, product);
    let q = bcx.ins().select(is_zero, zero, q);
    let r = bcx.ins().select(is_zero, zero, r);

    // EAX = low 32 of quotient, EDX = low 32 of remainder.
    write_gpr(bcx, gpr, dirty, Register::EAX, q)?;
    write_gpr(bcx, gpr, dirty, Register::EDX, r)?;
    Ok(())
}

/// Lower Bt/Bts/Btr/Btc (bit test / set / reset / complement) with direct flag write.
/// Flushes pending flags first, then reads the dest, computes the bit,
/// sets CF in rflags, and for Bts/Btr/Btc writes the modified value back.
///
/// The bit index is masked by the operand width, which is right for a register
/// destination and for an immediate offset.
pub(super) fn lower_bit_test_op(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: &mut Value,
    mem: &mut MemEnv,
) -> Result<(), LowerError> {
    let bits = op_width_bits(instr, 0)?;
    // A register offset into memory addresses a bit string, reaching past the
    // operand: the interpreter's job.
    if instr.op0_kind() == OpKind::Memory && instr.op1_kind() == OpKind::Register {
        return Err(LowerError::form("bt_bit_string"));
    }
    let val_raw = read_op_mem(bcx, instr, 0, gpr, *rflags, mem)?;
    let val = mask_width(bcx, val_raw, bits);

    // Compute bit index from operand 1 (register or immediate). The source is
    // narrowed to 32 bits only to drop the garbage above the low bits we are
    // about to mask; the width-specific mask is applied next.
    let bit_idx = if instr.op1_kind() == OpKind::Register {
        let idx_raw = read_gpr(gpr, instr.op_register(1))?;
        mask_width(bcx, idx_raw, 32)
    } else {
        let imm = read_imm(bcx, instr, 1);
        mask_width(bcx, imm, 32)
    };

    // Mask the bit index to the **operand width**: x86 takes `index mod operand
    // size in bits`, so the mask is `bits - 1` — 3 bits for a byte, 4 for a word,
    // 5 for a dword, 6 for a qword. This used to hardcode `31` for everything
    // narrower than 64 bits, which is only right at 32: `bt ax, 20` must address
    // bit 4 of AX, and the old mask left the shift at 20, so the JIT read CF from
    // a zero-extended bit (always 0) and `bts`/`btr`/`btc` wrote bit 20 of the
    // 64-bit slot instead of bit 4 of the word. The interpreter masked with
    // `% bits` all along, so the two engines disagreed on the same bytes.
    let max_bits = iconst_u64(bcx, u64::from(bits.saturating_sub(1)));
    let idx_masked = bcx.ins().band(bit_idx, max_bits);

    // Compute the bit value at `idx_masked` -> CF = (val >> idx_masked) & 1
    let shifted = bcx.ins().ushr(val, idx_masked);
    let one = iconst_u64(bcx, 1);
    let bit_val = bcx.ins().band(shifted, one);
    let is_set = bcx.ins().icmp_imm_s(IntCC::NotEqual, bit_val, 0);
    let cf_on = select_flag(bcx, is_set, Rflags::CF);
    *rflags = replace_flag(bcx, *rflags, Rflags::CF, cf_on);

    // For Bts/Btr/Btc, write back the modified value.
    let mnemonic = instr.mnemonic();
    if matches!(mnemonic, Mnemonic::Bts | Mnemonic::Btr | Mnemonic::Btc) {
        let bit_mask = bcx.ins().ishl(one, idx_masked);
        let new_val = if mnemonic == Mnemonic::Bts {
            // Set the bit: val | (1 << idx)
            bcx.ins().bor(val, bit_mask)
        } else if mnemonic == Mnemonic::Btr {
            // Clear the bit: val & !(1 << idx)
            let not_mask = bcx.ins().bnot(bit_mask);
            bcx.ins().band(val, not_mask)
        } else {
            // Complement the bit: val ^ (1 << idx)
            bcx.ins().bxor(val, bit_mask)
        };
        let new_val_full = if bits < 64 {
            // Preserve upper bits of the full register/mem cell when partial.
            let full_mask = iconst_u64(bcx, (1_u64 << bits) - 1);
            let not_full = bcx.ins().bnot(full_mask);
            let cleared = bcx.ins().band(val_raw, not_full);
            bcx.ins().bor(cleared, new_val)
        } else {
            new_val
        };
        write_op_mem(bcx, instr, 0, gpr, dirty, *rflags, mem, new_val_full, bits)?;
    }

    Ok(())
}

/// Lower Xadd (exchange and add): temp = dst; dst = dst + src; src = temp.
/// Sets ADD flags. Flushes pending flags before operation.
pub(super) fn lower_xadd(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: &mut Value,
    mem: &mut MemEnv,
) -> Result<(), LowerError> {
    let bits = op_width_bits(instr, 0)?;
    let dst_raw = read_op_mem(bcx, instr, 0, gpr, *rflags, mem)?;
    let src_raw = read_op_mem(bcx, instr, 1, gpr, *rflags, mem)?;
    let dst_val = mask_width(bcx, dst_raw, bits);
    let src_val = mask_width(bcx, src_raw, bits);

    // Add in I64: both operands are zero-extended to their operand width, so
    // the low `bits` of the I64 sum are the correct wrapped x86 result.
    // Narrowing here then re-reducing in sext_to_i64 produced an invalid
    // `ireduce.i32` on an already-I32 value (verifier abort / dfg OOB).
    let sum = bcx.ins().iadd(dst_val, src_val);
    let sum_ext = sext_to_i64(bcx, sum, bits);

    // The destination is written last, so that `xadd r, r` keeps the sum —
    // except a memory one, whose address may use the source register. The
    // source (operand 1) is always a register.
    if instr.op0_kind() == OpKind::Memory {
        write_op_mem(bcx, instr, 0, gpr, dirty, *rflags, mem, sum_ext, bits)?;
        write_gpr(bcx, gpr, dirty, instr.op_register(1), dst_val)?;
    } else {
        write_gpr(bcx, gpr, dirty, instr.op_register(1), dst_val)?;
        write_op_mem(bcx, instr, 0, gpr, dirty, *rflags, mem, sum_ext, bits)?;
    }

    // Set ADD flags
    *rflags = flags_add(bcx, *rflags, dst_val, src_val, sum_ext, bits);
    Ok(())
}

/// The `CMPXCHG` accumulator for an operand width: AX / EAX / RAX.
///
/// `CMPXCHG r/m, r` compares the destination against the accumulator, which iced
/// does not expose as an operand — it is an implicit architectural operand, so
/// the lowerer has to name the register itself. There is no 8-bit `CMPXCHG` in
/// the ISA (the sub-word RMWs are `CMPXCHG8B`/`CMPXCHG16B`), which is why this
/// has no `8` arm: `0F B1 /r` without REX/0x66 decodes as the 32-bit form.
pub(super) fn accumulator_register(bits: u32) -> Result<Register, LowerError> {
    match bits {
        16 => Ok(Register::AX),
        32 => Ok(Register::EAX),
        64 => Ok(Register::RAX),
        _ => Err(LowerError::form("cmpxchg_width")),
    }
}

/// Lower CmpXchg (compare and exchange):
/// Compare dst with accumulator (AX/EAX/RAX). If equal, dst = src, else accumulator = dst.
/// Sets the flags of `CMP acc, dst`. Flushes pending flags before operation.
///
/// The accumulator reaches this function through [`read_gpr`], like every other
/// register read here. That is what makes the *width* explicit, and it is why
/// the missing live-in bit is so easy to miss: `CmpXchg` names its accumulator
/// nowhere in its operand list, so `mark_insn_gprs` cannot mark RAX live for a
/// block whose only accumulator user is this instruction, and a register that is
/// not live stays the `iconst 0` placeholder in `entry_gpr` — the block then
/// compares against 0, and on the 16-bit form merges the write-back into that
/// placeholder and zeroes the upper bits of RAX. The live-in set is completed by
/// `implicit_operand_completion` in `lower/mod.rs`, which is the actual fix;
/// naming the accumulator here is what keeps the two in step.
pub(super) fn lower_cmpxchg(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: &mut Value,
    mem: &mut MemEnv,
) -> Result<(), LowerError> {
    let bits = op_width_bits(instr, 0)?;
    let dst_raw = read_op_mem(bcx, instr, 0, gpr, *rflags, mem)?;
    let dst_val = mask_width(bcx, dst_raw, bits);
    // High-byte sources must contribute bits 8..15 (store_value_from_gpr),
    // then narrow to the compare/store width like the memory operand.
    let src_raw = store_value_from_gpr(bcx, instr.op_register(1), gpr)?;
    let src_val = mask_width(bcx, src_raw, bits);
    // The accumulator, at the operand's width: AX/EAX/RAX all live in the RAX
    // slot, so `read_gpr` normalises the width-to-register mapping here.
    let acc_reg = accumulator_register(bits)?;
    let acc_val = mask_width(bcx, read_gpr(gpr, acc_reg)?, bits);

    // Compare dst with acc: ZF = (dst == acc)
    let eq = bcx.ins().icmp(IntCC::Equal, dst_val, acc_val);

    // Compute result: if equal, new_dst = src, else accumulator = dst
    let new_dst = bcx.ins().select(eq, src_val, dst_val);

    // Write to dst
    write_op_mem(bcx, instr, 0, gpr, dirty, *rflags, mem, new_dst, bits)?;

    // Write the accumulator when not equal. The write goes through the
    // *narrow* accumulator register, not a hardcoded RAX: `CMPXCHG r/m16, r16`
    // writes only AX and must leave bits 16..63 of RAX alone, and `write_gpr`
    // performs exactly that merge for a 16-bit target (while zero-extending the
    // upper half on the 32-bit form, as x86 requires). `old_acc` is the full
    // 64-bit slot value so the equal branch can put every bit back untouched.
    let old_acc = read_gpr(gpr, acc_reg)?;
    let ext_dst = sext_to_i64(bcx, dst_val, bits);
    let new_acc = bcx.ins().select(eq, old_acc, ext_dst);
    write_gpr(bcx, gpr, dirty, acc_reg, new_acc)?;

    // Set the flags of `CMP acc, dst` — the whole arithmetic set, not just ZF.
    // x86 leaves CF/OF/SF/AF/PF *undefined* after CMPXCHG, but the interpreter
    // (`exec_cmpxchg`) computes them as a full `set_sub_flags(acc, dest, ..)`, and
    // a JIT block that disagrees with iced about guest flags is a wrong-code bug
    // with no architectural excuse: real code does read RFLAGS after a CAS.
    // `flags_sub(old, dst=acc, src=dest, ..)` is the same shape `lower_cmp` uses
    // for `CMP`, and it clears only CF/ZF/SF/PF/OF/AF, so the other RFLAGS bits
    // ride through untouched on both backends.
    let res_raw = bcx.ins().isub(acc_val, dst_val);
    let res = mask_width(bcx, res_raw, bits);
    *rflags = flags_sub(bcx, *rflags, acc_val, dst_val, res, bits);
    Ok(())
}

/// Lower `CMPXCHG16B m128`: compare `RDX:RAX` with the operand, store `RCX:RBX` on
/// a match, otherwise load the operand into `RDX:RAX`.
///
/// Only `ZF` changes — unlike `CMPXCHG r/m, r` there is no `CMP`-shaped flag
/// word, and `exec::cas128` does the same, so the two backends agree on every
/// RFLAGS bit. The four registers are implicit operands; `opclass` marks them
/// live-in, or a block whose only user is this instruction would compare against
/// the `iconst 0` placeholder (the failure `lower_cmpxchg` documents).
///
/// The helper may fault (unmapped, read-only, misaligned), so the fault check
/// sits *before* any register write: a faulting instruction does not retire.
pub(super) fn lower_cmpxchg16b(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: &mut Value,
    mem: &mut MemEnv,
) -> Result<(), LowerError> {
    if instr.op0_kind() != OpKind::Memory {
        return Err(LowerError::form("cmpxchg16b_operand"));
    }
    let addr = effective_addr(bcx, instr, gpr, mem)?;
    let rax = read_gpr(gpr, Register::RAX)?;
    let rdx = read_gpr(gpr, Register::RDX)?;
    let rbx = read_gpr(gpr, Register::RBX)?;
    let rcx = read_gpr(gpr, Register::RCX)?;
    let cref = mem
        .cas128_ref
        .ok_or_else(|| LowerError::verifier("internal: cas128 helper not declared"))?;
    let ip = iconst_u64(bcx, instr.ip());
    let call = bcx
        .ins()
        .call(cref, &[mem.ctx_ptr, addr, rax, rdx, rbx, rcx, ip]);
    let old_lo = bcx.inst_results(call)[0];
    let old_hi = bcx.inst_results(call)[1];
    super::emit::check_fault_after_ucrt(bcx, mem, gpr, *rflags);

    let lo_eq = bcx.ins().icmp(IntCC::Equal, old_lo, rax);
    let hi_eq = bcx.ins().icmp(IntCC::Equal, old_hi, rdx);
    let eq = bcx.ins().band(lo_eq, hi_eq);
    // A match leaves RAX/RDX alone; a mismatch loads the observed operand.
    let new_rax = bcx.ins().select(eq, rax, old_lo);
    let new_rdx = bcx.ins().select(eq, rdx, old_hi);
    write_gpr(bcx, gpr, dirty, Register::RAX, new_rax)?;
    write_gpr(bcx, gpr, dirty, Register::RDX, new_rdx)?;
    let zf = select_flag(bcx, eq, Rflags::ZF);
    *rflags = replace_flag(bcx, *rflags, Rflags::ZF, zf);
    Ok(())
}

/// Lower Bsr/Bsf (bit scan reverse/forward): scan src for the most
/// significant (`reverse`) / least significant set bit.
/// If src == 0: ZF=1, dst undefined (written 0).
/// If src != 0: ZF=0, dst = index of the scanned set bit.
pub(super) fn lower_bit_scan(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: &mut Value,
    mem: &mut MemEnv,
    reverse: bool,
) -> Result<(), LowerError> {
    let bits = op_width_bits(instr, 1)?;
    let src_raw = read_op_mem(bcx, instr, 1, gpr, *rflags, mem)?;
    let src_val = mask_width(bcx, src_raw, bits);

    let src_ext = if bits < 64 {
        if bits <= 32 {
            let reduced = bcx.ins().ireduce(types::I32, src_val);
            bcx.ins().uextend(types::I64, reduced)
        } else {
            src_val
        }
    } else {
        src_val
    };

    // Bsr: msb = 63 − clz(zext(val)); Bsf: lsb = ctz(zext(val)). Both are
    // width-independent — a 32-bit operand's zero-extended top half is counted
    // by clz and cancels, and ctz ignores it.
    let idx = if reverse {
        let clz = bcx.ins().clz(src_ext);
        let sixty_three = iconst_u64(bcx, 63);
        bcx.ins().isub(sixty_three, clz)
    } else {
        bcx.ins().ctz(src_ext)
    };

    // ZF = (src == 0)
    let zero_c = iconst_u64(bcx, 0);
    let is_zero = bcx.ins().icmp(IntCC::Equal, src_ext, zero_c);

    // Result: if zero, undefined (write 0); else write the scan index.
    let result = bcx.ins().select(is_zero, zero_c, idx);
    write_gpr(bcx, gpr, dirty, instr.op_register(0), result)?;

    // Set ZF flag
    let zf_on = select_flag(bcx, is_zero, Rflags::ZF);
    *rflags = replace_flag(bcx, *rflags, Rflags::ZF, zf_on);
    Ok(())
}

/// Lower Bsr (bit scan reverse).
pub(super) fn lower_bsr(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: &mut Value,
    mem: &mut MemEnv,
) -> Result<(), LowerError> {
    lower_bit_scan(bcx, instr, gpr, dirty, rflags, mem, true)
}

/// Lower Bsf (bit scan forward).
pub(super) fn lower_bsf(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: &mut Value,
    mem: &mut MemEnv,
) -> Result<(), LowerError> {
    lower_bit_scan(bcx, instr, gpr, dirty, rflags, mem, false)
}

/// Lower Lzcnt (count leading zeros): `dst` = number of leading zero bits in
/// `src`; a zero `src` yields the operand width (32/64) — the defined
/// difference from Bsr. CF = (src == 0); ZF = (result == 0); other flags
/// undefined (left as-is).
pub(super) fn lower_lzcnt(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: &mut Value,
    mem: &mut MemEnv,
) -> Result<(), LowerError> {
    let bits = op_width_bits(instr, 1)?;
    let src_raw = read_op_mem(bcx, instr, 1, gpr, *rflags, mem)?;
    let src_val = mask_width(bcx, src_raw, bits);

    // Cranelift clz is defined for zero input (returns the input width), which
    // matches Lzcnt exactly when the operand width is preserved: 32-bit
    // operands must yield 32 for src == 0, so clz on the reduced I32 value.
    let result = if bits <= 32 {
        let reduced = bcx.ins().ireduce(types::I32, src_val);
        let c = bcx.ins().clz(reduced);
        bcx.ins().uextend(types::I64, c)
    } else {
        bcx.ins().clz(src_val)
    };
    write_gpr(bcx, gpr, dirty, instr.op_register(0), result)?;

    // CF = (src == 0); ZF = (result == 0).
    let zero_c = iconst_u64(bcx, 0);
    let is_zero = bcx.ins().icmp(IntCC::Equal, src_val, zero_c);
    let cf_on = select_flag(bcx, is_zero, Rflags::CF);
    *rflags = replace_flag(bcx, *rflags, Rflags::CF, cf_on);
    let result_zero = bcx.ins().icmp(IntCC::Equal, result, zero_c);
    let zf_on = select_flag(bcx, result_zero, Rflags::ZF);
    *rflags = replace_flag(bcx, *rflags, Rflags::ZF, zf_on);
    Ok(())
}

pub(super) fn lower_xchg(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: Value,
    mem: &mut MemEnv,
) -> Result<(), LowerError> {
    let k0 = instr.op0_kind();
    let k1 = instr.op1_kind();
    match (k0, k1) {
        (OpKind::Register, OpKind::Register) => {
            let r0 = instr.op_register(0);
            let r1 = instr.op_register(1);
            let v0 = read_gpr(gpr, r0)?;
            let v1 = read_gpr(gpr, r1)?;
            write_gpr(bcx, gpr, dirty, r0, v1)?;
            write_gpr(bcx, gpr, dirty, r1, v0)
        }
        (OpKind::Register, OpKind::Memory) | (OpKind::Memory, OpKind::Register) => {
            let reg = if k0 == OpKind::Register {
                instr.op_register(0)
            } else {
                instr.op_register(1)
            };
            let bits = reg_size_bits(reg);
            let width = match bits {
                8 => 1_u32,
                16 => 2,
                32 => 4,
                64 => 8,
                _ => return Err(LowerError::form("xchg_width")),
            };
            let addr = effective_addr(bcx, instr, gpr, mem)?;
            let mem_v = call_load(bcx, mem, gpr, rflags, addr, width, instr.ip())?;
            let reg_v = store_value_from_gpr(bcx, reg, gpr)?;
            write_gpr(bcx, gpr, dirty, reg, mem_v)?;
            call_store(bcx, mem, gpr, rflags, addr, width, reg_v, instr.ip())
        }
        _ => Err(LowerError::form("xchg_form")),
    }
}

// The wide signature is a load-bearing JIT lowering helper carrying the whole lowering env.
#[allow(clippy::too_many_arguments)]
pub(super) fn write_op_mem(
    bcx: &mut FunctionBuilder<'_>,
    instr: &Instruction,
    op: u32,
    gpr: &mut [Value; 16],
    dirty: &mut [bool; 16],
    rflags: Value,
    mem: &mut MemEnv,
    val: Value,
    bits: u32,
) -> Result<(), LowerError> {
    match instr.op_kind(op) {
        OpKind::Register => write_gpr(bcx, gpr, dirty, instr.op_register(op), val),
        OpKind::Memory => {
            let addr = effective_addr(bcx, instr, gpr, mem)?;
            let width = match bits {
                8 => 1_u32,
                16 => 2,
                32 => 4,
                64 => 8,
                _ => return Err(LowerError::form("store_width")),
            };
            call_store(bcx, mem, gpr, rflags, addr, width, val, instr.ip())
        }
        _ => Err(LowerError::form("store_form")),
    }
}

#[cfg(test)]
mod div64_tests {
    use super::wie_div64;

    /// The helper returns one half per call: a packed `(r << 64) | q` cannot
    /// fit a `u64` and used to come back as `r | q`.
    #[test]
    fn div64_returns_quotient_and_remainder_separately() {
        // Unsigned: 100 / 7 = 14 r 2.
        assert_eq!(wie_div64(0, 0, 100, 7), 14);
        assert_eq!(wie_div64(2, 0, 100, 7), 2);
        // Signed, the SDL_GetTicks64 shape: (cqo; idiv) of a positive dividend.
        let now_minus_start: u64 = 1_234_567;
        let n = now_minus_start * 1000;
        assert_eq!(wie_div64(1, 0, n, 10_000_000), n / 10_000_000);
        assert_eq!(wie_div64(3, 0, n, 10_000_000), n % 10_000_000);
        // Signed negative dividend: -7 / 2 = -3 r -1 (truncating), RDX = all ones.
        let neg = (-7_i64) as u64;
        assert_eq!(wie_div64(1, u64::MAX, neg, 2), (-3_i64) as u64);
        assert_eq!(wie_div64(3, u64::MAX, neg, 2), (-1_i64) as u64);
        // 128-bit unsigned dividend: (1 << 64) / 3 = 0x5555.. r 1.
        assert_eq!(wie_div64(0, 1, 0, 3), 0x5555_5555_5555_5555);
        assert_eq!(wie_div64(2, 1, 0, 3), 1);
        // Zero divisor and INT_MIN / -1 are benign zeros, as before.
        assert_eq!(wie_div64(0, 0, 5, 0), 0);
        assert_eq!(wie_div64(1, 1 << 63, 0, u64::MAX), 0);
    }
}
