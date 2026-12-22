//! Forms compilers rarely emit: `enter`, `xlatb`, `movbe`, the 16-bit
//! `pushf`/`popf`, packed BCD, and the instructions that save and restore the
//! whole floating-point state.
//!
//! The model has no x87 tags, instruction pointers or stack index to save, so
//! those fields are written as constants and ignored when read back.

use iced_x86::{Instruction, Mnemonic, Register};

use super::x87::{f64_to_f80, f80_to_f64, round_by_control};
use super::{
    StepExecError, effective_address, pop_n, push_n, read_mem_value, read_op, write_mem_value,
    write_op,
};
use crate::mem::GuestMemory;
use crate::regs::{RegFile, Rflags};

/// `XCR0`: x87, SSE and AVX state.
const X87: u64 = 1;
const SSE: u64 = 2;
const AVX: u64 = 4;
/// Offsets in the `fxsave` image and what `xsave` puts behind it.
const MXCSR_AT: u64 = 24;
const MXCSR_MASK: u64 = 0xffff;
const ST_AT: u64 = 32;
const XMM_AT: u64 = 160;
const XSTATE_BV_AT: u64 = 512;
const YMM_AT: u64 = 576;
/// The status word without its stack index, which the model does not have.
const SW_MASK: u64 = 0xc7ff;
/// The packed BCD a value that does not fit is stored as.
const BCD_INDEFINITE: (u64, u64) = (0xc000_0000_0000_0000, 0xffff);

