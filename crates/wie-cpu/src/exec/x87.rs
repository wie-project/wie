//! Wave 4 x87 subset: the integer/float scalar stack ops games and CRTs
//! actually use (`fld/fstp/fadd/fmul/fsub/fdiv/fcom/fild/fistp/...`).
//!
//! The stack model is the architectural one: eight f64 physical registers,
//! TOP indexes st(0); `push`/`pop` move TOP. Status-word condition codes
//! (C0/C2/C3) are set by compare forms and observed via `fnstsw`/`fstsw` —
//! the `fcom → fnstsw ax → sahf → jcc` idiom.

use iced_x86::{Instruction, OpKind, Register};

use super::{StepExecError, effective_address, read_mem_value, write_mem_value};
use crate::mem::GuestMemory;
use crate::regs::{RegFile, Rflags, X87_C0, X87_C1, X87_C2, X87_C3};
use crate::x87_math;

impl RegFile {
    /// Read st(i) (TOP-relative).
    #[must_use]
    pub(crate) fn x87_st(&self, i: u8) -> f64 {
        self.x87[usize::from((self.x87_top.wrapping_add(i)) & 0x07)]
    }

    /// Write st(i) (TOP-relative).
    pub(crate) fn x87_set_st(&mut self, i: u8, value: f64) {
        self.x87[usize::from((self.x87_top.wrapping_add(i)) & 0x07)] = value;
    }

    /// Push a value onto the x87 stack (becomes the new st(0)).
    pub(crate) fn x87_push(&mut self, value: f64) {
        self.x87_top = self.x87_top.wrapping_sub(1) & 0x07;
        self.x87_set_st(0, value);
    }

    /// `fninit`, but for the registers, which it only marks empty.
    pub(crate) fn x87_reset(&mut self) {
        self.x87_cw = 0x037F;
        self.x87_sw = 0;
    }

    /// Pop st(0) off the x87 stack.
    pub(crate) fn x87_pop(&mut self) -> f64 {
        let value = self.x87_st(0);
        self.x87_top = self.x87_top.wrapping_add(1) & 0x07;
        value
    }
}

/// `fsin`/`fcos`: the new `st(0)`, and `C2` for an operand out of range. False
/// in that case, when `st(0)` is as it was.
fn circular(regs: &mut RegFile, program: &x87_math::Program) -> bool {
    let [value, c2] = program.eval([regs.x87_st(0), 0.0]);
    regs.x87_set_st(0, f64::from_bits(value));
    regs.x87_sw &= !X87_C2;
    if c2 != 0 {
        regs.x87_sw |= X87_C2;
    }
    c2 == 0
}

/// `value * 2^exponent` for an integral `exponent`. In steps that are each a
/// representable power of two (musl's `scalbn`), since `2^-1074` computed on
/// its own comes out zero. The a64 translator does the same.
fn scale_by_power_of_two(value: f64, mut exponent: f64) -> f64 {
    if !exponent.is_finite() {
        let factor = if exponent == f64::NEG_INFINITY {
            0.0
        } else {
            exponent
        };
        let scaled = value * factor;
        // `0 * inf` makes x86's default NaN, sign bit set; the host's is not.
        return if scaled.is_nan() && !value.is_nan() && !exponent.is_nan() {
            -f64::NAN
        } else {
            scaled
        };
    }
    let mut scaled = value;
    for _ in 0..3 {
        let step = exponent.clamp(-969.0, 969.0);
        exponent -= step;
        scaled *= f64::from_bits(((step as i64 + 1023) as u64) << 52);
    }
    scaled
}

const TWO_POW_54: f64 = 18_014_398_509_481_984.0;

