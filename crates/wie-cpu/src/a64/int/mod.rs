//! Integer instructions: operands, addressing, moves and arithmetic.

use iced_x86::{Instruction, Register};

use super::asm::Size;
use super::translate::{TranslateError, unsupported};

mod arith;
mod bits;
mod mov;
mod operand;
mod shift;
mod string;

pub(crate) use mov::stack_move;

pub(super) fn is_high_byte(reg: Register) -> bool {
    matches!(
        reg,
        Register::AH | Register::CH | Register::DH | Register::BH
    )
}

/// Host register for a 32- or 64-bit guest register, and whether it is 64-bit.
pub(super) fn gpr(instr: &Instruction, reg: Register) -> Result<(u32, bool), TranslateError> {
    if reg.is_gpr64() || reg.is_gpr32() {
        Ok((reg.full_register().number() as u32, reg.is_gpr64()))
    } else {
        Err(unsupported(instr))
    }
}

pub(super) fn access_size(instr: &Instruction) -> Result<Size, TranslateError> {
    match instr.memory_size().size() {
        1 => Ok(Size::B),
        2 => Ok(Size::H),
        4 => Ok(Size::W),
        8 => Ok(Size::X),
        _ => Err(unsupported(instr)),
    }
}

/// The memory operand of `instr`, as base, index, shift and displacement.
pub(super) struct Address {
    pub(super) base: Option<u32>,
    pub(super) index: Option<(u32, u32)>,
    pub(super) disp: i64,
    /// An `fs:`/`gs:` prefix: the effective address is relative to the guest's
    /// segment base, which only the engine knows.
    pub(super) segment: bool,
}

pub(super) fn address(instr: &Instruction) -> Result<Address, TranslateError> {
    operand(instr, false)
}

/// [`address`], also taking 32-bit base and index registers when `narrow`: the
/// caller then has to truncate the sum.
pub(super) fn operand(instr: &Instruction, narrow: bool) -> Result<Address, TranslateError> {
    // The interpreter folds FS and GS onto the same base, because Windows x64
    // keeps the TEB at GS and nothing in these guests uses FS for anything
    // else.
    let segment = matches!(instr.segment_prefix(), Register::FS | Register::GS);
    let wide = |reg: Register| -> Result<u32, TranslateError> {
        match gpr(instr, reg)? {
            (n, wide) if wide || narrow => Ok(n),
            _ => Err(unsupported(instr)),
        }
    };
    let base = match instr.memory_base() {
        // iced folds the next instruction pointer into the displacement.
        Register::None | Register::RIP => None,
        reg => Some(wide(reg)?),
    };
    let index = match instr.memory_index() {
        Register::None => None,
        reg => Some((wide(reg)?, instr.memory_index_scale().trailing_zeros())),
    };
    Ok(Address {
        base,
        index,
        disp: instr.memory_displacement64() as i64,
        segment,
    })
}
