//! The x87 operations that are more than an instruction or two: `fxam`,
//! `fscale`, `fprem`, `fxtract`, `fcmov*`, packed BCD and the transcendentals.
//! The stack layout is [`super::state`]'s.
//!
//! x86 leaves `EFLAGS` alone in all of these, so every branch here is a
//! `cbz`/`cbnz` and nothing sets `NZCV`.

use iced_x86::{Instruction, Mnemonic};

use super::asm::{self, Bitfield, Logic, Size, ZR};
use super::state::{ST, WORDS, beyond_pointer};
use super::translate::{ADDR, AUX, Emitter, TAIL, TranslateError, unsupported};
use crate::x87_math;

/// Scratch vector registers.
const V: u32 = 16;
const W: u32 = 17;
const X: u32 = 18;
/// Scratch general registers, as in [`super::state`].
const A: u32 = 26;
const B: u32 = 27;
const C: u32 = 28;
const PTR: u32 = 29;
const T: u32 = 17;
const U: u32 = 19;

const FMOV_XD: u32 = 0x9E66_0000;
const FMOV_DX: u32 = 0x9E67_0000;
const FMUL_D: u32 = 0x1E60_0800;
const FDIV_D: u32 = 0x1E60_1800;
const FSUB_D: u32 = 0x1E60_3800;
const FMAXNM_D: u32 = 0x1E60_6800;
const FMINNM_D: u32 = 0x1E60_7800;
const FADD_D: u32 = 0x1E60_2800;
const FMOV_D: u32 = 0x1E60_4000;
const FABS_D: u32 = 0x1E60_C000;
const FMOV_ONE: u32 = 0x1E6E_1000;
const SCVTF_DX: u32 = 0x9E62_0000;
const FRINTZ_D: u32 = 0x1E65_C000;
const FCVTZS_XD: u32 = 0x9E78_0000;
const FCSEL_D: u32 = 0x1E60_0C00;

const TWO_POW_54: f64 = 18_014_398_509_481_984.0;
const C2: u64 = 0x0400;
/// `C0`..`C3` of the status word.
const CONDITION_BITS: u64 = 0x4700;
/// The exponent step `fscale` takes at once: musl's `scalbn` bound, which
/// keeps a denormal result from being rounded twice.
const STEP: f64 = 969.0;

fn two(base: u32, rd: u32, rn: u32) -> u32 {
    base | (rn << 5) | rd
}

fn three(base: u32, rd: u32, rn: u32, rm: u32) -> u32 {
    base | (rm << 16) | (rn << 5) | rd
}