/// `fprem`/`fprem1`: the exact remainder of `a / b`, and the quotient's low
/// bits. The hardware may stop early and ask to be run again (`C2`); this always
/// finishes, which a guest's loop accepts.
fn remainder(a: f64, b: f64, nearest: bool) -> (f64, u64) {
    if a.is_nan() || b.is_nan() {
        return (if a.is_nan() { a + a } else { b + b }, 0);
    }
    if a.is_infinite() || b == 0.0 {
        // x86's default NaN has the sign bit set; the ARM host's does not.
        return (-f64::NAN, 0);
    }
    if a == 0.0 || b.is_infinite() {
        return (a, 0);
    }
    let split = |x: f64| {
        let field = (x.to_bits() >> 52) & 0x7ff;
        let fraction = x.to_bits() & ((1 << 52) - 1);
        if field == 0 {
            (1_i64, fraction)
        } else {
            (field as i64, fraction | 1 << 52)
        }
    };
    let ((mut ea, mut rest), (eb, divisor)) = (split(a), split(b));
    if ea < eb {
        // Half of `b` can still be nearer than zero is.
        if !nearest || ea < eb - 1 {
            return (a, 0);
        }
        let twice = divisor << 1;
        return if rest << 1 > twice {
            (-(b.abs() - a.abs()).copysign(a), 1)
        } else {
            (a, 0)
        };
    }
    let mut quotient = rest / divisor;
    rest %= divisor;
    while ea > eb {
        rest <<= 1;
        quotient = quotient << 1 | u64::from(rest >= divisor);
        rest %= divisor;
        ea -= 1;
    }
    let mut negative = a.is_sign_negative();
    if nearest && 2 * rest + (quotient & 1) > divisor {
        rest = divisor - rest;
        quotient += 1;
        negative = !negative;
    }
    // Exact: `rest` has no more bits than `b`'s significand.
    let field = eb as u64;
    let unit = f64::from_bits(if field > 52 {
        (field - 52) << 52
    } else {
        1 << (field - 1)
    });
    let value = rest as f64 * unit;
    (if negative { -value } else { value }, quotient)
}

/// The x87 `mem` operand's byte width (0 when the operand is not memory).
fn mem_width(instr: &Instruction) -> usize {
    if instr.op_kind(0) != OpKind::Memory {
        return 0;
    }
    instr.memory_size().size()
}

/// A double in x86's 80-bit format: a 64-bit significand with an explicit
/// integer bit, and sign over a 15-bit exponent biased by 16383.
pub(super) fn f64_to_f80(value: f64) -> (u64, u16) {
    let bits = value.to_bits();
    let sign = ((bits >> 48) as u16) & 0x8000;
    let exponent = ((bits >> 52) & 0x7ff) as u16;
    let fraction = bits & 0x000f_ffff_ffff_ffff;
    let (significand, exponent) = match exponent {
        0x7ff => ((1 << 63) | (fraction << 11), 0x7fff),
        0 if fraction == 0 => (0, 0),
        // A double denormal is a normal 80-bit number.
        0 => {
            let shift = fraction.leading_zeros();
            (fraction << shift, 15372_u16.wrapping_sub(shift as u16))
        }
        e => ((1 << 63) | (fraction << 11), e.wrapping_add(15360)),
    };
    (significand, sign | exponent)
}

/// The nearest double, ties to even.
pub(super) fn f80_to_f64(significand: u64, sign_exponent: u16) -> f64 {
    let sign = u64::from(sign_exponent & 0x8000) << 48;
    let exponent = i64::from(sign_exponent & 0x7fff);
    if exponent == 0x7fff {
        let payload = significand << 1;
        let bits = if payload == 0 {
            0x7ff0_0000_0000_0000
        } else {
            0x7ff8_0000_0000_0000 | (payload >> 12)
        };
        return f64::from_bits(sign | bits);
    }
    if significand == 0 {
        return f64::from_bits(sign);
    }
    // Normalise, then rebias: 16383 - 1023.
    let shift = significand.leading_zeros();
    let significand = significand << shift;
    let rebased = exponent - i64::from(shift) - 15360;
    if rebased >= 0x7ff {
        return f64::from_bits(sign | 0x7ff0_0000_0000_0000);
    }
    // How many of the low bits do not fit: 11, more for a denormal result.
    let dropped = if rebased >= 1 { 11 } else { 12 - rebased };
    if dropped > 64 {
        return f64::from_bits(sign);
    }
    let wide = u128::from(significand);
    let kept = (wide >> dropped) as u64;
    let rest = wide & ((1_u128 << dropped) - 1);
    let half = 1_u128 << (dropped - 1);
    let round_up = u64::from(rest > half || (rest == half && kept & 1 == 1));
    // For a normal result `kept` carries the integer bit, which adds the last
    // one to the exponent; a rounding carry goes up the same way.
    let base = if rebased >= 1 {
        ((rebased - 1) as u64) << 52
    } else {
        0
    };
    f64::from_bits(sign | (base + kept + round_up))
}

