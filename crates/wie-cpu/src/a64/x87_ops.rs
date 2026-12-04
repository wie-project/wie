//! `fxam`, `fscale`, `fprem1`, `fcmov*` and the transcendentals: x87 operations
//! the math code in DOOM Retro's libraries uses. The stack layout is [`super::state`]'s.
//!
//! x86 leaves `EFLAGS` alone in all of these, so every branch here is a
//! `cbz`/`cbnz` and nothing sets `NZCV`.

use iced_x86::{Instruction, Mnemonic};

use super::asm::{self, Bitfield, Logic};
use super::state::{ST, WORDS};
use super::translate::{Emitter, TranslateError, unsupported};
use crate::x87_math;

/// Scratch vector registers.
const V: u32 = 16;
const W: u32 = 17;
const X: u32 = 18;
/// Scratch general registers, as in [`super::state`].
const A: u32 = 26;
const B: u32 = 27;
const PTR: u32 = 29;
const T: u32 = 17;

const FMOV_XD: u32 = 0x9E66_0000;
const FMOV_DX: u32 = 0x9E67_0000;
const FMUL_D: u32 = 0x1E60_0800;
const FDIV_D: u32 = 0x1E60_1800;
const FSUB_D: u32 = 0x1E60_3800;
const FMAXNM_D: u32 = 0x1E60_6800;
const FMINNM_D: u32 = 0x1E60_7800;
const FRINTN_D: u32 = 0x1E64_4000;
const FRINTZ_D: u32 = 0x1E65_C000;
const FCVTZS_XD: u32 = 0x9E78_0000;
const FCSEL_D: u32 = 0x1E60_0C00;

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
            M::Fprem1 => {
                self.fprem1();
                Ok(())
            }
            M::Fsin => self.circular(instr, &x87_math::SINE),
            M::Fcos => self.circular(instr, &x87_math::COSINE),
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

    /// `fsin`/`fcos`: the program's second output is the new `C2`.
    fn circular(
        &mut self,
        instr: &Instruction,
        program: &x87_math::Program,
    ) -> Result<(), TranslateError> {
        self.x87_program(instr, program, &[ST, V])?;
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

    /// `st(0) -= nearest(st(0) / st(1)) * st(1)`, the quotient's low three bits
    /// going to `C0`, `C3`, `C1`.
    fn fprem1(&mut self) {
        self.op(three(FDIV_D, V, ST, ST + 1));
        self.op(two(FRINTN_D, V, V));
        self.op(three(FMUL_D, W, V, ST + 1));
        self.op(three(FSUB_D, ST, ST, W));
        // `|q|`: `(q ^ s) - s` with `s` the sign smeared; `fcvtzs` saturates
        // and gives zero for a NaN, as `as i64` does.
        self.op(two(FCVTZS_XD, A, V));
        self.op(asm::bitfield(true, Bitfield::Signed, T, A, 63, 63));
        self.op(asm::logic(true, Logic::Eor, A, A, T));
        self.op(asm::add_sub(true, true, false, A, A, T, 0));
        // Bit 0 to `C1` (9), bit 1 to `C3` (14), bit 2 to `C0` (8).
        self.op(asm::mov(true, B, 31));
        for (from, to) in [(0, 9), (1, 14), (2, 8)] {
            self.op(asm::bitfield(true, Bitfield::Unsigned, T, A, from, from));
            self.lsl_imm(T, T, to);
            self.op(asm::logic(true, Logic::Orr, B, B, T));
        }
        self.set_conditions();
    }
}