impl Emitter {
    /// `Err` when the instruction is not one of these.
    pub(super) fn x87_extra(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        use Mnemonic as M;
        match instr.mnemonic() {
            M::Fxam => self.fxam(instr),
            M::Fscale => self.fscale(instr),
            M::Fprem => self.remainder(instr, false),
            M::Fprem1 => self.remainder(instr, true),
            M::Fxtract => self.fxtract(instr),
            M::Fbld => self.fbld(instr),
            M::Fbstp => self.fbstp(instr),
            M::Fnstenv
            | M::Fstenv
            | M::Fldenv
            | M::Fnsave
            | M::Fsave
            | M::Frstor
            | M::Fxsave
            | M::Fxsave64
            | M::Fxrstor
            | M::Fxrstor64
            | M::Xsave
            | M::Xsave64
            | M::Xsaveopt
            | M::Xsaveopt64
            | M::Xrstor
            | M::Xrstor64 => self.save_state(instr),
            M::Fdecstp => {
                self.op(two(FMOV_D, V, ST + 7));
                self.push_st(V);
                Ok(())
            }
            M::Fincstp | M::Ffreep => {
                self.pop_st();
                Ok(())
            }
            M::Fstpnce => {
                self.op(two(FMOV_D, ST + Self::stack_index(instr), ST));
                self.pop_st();
                Ok(())
            }
            M::Fsin => self.circular(instr, &x87_math::SINE, &[ST, V]),
            M::Fcos => self.circular(instr, &x87_math::COSINE, &[ST, V]),
            M::Fsincos => self.fsincos(instr),
            M::Fptan => {
                self.circular(instr, &x87_math::TANGENT, &[ST, V])?;
                // `B` is the new `C2`: nothing is pushed out of range.
                let outside = self.forward(asm::cbnz(B));
                self.op(FMOV_ONE | W);
                self.push_st(W);
                self.land(instr, outside)
            }
            M::Fpatan => {
                self.x87_program(instr, &x87_math::ARCTANGENT, &[ST + 1])?;
                self.pop_st();
                Ok(())
            }
            // `PF` has no flag here, only the record.
            M::Fcmovu | M::Fcmovnu => {
                self.parity(A);
                let skip = self.forward(if instr.mnemonic() == M::Fcmovu {
                    asm::cbnz(A)
                } else {
                    asm::cbz(A)
                });
                self.op(two(FMOV_D, ST, ST + Self::stack_index(instr)));
                self.land(instr, skip)
            }
            M::F2xm1 => self.x87_program(instr, &x87_math::F2XM1, &[ST]),
            M::Fyl2x | M::Fyl2xp1 => {
                let program = if instr.mnemonic() == M::Fyl2x {
                    &x87_math::FYL2X
                } else {
                    &x87_math::FYL2XP1
                };
                // Into `st(1)`, which the pop makes `st(0)`.
                self.x87_program(instr, program, &[ST + 1])?;
                self.pop_st();
                Ok(())
            }
            mnemonic => {
                // The AArch64 condition that holds when the x86 one does, with
                // carry stored inverted.
                let condition = match mnemonic {
                    M::Fcmovb => 3,
                    M::Fcmove => 0,
                    M::Fcmovbe => 9,
                    M::Fcmovnb => 2,
                    M::Fcmovne => 1,
                    M::Fcmovnbe => 8,
                    _ => return Err(unsupported(instr)),
                };
                let from = ST + Self::stack_index(instr);
                self.op(three(FCSEL_D | (condition << 12), ST, from, ST));
                Ok(())
            }
        }
    }

    /// The cosine is pushed over the sine. The range is checked first, so that
    /// the program can leave its results in the pushed stack.
    fn fsincos(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        const TWO_POW_63_FIELD: u64 = 1023 + 63;
        self.op(two(FMOV_XD, A, ST));
        self.op(asm::bitfield(true, Bitfield::Unsigned, A, A, 52, 62));
        self.imm(T, TWO_POW_63_FIELD);
        self.sub(T, A, T);
        let within = self.forward(asm::tbnz(T, 63));
        self.imm(T, 0x7ff);
        self.op(asm::logic(true, Logic::Eor, T, A, T));
        let not_finite = self.forward(asm::cbz(T));
        self.load_word(WORDS, 0, A, 0);
        self.imm(B, C2);
        self.op(asm::logic(true, Logic::Orr, A, A, B));
        self.store_word(WORDS, 0, A, 0);
        let outside = self.forward(asm::B);
        self.land(instr, within)?;
        self.land(instr, not_finite)?;
        self.push_st(ST);
        self.circular(instr, &x87_math::SINE_COSINE, &[ST, ST + 1, V])?;
        self.land(instr, outside)
    }

    /// `fsin` and its kin: the program's last output, `V`, is the new `C2`,
    /// which also stays in `B`.
    fn circular(
        &mut self,
        instr: &Instruction,
        program: &x87_math::Program,
        into: &[u32],
    ) -> Result<(), TranslateError> {
        self.x87_program(instr, program, into)?;
        self.op(two(FMOV_XD, B, V));
        self.load_word(WORDS, 0, A, 0);
        self.imm(PTR, C2);
        self.op(asm::bic(true, A, A, PTR));
        self.op(asm::logic(true, Logic::Orr, A, A, B));
        self.store_word(WORDS, 0, A, 0);
        Ok(())
    }