/// Read the memory operand as f64 (`fld`/`fadd m64` family).
fn read_mem_f64(
    mem: &GuestMemory,
    regs: &RegFile,
    instr: &Instruction,
) -> Result<f64, StepExecError> {
    let addr = effective_address(regs, instr)?;
    let width = mem_width(instr);
    if width == 10 {
        let significand = read_mem_value(mem, addr, 8)?;
        let top = read_mem_value(mem, addr.wrapping_add(8), 2)?;
        return Ok(f80_to_f64(significand, top as u16));
    }
    let raw = read_mem_value(mem, addr, width)?;
    Ok(match width {
        4 => f64::from(f32::from_bits(u32::try_from(raw).unwrap_or(0))),
        _ => f64::from_bits(raw),
    })
}

/// Write an f64 to the memory operand (`fst`/`fstp`), truncating m32 forms.
fn write_mem_f64(
    mem: &GuestMemory,
    regs: &RegFile,
    instr: &Instruction,
    value: f64,
) -> Result<(), StepExecError> {
    let addr = effective_address(regs, instr)?;
    let width = mem_width(instr);
    match width {
        10 => {
            let (significand, top) = f64_to_f80(value);
            write_mem_value(mem, addr, significand, 8)?;
            write_mem_value(mem, addr.wrapping_add(8), u64::from(top), 2)
        }
        4 => {
            let bits = u64::from((value as f32).to_bits());
            write_mem_value(mem, addr, bits, 4)
        }
        _ => write_mem_value(mem, addr, value.to_bits(), 8),
    }
}

/// Signed-integer mem operand (`fild`/`fiadd` family); width selects i16/i32/i64.
fn read_mem_int(
    mem: &GuestMemory,
    regs: &RegFile,
    instr: &Instruction,
) -> Result<i64, StepExecError> {
    let addr = effective_address(regs, instr)?;
    let width = mem_width(instr);
    let raw = read_mem_value(mem, addr, width)?;
    // Sign-extend: a conversion that refuses a "too large" bit pattern would
    // read every negative operand as zero.
    Ok(match width {
        2 => i64::from(raw as u16 as i16),
        4 => i64::from(raw as u32 as i32),
        _ => raw as i64,
    })
}

/// `value` rounded to an integer as the control word's `RC` field says.
pub(super) fn round_by_control(regs: &RegFile, value: f64) -> f64 {
    match (regs.x87_cw >> 10) & 3 {
        0 => value.round_ties_even(),
        1 => value.floor(),
        2 => value.ceil(),
        _ => value.trunc(),
    }
}

/// Store st(0) as a signed integer (`fist`/`fistp`).
fn write_mem_int(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    value: f64,
    pop: bool,
) -> Result<(), StepExecError> {
    let addr = effective_address(regs, instr)?;
    let width = mem_width(instr);
    // Rounded as the control word's `RC` field says (bits 10..11). Out of
    // range, and for a NaN, x86 stores the "integer indefinite": the most
    // negative value of the width.
    let rounded = round_by_control(regs, value);
    let size = match width {
        2 => 2,
        4 => 4,
        _ => 8,
    };
    let limit = 2.0_f64.powi(size as i32 * 8 - 1);
    let integer = if rounded >= -limit && rounded < limit {
        rounded as i64
    } else {
        i64::MIN >> (64 - size * 8)
    };
    let bits = integer as u64 & (u64::MAX >> (64 - size * 8));
    write_mem_value(mem, addr, bits, size)?;
    if pop {
        regs.x87_pop();
    }
    Ok(())
}