pub(super) fn try_exec(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Option<Result<(), StepExecError>> {
    use Mnemonic as M;
    Some(match instr.mnemonic() {
        M::Enter => exec_enter(mem, regs, instr),
        M::Xlatb => exec_xlatb(mem, regs, instr),
        M::Movbe => exec_movbe(mem, regs, instr),
        M::Movnti => read_op(mem, regs, instr, 1).and_then(|v| write_op(mem, regs, instr, 0, v)),
        // Cache maintenance: nothing to see from inside the process.
        M::Clflush | M::Clflushopt | M::Clwb | M::Prefetch => Ok(()),
        M::Pushf => push_n(mem, regs, u64::from(regs.rflags) & 0xffff, 2),
        M::Popf => pop_n(mem, regs, 2).map(|v| {
            regs.rflags = Rflags::from(
                (u64::from(regs.rflags) & !0xffff)
                    | (v & !u64::from(Rflags::ALWAYS1))
                    | u64::from(Rflags::ALWAYS1),
            );
        }),
        M::Fbld => exec_fbld(mem, regs, instr),
        M::Fbstp => exec_fbstp(mem, regs, instr),
        M::Fnstenv | M::Fstenv => effective_address(regs, instr)
            .and_then(|at| store_environment(mem, regs, at))
            // Storing the environment also masks every exception.
            .map(|()| regs.x87_cw |= 0x3f),
        M::Fldenv => effective_address(regs, instr).and_then(|at| load_environment(mem, regs, at)),
        M::Fnsave | M::Fsave => exec_fnsave(mem, regs, instr),
        M::Frstor => exec_frstor(mem, regs, instr),
        M::Fxsave | M::Fxsave64 => {
            effective_address(regs, instr).and_then(|at| store_state(mem, regs, at, X87 | SSE))
        }
        M::Fxrstor | M::Fxrstor64 => effective_address(regs, instr)
            .and_then(|at| load_state(mem, regs, at, X87 | SSE, X87 | SSE)),
        M::Xsave | M::Xsave64 | M::Xsaveopt | M::Xsaveopt64 => exec_xsave(mem, regs, instr),
        M::Xrstor | M::Xrstor64 => exec_xrstor(mem, regs, instr),
        _ => return None,
    })
}

fn exec_enter(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let level = instr.immediate8_2nd() & 31;
    push_n(mem, regs, regs.rbp(), 8)?;
    let frame = regs.rsp();
    // Copy the enclosing frames' pointers, then add this one.
    for i in 1..u64::from(level) {
        let link = read_mem_value(mem, regs.rbp().wrapping_sub(8 * i), 8)?;
        push_n(mem, regs, link, 8)?;
    }
    if level > 0 {
        push_n(mem, regs, frame, 8)?;
    }
    regs.set_rbp(frame);
    regs.set_rsp(regs.rsp().wrapping_sub(u64::from(instr.immediate16())));
    Ok(())
}

fn exec_xlatb(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    // iced spells the operand `[rbx+al]`, which is exactly the address.
    let mut at = regs
        .read_reg(instr.memory_base())?
        .wrapping_add(regs.rax() & 0xff);
    if instr.memory_base().is_gpr32() {
        at &= u64::from(u32::MAX);
    }
    if matches!(instr.segment_prefix(), Register::FS | Register::GS) {
        at = at.wrapping_add(regs.gs_base());
    }
    let value = read_mem_value(mem, at, 1)?;
    regs.write_reg(Register::AL, value)?;
    Ok(())
}

fn exec_movbe(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let bits = instr.memory_size().size() as u32 * 8;
    let value = read_op(mem, regs, instr, 1)?;
    write_op(mem, regs, instr, 0, value.swap_bytes() >> (64 - bits))
}

fn exec_fbld(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let at = effective_address(regs, instr)?;
    let mut digits = read_mem_value(mem, at, 8)?;
    let top = read_mem_value(mem, at.wrapping_add(8), 2)?;
    let mut value = 0_u64;
    for byte in [top as u8].into_iter().chain(
        std::iter::from_fn(|| {
            let byte = (digits >> 56) as u8;
            digits <<= 8;
            Some(byte)
        })
        .take(8),
    ) {
        value = value
            .wrapping_mul(100)
            .wrapping_add(u64::from(byte >> 4) * 10 + u64::from(byte & 15));
    }
    let magnitude = value as f64;
    regs.x87_push(if top & 0x8000 == 0 {
        magnitude
    } else {
        -magnitude
    });
    Ok(())
}

fn exec_fbstp(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let at = effective_address(regs, instr)?;
    let value = round_by_control(regs, regs.x87_st(0));
    let (low, top) = if value.abs() < 1e18 {
        let mut rest = value.abs() as u64;
        let mut packed = 0_u128;
        for digit in 0..18 {
            packed |= u128::from(rest % 10) << (4 * digit);
            rest /= 10;
        }
        let sign = u64::from(value.is_sign_negative()) << 15;
        (packed as u64, (packed >> 64) as u64 | sign)
    } else {
        BCD_INDEFINITE
    };
    write_mem_value(mem, at, low, 8)?;
    write_mem_value(mem, at.wrapping_add(8), top, 2)?;
    regs.x87_pop();
    Ok(())
}

/// The 28-byte environment. The upper half of each control word is reserved
/// and reads as ones.
fn store_environment(mem: &GuestMemory, regs: &RegFile, at: u64) -> Result<(), StepExecError> {
    let words = [
        0xffff_0000 | u64::from(regs.x87_cw),
        0xffff_0000 | u64::from(regs.x87_sw),
        0xffff_ffff,
        0,
        0,
        0,
        0xffff_0000,
    ];
    for (i, word) in (0_u64..).zip(words) {
        write_mem_value(mem, at.wrapping_add(4 * i), word, 4)?;
    }
    Ok(())
}

fn load_environment(mem: &GuestMemory, regs: &mut RegFile, at: u64) -> Result<(), StepExecError> {
    let control = read_mem_value(mem, at, 2)?;
    let status = read_mem_value(mem, at.wrapping_add(4), 2)?;
    regs.x87_cw = control as u16;
    regs.x87_sw = (status & SW_MASK) as u16;
    Ok(())
}

fn exec_fnsave(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let at = effective_address(regs, instr)?;
    store_environment(mem, regs, at)?;
    store_stack(mem, regs, at.wrapping_add(28), 10)?;
    regs.x87_reset();
    Ok(())
}

fn exec_frstor(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let at = effective_address(regs, instr)?;
    load_environment(mem, regs, at)?;
    load_stack(mem, regs, at.wrapping_add(28), 10)
}

fn store_stack(
    mem: &GuestMemory,
    regs: &RegFile,
    at: u64,
    stride: u64,
) -> Result<(), StepExecError> {
    for i in 0..8_u8 {
        let to = at.wrapping_add(stride * u64::from(i));
        let (significand, top) = f64_to_f80(regs.x87_st(i));
        write_mem_value(mem, to, significand, 8)?;
        write_mem_value(mem, to.wrapping_add(8), u64::from(top), 2)?;
    }
    Ok(())
}

fn load_stack(
    mem: &GuestMemory,
    regs: &mut RegFile,
    at: u64,
    stride: u64,
) -> Result<(), StepExecError> {
    for i in 0..8_u8 {
        let from = at.wrapping_add(stride * u64::from(i));
        let significand = read_mem_value(mem, from, 8)?;
        let top = read_mem_value(mem, from.wrapping_add(8), 2)?;
        regs.x87_set_st(i, f80_to_f64(significand, top as u16));
    }
    Ok(())
}

fn store_vector(mem: &GuestMemory, at: u64, value: u128) -> Result<(), StepExecError> {
    write_mem_value(mem, at, value as u64, 8)?;
    write_mem_value(mem, at.wrapping_add(8), (value >> 64) as u64, 8)
}

fn load_vector(mem: &GuestMemory, at: u64) -> Result<u128, StepExecError> {
    let low = read_mem_value(mem, at, 8)?;
    let high = read_mem_value(mem, at.wrapping_add(8), 8)?;
    Ok(u128::from(low) | u128::from(high) << 64)
}

/// The parts of the state `parts` names, in the `fxsave`/`xsave` layout.
fn store_state(
    mem: &GuestMemory,
    regs: &RegFile,
    at: u64,
    parts: u64,
) -> Result<(), StepExecError> {
    if parts & X87 != 0 {
        // Control, status, the abridged tags (all in use), opcode 0; then the
        // two pointers.
        let words = u64::from(regs.x87_cw) | u64::from(regs.x87_sw) << 16 | 0xff << 32;
        write_mem_value(mem, at, words, 8)?;
        write_mem_value(mem, at.wrapping_add(8), 0, 8)?;
        write_mem_value(mem, at.wrapping_add(16), 0, 8)?;
        store_stack(mem, regs, at.wrapping_add(ST_AT), 16)?;
    }
    if parts & (SSE | AVX) != 0 {
        let word = u64::from(regs.mxcsr()) | MXCSR_MASK << 32;
        write_mem_value(mem, at.wrapping_add(MXCSR_AT), word, 8)?;
    }
    for i in 0..16_usize {
        let offset = 16 * i as u64;
        if parts & SSE != 0 {
            store_vector(mem, at.wrapping_add(XMM_AT + offset), regs.xmm_at(i))?;
        }
        if parts & AVX != 0 {
            store_vector(mem, at.wrapping_add(YMM_AT + offset), regs.ymm_hi_at(i))?;
        }
    }
    Ok(())
}

/// Load the parts `parts` names; one the image does not hold (`present`) is
/// reset instead.
fn load_state(
    mem: &GuestMemory,
    regs: &mut RegFile,
    at: u64,
    parts: u64,
    present: u64,
) -> Result<(), StepExecError> {
    if parts & present & X87 != 0 {
        let words = read_mem_value(mem, at, 4)?;
        load_stack(mem, regs, at.wrapping_add(ST_AT), 16)?;
        regs.x87_cw = words as u16;
        regs.x87_sw = ((words >> 16) & SW_MASK) as u16;
    } else if parts & X87 != 0 {
        regs.x87_reset();
        regs.x87 = [0.0; 8];
    }
    if parts & (SSE | AVX) != 0 {
        let word = read_mem_value(mem, at.wrapping_add(MXCSR_AT), 4)?;
        regs.set_mxcsr(word as u32);
    }
    for i in 0..16_usize {
        let offset = 16 * i as u64;
        if parts & SSE != 0 {
            let value = if present & SSE != 0 {
                load_vector(mem, at.wrapping_add(XMM_AT + offset))?
            } else {
                0
            };
            regs.set_xmm_at(i, value);
        }
        if parts & AVX != 0 {
            let value = if present & AVX != 0 {
                load_vector(mem, at.wrapping_add(YMM_AT + offset))?
            } else {
                0
            };
            regs.set_ymm_hi_at(i, value);
        }
    }
    Ok(())
}

fn exec_xsave(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let at = effective_address(regs, instr)?;
    let parts = regs.rax() & (X87 | SSE | AVX);
    store_state(mem, regs, at, parts)?;
    let header = at.wrapping_add(XSTATE_BV_AT);
    let present = read_mem_value(mem, header, 8)?;
    write_mem_value(mem, header, present | parts, 8)
}

fn exec_xrstor(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<(), StepExecError> {
    let at = effective_address(regs, instr)?;
    let parts = regs.rax() & (X87 | SSE | AVX);
    let present = read_mem_value(mem, at.wrapping_add(XSTATE_BV_AT), 8)?;
    load_state(mem, regs, at, parts, present)
}