    fn double(&mut self, rd: u32, value: f64) {
        self.imm(T, value.to_bits());
        self.op(two(FMOV_DX, rd, T));
    }

    /// Replace `C0`..`C3` in the status word with the bits in `B`.
    fn set_conditions(&mut self) {
        self.load_word(WORDS, 0, A, 0);
        self.imm(PTR, CONDITION_BITS);
        self.op(asm::bic(true, A, A, PTR));
        self.op(asm::logic(true, Logic::Orr, A, A, B));
        self.store_word(WORDS, 0, A, 0);
    }

    /// Classify `st(0)` into `C3`, `C2`, `C0`, with its sign in `C1`.
    fn fxam(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        self.op(two(FMOV_XD, A, ST));
        // `PTR` is non-zero exactly for a non-zero fraction.
        self.lsl_imm(PTR, A, 12);
        self.op(asm::bitfield(true, Bitfield::Unsigned, T, A, 52, 62));
        let tiny = self.forward(asm::cbz(T));
        self.imm(B, 0x7ff);
        self.op(asm::logic(true, Logic::Eor, T, T, B));
        let special = self.forward(asm::cbz(T));
        self.imm(B, 0x0400); // normal
        let normal = self.forward(asm::B);
        self.land(instr, special)?;
        self.imm(B, 0x0500); // infinity
        let infinite = self.forward(asm::cbz(PTR));
        self.imm(B, 0x0100); // NaN
        let nan = self.forward(asm::B);
        self.land(instr, tiny)?;
        self.imm(B, 0x4000); // zero
        let zero = self.forward(asm::cbz(PTR));
        self.imm(B, 0x4400); // denormal
        for site in [normal, infinite, nan, zero] {
            self.land(instr, site)?;
        }
        self.lsr_imm(A, A, 63);
        self.lsl_imm(A, A, 9);
        self.op(asm::logic(true, Logic::Orr, B, B, A));
        self.set_conditions();
        Ok(())
    }

    /// `st(0) *= 2 ^ trunc(st(1))`, as [`crate::exec`] computes it.
    fn fscale(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        self.op(two(FRINTZ_D, V, ST + 1));
        self.op(two(FMOV_XD, A, V));
        self.op(asm::bitfield(true, Bitfield::Unsigned, T, A, 52, 62));
        self.imm(B, 0x7ff);
        self.op(asm::logic(true, Logic::Eor, T, T, B));
        let special = self.forward(asm::cbz(T));
        // Finite: three factors, each a power of two that exists.
        for _ in 0..3 {
            self.double(W, STEP);
            self.op(three(FMINNM_D, W, V, W));
            self.double(X, -STEP);
            self.op(three(FMAXNM_D, W, W, X));
            self.op(three(FSUB_D, V, V, W));
            self.op(two(FCVTZS_XD, A, W));
            self.imm(B, 1023);
            self.op(asm::add_sub(true, false, false, A, A, B, 0));
            self.lsl_imm(A, A, 52);
            self.op(two(FMOV_DX, W, A));
            self.op(three(FMUL_D, ST, ST, W));
        }
        let finite = self.forward(asm::B);
        self.land(instr, special)?;
        // An infinite or NaN exponent: multiply by it, except that minus
        // infinity means a factor of zero.
        self.imm(B, 0xfff0_0000_0000_0000);
        self.op(asm::logic(true, Logic::Eor, T, A, B));
        let not_minus_infinity = self.forward(asm::cbnz(T));
        self.op(two(FMOV_DX, V, 31));
        self.land(instr, not_minus_infinity)?;
        self.op(three(FMUL_D, ST, ST, V));
        self.land(instr, finite)?;
        Ok(())
    }