/// x87 arithmetic kinds (`fadd/fsub/fsubr/fmul/fdiv/fdivr` families).
#[derive(Clone, Copy)]
enum Arith {
    Add,
    Sub,
    Subr,
    Mul,
    Div,
    Divr,
}

fn apply_arith(kind: Arith, dst: f64, src: f64) -> f64 {
    match kind {
        Arith::Add => dst + src,
        Arith::Sub => dst - src,
        Arith::Subr => src - dst,
        Arith::Mul => dst * src,
        Arith::Div => dst / src,
        Arith::Divr => src / dst,
    }
}

/// Register-form x87 arithmetic: the DESTINATION is op0 (`st0` or `st(i)`),
/// the SOURCE the other; `pop` forms always write st(i) then pop st(0).
/// This encodes FSUB vs FSUBR vs FSUBP vs FSUBRP operand order exactly.
fn apply_reg(regs: &mut RegFile, instr: &Instruction, kind: Arith, pop: bool) {
    let i = sti_index(instr);
    let op0_is_st0 = instr.op0_register() == iced_x86::Register::ST0;
    let (dst_i, src_v, dst_v) = if op0_is_st0 {
        (0_u8, regs.x87_st(i), regs.x87_st(0))
    } else {
        (i, regs.x87_st(0), regs.x87_st(i))
    };
    let result = apply_arith(kind, dst_v, src_v);
    regs.x87_set_st(dst_i, result);
    if pop {
        regs.x87_pop();
    }
}

/// The st(i) register operand index an x87 register-form instruction names:
/// of its operands, the one that is not `st0`; `st0` when both are, and 1 when
/// it names none.
fn sti_index(instr: &Instruction) -> u8 {
    [instr.op0_register(), instr.op1_register()]
        .into_iter()
        .filter_map(|reg| {
            let n = (reg as u32).wrapping_sub(Register::ST0 as u32);
            u8::try_from(n).ok().filter(|&n| n < 8)
        })
        .max()
        .unwrap_or(1)
}

/// Compare st(0) against `other` and set C0/C2/C3 (`fcom` semantics).
fn compare_and_set_flags(regs: &mut RegFile, other: f64) {
    let a = regs.x87_st(0);
    let (c0, c2, c3) = if a < other {
        (true, false, false)
    } else if a > other {
        (false, false, false)
    } else if a == other {
        (false, false, true)
    } else {
        (true, true, true) // unordered (NaN)
    };
    let mut status_word = regs.x87_sw & !(X87_C0 | X87_C2 | X87_C3);
    if c0 {
        status_word |= X87_C0;
    }
    if c2 {
        status_word |= X87_C2;
    }
    if c3 {
        status_word |= X87_C3;
    }
    regs.x87_sw = status_word;
}

/// Shared mem/register/int-form arithmetic driver: mem forms write st(0)
/// (`st0 = st0 <op> m` with the R forms reversing to `m <op> st0`), register
/// forms route through [`apply_reg`].
fn exec_x87_arith(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
    kind: Arith,
) -> Result<bool, StepExecError> {
    use iced_x86::Mnemonic as M;
    let mnemonic = instr.mnemonic();
    let int_form = matches!(
        mnemonic,
        M::Fiadd | M::Fisub | M::Fisubr | M::Fimul | M::Fidiv | M::Fidivr
    );
    let pop = matches!(
        mnemonic,
        M::Faddp | M::Fsubp | M::Fsubrp | M::Fmulp | M::Fdivp | M::Fdivrp
    );
    if instr.op_kind(0) == OpKind::Memory {
        // Mem forms always target st(0); int forms read a signed integer.
        let operand = if int_form {
            read_mem_int(mem, regs, instr)? as f64
        } else {
            read_mem_f64(mem, regs, instr)?
        };
        let st0 = regs.x87_st(0);
        regs.x87_set_st(0, apply_arith(kind, st0, operand));
    } else {
        apply_reg(regs, instr, kind, pop);
    }
    Ok(true)
}

/// Execute an x87 instruction (`Ok(false)` = not handled — the caller's
/// catch-all decides, degrading rather than stopping).
pub(crate) fn exec_x87(
    mem: &GuestMemory,
    regs: &mut RegFile,
    instr: &Instruction,
) -> Result<bool, StepExecError> {
    use iced_x86::Mnemonic as M;
    let handled = match instr.mnemonic() {
        M::Fld => {
            if instr.op_kind(0) == OpKind::Memory {
                let value = read_mem_f64(mem, regs, instr)?;
                regs.x87_push(value);
            } else {
                let i = sti_index(instr);
                let value = regs.x87_st(i);
                regs.x87_push(value);
            }
            true
        }
        M::Fldpi => {
            regs.x87_push(std::f64::consts::PI);
            true
        }
        M::Fldl2e => {
            regs.x87_push(std::f64::consts::LOG2_E);
            true
        }
        M::Fldl2t => {
            regs.x87_push(std::f64::consts::LOG2_10);
            true
        }
        M::Fldlg2 => {
            regs.x87_push(std::f64::consts::LOG10_2);
            true
        }
        M::Fldln2 => {
            regs.x87_push(std::f64::consts::LN_2);
            true
        }
        M::Fxch => {
            let i = sti_index(instr);
            let (top, other) = (regs.x87_st(0), regs.x87_st(i));
            regs.x87_set_st(0, other);
            regs.x87_set_st(i, top);
            true
        }
        M::Frndint => {
            let value = round_by_control(regs, regs.x87_st(0));
            regs.x87_set_st(0, value);
            true
        }
        M::Fisttp => {
            // As `fistp`, truncating whatever the control word says.
            let value = regs.x87_st(0).trunc();
            write_mem_int(mem, regs, instr, value, true)?;
            true
        }
        M::Fcomi | M::Fcomip | M::Fucomi | M::Fucomip => {
            // The result goes to `ZF`/`PF`/`CF`, as `comisd` has it.
            let (a, b) = (regs.x87_st(0), regs.x87_st(sti_index(instr)));
            let unordered = a.is_nan() || b.is_nan();
            regs.set_flag(Rflags::ZF, unordered || a == b);
            regs.set_flag(Rflags::PF, unordered);
            regs.set_flag(Rflags::CF, unordered || a < b);
            for flag in [Rflags::OF, Rflags::SF, Rflags::AF] {
                regs.set_flag(flag, false);
            }
            if matches!(instr.mnemonic(), M::Fcomip | M::Fucomip) {
                regs.x87_pop();
            }
            true
        }
        M::Fldz => {
            regs.x87_push(0.0);
            true
        }
        M::Fld1 => {
            regs.x87_push(1.0);
            true
        }
        M::Fst | M::Fstp => {
            let pop = instr.mnemonic() == M::Fstp;
            if instr.op_kind(0) == OpKind::Memory {
                let value = regs.x87_st(0);
                write_mem_f64(mem, regs, instr, value)?;
                if pop {
                    regs.x87_pop();
                }
            } else {
                let value = regs.x87_st(0);
                let i = sti_index(instr);
                regs.x87_set_st(i, value);
                if pop {
                    regs.x87_pop();
                }
            }
            true
        }
        M::Fild => {
            let raw = read_mem_int(mem, regs, instr)?;
            regs.x87_push(raw as f64);
            true
        }
        M::Fist | M::Fistp => {
            let value = regs.x87_st(0);
            write_mem_int(mem, regs, instr, value, instr.mnemonic() == M::Fistp)?;
            true
        }
        M::Fadd | M::Faddp | M::Fiadd => exec_x87_arith(mem, regs, instr, Arith::Add)?,
        M::Fsub | M::Fsubp | M::Fsubr | M::Fsubrp | M::Fisub | M::Fisubr => {
            let kind = match instr.mnemonic() {
                M::Fsubr | M::Fsubrp | M::Fisubr | M::Fidivr => Arith::Subr,
                _ => Arith::Sub,
            };
            exec_x87_arith(mem, regs, instr, kind)?
        }
        M::Fmul | M::Fmulp | M::Fimul => exec_x87_arith(mem, regs, instr, Arith::Mul)?,
        M::Fdiv | M::Fdivp | M::Fdivr | M::Fdivrp | M::Fidiv | M::Fidivr => {
            let kind = match instr.mnemonic() {
                M::Fdivr | M::Fdivrp | M::Fidivr => Arith::Divr,
                _ => Arith::Div,
            };
            exec_x87_arith(mem, regs, instr, kind)?
        }
        M::Fcom
        | M::Fcomp
        | M::Fcompp
        | M::Ficom
        | M::Ficomp
        | M::Fucom
        | M::Fucomp
        | M::Fucompp => {
            let other = if matches!(instr.mnemonic(), M::Ficom | M::Ficomp)
                || instr.op_kind(0) == OpKind::Memory
            {
                if matches!(instr.mnemonic(), M::Ficom | M::Ficomp) {
                    read_mem_int(mem, regs, instr)? as f64
                } else {
                    read_mem_f64(mem, regs, instr)?
                }
            } else {
                regs.x87_st(sti_index(instr))
            };
            compare_and_set_flags(regs, other);
            match instr.mnemonic() {
                M::Fcomp | M::Ficomp | M::Fucomp => {
                    regs.x87_pop();
                }
                M::Fcompp | M::Fucompp => {
                    regs.x87_pop();
                    regs.x87_pop();
                }
                _ => {}
            }
            true
        }
        M::Fnstsw | M::Fstsw => {
            // Store the status word: AX (register form) or m16 (memory form).
            if instr.op_kind(0) == OpKind::Memory {
                let addr = effective_address(regs, instr)?;
                write_mem_value(mem, addr, u64::from(regs.x87_sw), 2)?;
            } else {
                let current = regs.read_reg(Register::AX).unwrap_or(0);
                let value = (current & 0xFFFF_FFFF_FFFF_0000) | u64::from(regs.x87_sw);
                regs.write_reg(Register::AX, value)
                    .map_err(StepExecError::from)?;
            }
            true
        }
        M::Fnstcw | M::Fstcw => {
            if instr.op_kind(0) == OpKind::Memory {
                let addr = effective_address(regs, instr)?;
                write_mem_value(mem, addr, u64::from(regs.x87_cw), 2)?;
            }
            true
        }
        M::Fldcw => {
            if instr.op_kind(0) == OpKind::Memory {
                let addr = effective_address(regs, instr)?;
                let raw = read_mem_value(mem, addr, 2)?;
                regs.x87_cw = u16::try_from(raw & 0xFFFF).unwrap_or(0x037F);
            }
            true
        }
        M::Fchs => {
            let value = regs.x87_st(0);
            regs.x87_set_st(0, -value);
            true
        }
        M::Fabs => {
            let value = regs.x87_st(0);
            regs.x87_set_st(0, value.abs());
            true
        }
        M::Fsqrt => {
            let value = regs.x87_st(0);
            regs.x87_set_st(0, value.sqrt());
            true
        }
        M::Fsin => {
            circular(regs, &x87_math::SINE);
            true
        }
        M::Fcos => {
            circular(regs, &x87_math::COSINE);
            true
        }
        M::Fsincos => {
            let [cos, sin, c2] = x87_math::SINE_COSINE.eval([regs.x87_st(0), 0.0]);
            regs.x87_sw = regs.x87_sw & !X87_C2 | c2 as u16;
            if c2 == 0 {
                regs.x87_set_st(0, f64::from_bits(sin));
                regs.x87_push(f64::from_bits(cos));
            }
            true
        }
        M::Fptan => {
            if circular(regs, &x87_math::TANGENT) {
                regs.x87_push(1.0);
            }
            true
        }
        M::Fpatan => {
            let [value] = x87_math::ARCTANGENT.eval([regs.x87_st(0), regs.x87_st(1)]);
            regs.x87_pop();
            regs.x87_set_st(0, f64::from_bits(value));
            true
        }
        M::F2xm1 => {
            let [value] = x87_math::F2XM1.eval([regs.x87_st(0), 0.0]);
            regs.x87_set_st(0, f64::from_bits(value));
            true
        }
        M::Fyl2x | M::Fyl2xp1 => {
            let program = if instr.mnemonic() == M::Fyl2x {
                &x87_math::FYL2X
            } else {
                &x87_math::FYL2XP1
            };
            let [value] = program.eval([regs.x87_st(0), regs.x87_st(1)]);
            regs.x87_pop();
            regs.x87_set_st(0, f64::from_bits(value));
            true
        }
        M::Fscale => {
            let scaled = scale_by_power_of_two(regs.x87_st(0), regs.x87_st(1).trunc());
            regs.x87_set_st(0, scaled);
            true
        }
        M::Fprem | M::Fprem1 => {
            let nearest = instr.mnemonic() == M::Fprem1;
            let (rest, quotient) = remainder(regs.x87_st(0), regs.x87_st(1), nearest);
            regs.x87_set_st(0, rest);
            regs.x87_sw &= !(X87_C0 | X87_C1 | X87_C2 | X87_C3);
            for (bit, code) in [(1, X87_C1), (2, X87_C3), (4, X87_C0)] {
                if quotient & bit != 0 {
                    regs.x87_sw |= code;
                }
            }
            true
        }
        M::Fxtract => {
            let x = regs.x87_st(0);
            let (exponent, significand) = if x == 0.0 {
                (f64::NEG_INFINITY, x)
            } else if x.is_nan() {
                (x + x, x + x)
            } else if x.is_infinite() {
                (f64::INFINITY, x)
            } else {
                // Scaled first, so that a denormal has an exponent field.
                let small = x.is_subnormal();
                let bits = if small { x * TWO_POW_54 } else { x }.to_bits();
                let field = ((bits >> 52) & 0x7ff) as i32 - if small { 1077 } else { 1023 };
                let one = (bits & !(0x7ff << 52)) | (1023 << 52);
                (f64::from(field), f64::from_bits(one))
            };
            regs.x87_set_st(0, exponent);
            regs.x87_push(significand);
            true
        }
        M::Ftst => {
            let a = regs.x87_st(0);
            regs.x87_sw &= !(X87_C0 | X87_C2 | X87_C3);
            if a.is_nan() {
                regs.x87_sw |= X87_C0 | X87_C2 | X87_C3;
            } else if a == 0.0 {
                regs.x87_sw |= X87_C3;
            } else if a < 0.0 {
                regs.x87_sw |= X87_C0;
            }
            true
        }
        M::Fxam => {
            let x = regs.x87_st(0);
            regs.x87_sw &= !(X87_C0 | X87_C1 | X87_C2 | X87_C3);
            if x.is_sign_negative() {
                regs.x87_sw |= X87_C1;
            }
            if x.is_nan() {
                regs.x87_sw |= X87_C0;
            } else if x.is_infinite() {
                regs.x87_sw |= X87_C0 | X87_C2;
            } else if x == 0.0 {
                regs.x87_sw |= X87_C3;
            } else if x.is_subnormal() {
                regs.x87_sw |= X87_C2 | X87_C3;
            } else {
                regs.x87_sw |= X87_C2;
            }
            true
        }
        M::Fcmovb
        | M::Fcmove
        | M::Fcmovbe
        | M::Fcmovu
        | M::Fcmovnb
        | M::Fcmovne
        | M::Fcmovnbe
        | M::Fcmovnu => {
            let cf = regs.flag(Rflags::CF);
            let zf = regs.flag(Rflags::ZF);
            let pf = regs.flag(Rflags::PF);
            let take = match instr.mnemonic() {
                M::Fcmovb => cf,
                M::Fcmove => zf,
                M::Fcmovbe => cf || zf,
                M::Fcmovu => pf,
                M::Fcmovnb => !cf,
                M::Fcmovne => !zf,
                M::Fcmovnbe => !cf && !zf,
                _ => !pf,
            };
            if take {
                let idx = sti_index(instr);
                let register_value = regs.x87_st(idx);
                regs.x87_set_st(0, register_value);
            }
            true
        }
        M::Fdecstp => {
            regs.x87_top = regs.x87_top.wrapping_sub(1) & 0x07;
            true
        }
        M::Fincstp => {
            regs.x87_top = regs.x87_top.wrapping_add(1) & 0x07;
            true
        }
        M::Ffree | M::Fnop => true,
        M::Ffreep => {
            regs.x87_pop();
            true
        }
        M::Fstpnce => {
            let value = regs.x87_st(0);
            regs.x87_set_st(sti_index(instr), value);
            regs.x87_pop();
            true
        }
        M::Fninit | M::Finit => {
            regs.x87_reset();
            true
        }
        M::Fnclex | M::Fclex => {
            regs.x87_sw &= 0x7f00;
            true
        }
        _ => false,
    };
    Ok(handled)
}