    /// `into` = `bits`' significand as an integer, `exponent` its exponent
    /// field, one for a denormal.
    fn split(
        &mut self,
        instr: &Instruction,
        bits: u32,
        into: u32,
        exponent: u32,
    ) -> Result<(), TranslateError> {
        self.op(asm::bitfield(true, Bitfield::Unsigned, into, bits, 0, 51));
        self.op(asm::bitfield(
            true,
            Bitfield::Unsigned,
            exponent,
            bits,
            52,
            62,
        ));
        let denormal = self.forward(asm::cbz(exponent));
        self.imm(T, 1 << 52);
        self.op(asm::logic(true, Logic::Orr, into, into, T));
        let done = self.forward(asm::B);
        self.land(instr, denormal)?;
        self.imm(exponent, 1);
        self.land(instr, done)
    }

    /// `fprem`/`fprem1`: the exact remainder of `st(0) / st(1)`, truncated or
    /// to nearest, by long division on the significands, and the quotient's low
    /// three bits in `C0`, `C3`, `C1`. Never partial, so `C2` is clear.
    fn remainder(&mut self, instr: &Instruction, nearest: bool) -> Result<(), TranslateError> {
        const DIVIDEND: u32 = A;
        const REST: u32 = B;
        const DIVISOR: u32 = C;
        const EXPONENT: u32 = PTR;
        /// The dividend's exponent, then how many bits are left to bring down.
        const LEFT: u32 = AUX;
        const QUOTIENT: u32 = TAIL;
        const STEP: u32 = ADDR;
        self.op(asm::mov(true, QUOTIENT, ZR));
        self.op(two(FMOV_XD, DIVIDEND, ST));
        self.op(two(FMOV_XD, DIVISOR, ST + 1));
        // The operands that are not two finite, non-zero numbers.
        self.imm(U, 0x7ff);
        self.op(asm::bitfield(true, Bitfield::Unsigned, T, DIVIDEND, 52, 62));
        self.op(asm::logic(true, Logic::Eor, T, T, U));
        let dividend_special = self.forward(asm::cbz(T));
        self.op(asm::bitfield(true, Bitfield::Unsigned, T, DIVISOR, 52, 62));
        self.op(asm::logic(true, Logic::Eor, T, T, U));
        let ordinary = self.forward(asm::cbnz(T));
        self.lsl_imm(T, DIVISOR, 12);
        let by_infinity = self.forward(asm::cbz(T));
        self.land(instr, dividend_special)?;
        let invalid = self.code.len();
        // A NaN operand comes out quieted, anything else as the default NaN.
        self.op(three(FMUL_D, V, ST, ST + 1));
        self.op(three(FDIV_D, ST, V, V));
        let after_invalid = self.forward(asm::B);
        self.land(instr, ordinary)?;
        self.lsl_imm(T, DIVISOR, 1);
        self.back(instr, asm::cbz(T), invalid)?;
        self.lsl_imm(T, DIVIDEND, 1);
        let of_zero = self.forward(asm::cbz(T));

        self.split(instr, DIVISOR, U, EXPONENT)?;
        self.op(asm::mov(true, DIVISOR, U));
        self.split(instr, DIVIDEND, REST, LEFT)?;
        self.sub(LEFT, LEFT, EXPONENT);
        let mut smaller = None;
        let larger = self.forward(asm::tbz(LEFT, 63));
        if nearest {
            // Only a dividend above half the divisor changes, and it is at most
            // one exponent below. The quotient is zero either way.
            self.add_imm(T, LEFT, 1);
            smaller = Some(self.forward(asm::cbnz(T)));
            self.lsl_imm(DIVISOR, DIVISOR, 1);
            self.sub_imm(EXPONENT, EXPONENT, 1);
        }
        let below = self.forward(asm::B);
        self.land(instr, larger)?;
        self.op(asm::udiv(true, QUOTIENT, REST, DIVISOR));
        self.op(asm::msub(true, REST, QUOTIENT, DIVISOR, REST));
        // Eleven bits at a time: what a 53-bit rest leaves room for.
        let next = self.code.len();
        let finished = self.forward(asm::cbz(LEFT));
        self.imm(STEP, 11);
        self.sub(T, LEFT, STEP);
        let whole = self.forward(asm::tbz(T, 63));
        self.op(asm::mov(true, STEP, LEFT));
        self.land(instr, whole)?;
        self.sub(LEFT, LEFT, STEP);
        self.op(asm::lslv(true, REST, REST, STEP));
        self.op(asm::udiv(true, T, REST, DIVISOR));
        self.op(asm::msub(true, REST, T, DIVISOR, REST));
        self.op(asm::lslv(true, QUOTIENT, QUOTIENT, STEP));
        self.add(QUOTIENT, QUOTIENT, T);
        self.back(instr, asm::B, next)?;
        self.land(instr, finished)?;
        let mut unchanged = vec![by_infinity, of_zero];
        unchanged.extend(smaller);
        if nearest {
            self.land(instr, below)?;
            // Past half the divisor, or at half with an odd quotient, the next
            // multiple is the nearest, on the other side.
            self.lsl_imm(T, REST, 1);
            self.sub(T, T, DIVISOR);
            self.op(asm::bitfield(true, Bitfield::Unsigned, U, QUOTIENT, 0, 0));
            self.add(T, T, U);
            self.sub_imm(T, T, 1);
            let nearer = self.forward(asm::tbnz(T, 63));
            self.sub(REST, DIVISOR, REST);
            self.add_imm(QUOTIENT, QUOTIENT, 1);
            self.op(asm::mvn(true, DIVIDEND, DIVIDEND));
            self.land(instr, nearer)?;
        } else {
            unchanged.push(below);
        }
        // `rest * 2^(exponent - 1075)`, the unit being a denormal at the
        // bottom of the range. Exact.
        self.sub_imm(T, EXPONENT, 53);
        let small = self.forward(asm::tbnz(T, 63));
        self.add_imm(T, T, 1);
        self.lsl_imm(T, T, 52);
        let made = self.forward(asm::B);
        self.land(instr, small)?;
        self.sub_imm(EXPONENT, EXPONENT, 1);
        self.imm(T, 1);
        self.op(asm::lslv(true, T, T, EXPONENT));
        self.land(instr, made)?;
        self.op(two(FMOV_DX, V, T));
        self.op(two(SCVTF_DX, W, REST));
        self.op(three(FMUL_D, V, W, V));
        self.op(two(FMOV_XD, T, V));
        self.lsr_imm(U, DIVIDEND, 63);
        self.op(asm::add_sub(true, false, false, T, T, U, 63));
        self.op(two(FMOV_DX, ST, T));
        for site in unchanged {
            self.land(instr, site)?;
        }
        self.land(instr, after_invalid)?;
        // Bit 0 to `C1` (9), bit 1 to `C3` (14), bit 2 to `C0` (8).
        self.op(asm::mov(true, B, ZR));
        for (from, to) in [(0, 9), (1, 14), (2, 8)] {
            self.op(asm::bitfield(
                true,
                Bitfield::Unsigned,
                T,
                QUOTIENT,
                from,
                from,
            ));
            self.op(asm::add_sub(true, false, false, B, B, T, to));
        }
        self.set_conditions();
        Ok(())
    }