#[cfg(test)]
mod extended_tests {
    use super::{f64_to_f80, f80_to_f64};

    /// Taken from x86 itself (`long double` under Rosetta 2).
    #[test]
    fn eighty_bit_conversions_match_x86() {
        for (double, significand, top) in [
            (0x3ff0000000000000_u64, 0x8000000000000000, 0x3fff),
            (0xc004000000000000_u64, 0xa000000000000000, 0xc000),
            (0x0000000000000000_u64, 0x0000000000000000, 0x0000),
            (0x8000000000000000_u64, 0x0000000000000000, 0x8000),
            (0x7ff0000000000000_u64, 0x8000000000000000, 0x7fff),
            (0x3fb999999999999a_u64, 0xccccccccccccd000, 0x3ffb),
            (0x0000000000000001_u64, 0x8000000000000000, 0x3bcd),
            (0x000fffffffffffff_u64, 0xfffffffffffff000, 0x3c00),
            (0x7fefffffffffffff_u64, 0xfffffffffffff800, 0x43fe),
        ] {
            assert_eq!(
                f64_to_f80(f64::from_bits(double)),
                (significand, top),
                "{double:#x}"
            );
        }
        for (significand, top, double) in [
            (0x8000000000000400_u64, 0x3fff_u16, 0x3ff0000000000000_u64),
            (0x8000000000000c00_u64, 0x3fff_u16, 0x3ff0000000000002_u64),
            (0x8000000000000401_u64, 0x3fff_u16, 0x3ff0000000000001_u64),
            (0xffffffffffffffff_u64, 0x3fff_u16, 0x4000000000000000_u64),
            (0x8000000000000000_u64, 0x43ff_u16, 0x7ff0000000000000_u64),
            (0xffffffffffffffff_u64, 0x43fe_u16, 0x7ff0000000000000_u64),
            (0x8000000000000000_u64, 0x3bcd_u16, 0x0000000000000001_u64),
            (0xc000000000000000_u64, 0x3bcc_u16, 0x0000000000000001_u64),
            (0x8000000000000000_u64, 0x3b00_u16, 0x0000000000000000_u64),
            (0x8000000000000000_u64, 0xffff_u16, 0xfff0000000000000_u64),
            (0xc000000000000000_u64, 0x7fff_u16, 0x7ff8000000000000_u64),
        ] {
            assert_eq!(
                f80_to_f64(significand, top).to_bits(),
                double,
                "{significand:#x} {top:#x}"
            );
        }
    }
}