    /// `st(0)` becomes its exponent, and its significand is pushed.
    fn fxtract(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        self.op(two(FMOV_XD, A, ST));
        self.op(two(FMOV_D, X, ST));
        self.double(V, f64::NEG_INFINITY);
        self.lsl_imm(U, A, 1);
        let zero = self.forward(asm::cbz(U));
        self.op(asm::bitfield(true, Bitfield::Unsigned, U, A, 52, 62));
        self.imm(B, 0x7ff);
        self.op(asm::logic(true, Logic::Eor, B, U, B));
        let finite = self.forward(asm::cbnz(B));
        self.double(V, f64::INFINITY);
        self.lsl_imm(U, A, 12);
        let infinite = self.forward(asm::cbz(U));
        self.op(three(FADD_D, X, ST, ST));
        self.op(two(FMOV_D, V, X));
        let nan = self.forward(asm::B);
        self.land(instr, finite)?;
        let normal = self.forward(asm::cbnz(U));
        // Scaled up, so that a denormal has an exponent field.
        self.double(W, TWO_POW_54);
        self.op(three(FMUL_D, W, ST, W));
        self.op(two(FMOV_XD, A, W));
        self.op(asm::bitfield(true, Bitfield::Unsigned, U, A, 52, 62));
        self.sub_imm(U, U, 54);
        self.land(instr, normal)?;
        self.imm(B, 1023);
        self.sub(U, U, B);
        self.op(two(SCVTF_DX, V, U));
        self.op(asm::bitfield(true, Bitfield::Insert, A, B, 12, 10));
        self.op(two(FMOV_DX, X, A));
        for site in [zero, infinite, nan] {
            self.land(instr, site)?;
        }
        self.op(two(FMOV_D, ST, V));
        self.push_st(X);
        Ok(())
    }

    /// Push the eighteen packed decimal digits and sign at the operand.
    fn fbld(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        self.point(instr)?;
        self.access(&beyond_pointer(0), Size::X, true, A);
        self.access(&beyond_pointer(8), Size::H, true, B);
        self.op(asm::mov(true, C, ZR));
        self.imm(U, 10);
        let digits = [(B, 1), (B, 0)]
            .into_iter()
            .chain((0..16).rev().map(|digit| (A, digit)));
        for (from, digit) in digits {
            self.op(asm::mul(true, C, C, U));
            let low = 4 * digit;
            self.op(asm::bitfield(
                true,
                Bitfield::Unsigned,
                T,
                from,
                low,
                low + 3,
            ));
            self.add(C, C, T);
        }
        self.op(two(SCVTF_DX, V, C));
        self.op(two(FMOV_XD, A, V));
        self.lsr_imm(B, B, 15);
        self.op(asm::add_sub(true, false, false, A, A, B, 63));
        self.op(two(FMOV_DX, V, A));
        self.push_st(V);
        Ok(())
    }

    /// Store `st(0)`, rounded to an integer, as packed decimal, and pop it.
    fn fbstp(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        const LOW: u32 = C;
        const TOP: u32 = AUX;
        self.point(instr)?;
        self.round_by_control(instr)?;
        self.op(two(FMOV_XD, A, V));
        self.lsl_imm(T, A, 1);
        self.lsr_imm(T, T, 1);
        // Too large, and a NaN: what is stored then is not a number.
        self.imm(U, 1e18_f64.to_bits() - 1);
        self.sub(T, U, T);
        self.imm(LOW, 0xc000_0000_0000_0000);
        self.imm(TOP, 0xffff);
        let outside = self.forward(asm::tbnz(T, 63));
        self.op(two(FABS_D, V, V));
        self.op(two(FCVTZS_XD, B, V));
        self.op(asm::mov(true, LOW, ZR));
        self.lsr_imm(TOP, A, 63);
        self.lsl_imm(TOP, TOP, 15);
        self.imm(U, 10);
        for digit in 0..18 {
            let (into, at) = if digit < 16 {
                (LOW, digit)
            } else {
                (TOP, digit - 16)
            };
            self.op(asm::udiv(true, T, B, U));
            self.op(asm::msub(true, B, T, U, B));
            self.op(asm::add_sub(true, false, false, into, into, B, 4 * at));
            self.op(asm::mov(true, B, T));
        }
        self.land(instr, outside)?;
        self.access(&beyond_pointer(0), Size::X, false, LOW);
        self.access(&beyond_pointer(8), Size::H, false, TOP);
        self.pop_st();
        Ok(())
    }
}
