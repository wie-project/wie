//! x87, `MXCSR`, `cpuid` and `rdtsc`: what is neither a general register nor an
//! `xmm` one.
//!
//! The x87 stack is eight doubles, as the interpreter models it, in `v24` (for
//! `st(0)`) to `v31`. A push or a pop rotates them, so that no top-of-stack
//! index has to be read at run time. The status and control words and `MXCSR`
//! sit in lanes of `v20` and `v21`, each stored XOR its reset value so that a
//! fresh vCPU's zeroed registers are a reset FPU. None of these registers is
//! touched by the host's stubs, and a vCPU belongs to one guest thread.

use iced_x86::{Instruction, Mnemonic, OpKind, Register};

use super::asm::{self, Bitfield, Logic, Size, ZR};
use super::int::Address;
use super::translate::{ADDR, Emitter, RAX, RCX, TranslateError, VALUE, unsupported};
use crate::syscall::{SYSCALL_SSN_MASK, syscall_slot_va};

/// `st(0)`; `st(i)` is `ST + i`.
pub(super) const ST: u32 = 24;
/// Lane 0 the status word, lane 1 the control word (XOR its reset value).
pub(super) const WORDS: u32 = 20;
/// Lane 0 `MXCSR` (XOR its reset value).
pub(super) const MXCSR: u32 = 21;
pub(super) const CONTROL_RESET: u64 = 0x037F;
pub(super) const MXCSR_RESET: u64 = 0x1F80;
/// Scratch vector registers.
const V: u32 = 16;
const W: u32 = 17;
/// Scratch general registers: as in [`super::general`].
const A: u32 = 26;
const B: u32 = 27;
const PTR: u32 = 29;
const T: u32 = 17;

const FMOV_D: u32 = 0x1E60_4000;
const FNEG_D: u32 = 0x1E61_4000;
const FABS_D: u32 = 0x1E60_C000;
const FSQRT_D: u32 = 0x1E61_C000;
const FMOV_ONE: u32 = 0x1E6E_1000;
const FMOV_ZERO: u32 = 0x9E67_03E0;
const FCMP_D: u32 = 0x1E60_2000;
const FRINTN: u32 = 0x1E64_4000;
const FRINTM: u32 = 0x1E65_4000;
const FRINTP: u32 = 0x1E64_C000;
const FRINTZ: u32 = 0x1E65_C000;
const FRINT64Z: u32 = 0x1E69_4000;
const FCVTZS_XD: u32 = 0x9E78_0000;
const FMOV_WS: u32 = 0x1E26_0000;
const FMOV_SW: u32 = 0x1E27_0000;
const FMOV_XD: u32 = 0x9E66_0000;
const FMOV_DX: u32 = 0x9E67_0000;
const FCVT_DS: u32 = 0x1E22_C000;
const FCVT_SD: u32 = 0x1E62_4000;
const SCVTF_DX: u32 = 0x9E62_0000;
pub(super) const MRS_FPSR: u32 = 0xD53B_4420;
pub(super) const MSR_FPSR: u32 = 0xD51B_4420;
const MSR_FPCR: u32 = 0xD51B_4400;
/// `FPCR.AH` and `FPCR.NEP`: x86's NaN rules, and scalar operations that keep
/// the upper bits.
const FPCR_BASE: u64 = 0b110;
const MRS_CNTVCT: u32 = 0xD53B_E040;

fn two(base: u32, rd: u32, rn: u32) -> u32 {
    base | (rn << 5) | rd
}

fn st_of(reg: Register) -> Option<u32> {
    let n = (reg as u32).wrapping_sub(Register::ST0 as u32);
    (n < 8).then_some(n)
}

/// `[PTR]`.
pub(super) fn at_pointer() -> Address {
    Address {
        base: Some(PTR),
        index: None,
        disp: 0,
        segment: false,
    }
}

/// `[PTR, #disp]`.
pub(super) fn beyond_pointer(disp: i64) -> Address {
    Address {
        disp,
        ..at_pointer()
    }
}

impl Emitter {
    /// `Err` when the instruction is not one of these.
    pub(super) fn state(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        use Mnemonic as M;
        let mnemonic = instr.mnemonic();
        match mnemonic {
            M::Wait | M::Ffree | M::Fnop => {}
            M::Fninit | M::Finit => {
                self.leave_exceptions_to_mxcsr();
                self.op(asm::vector_movi(WORDS, 0));
            }
            M::Fnclex | M::Fclex => {
                self.leave_exceptions_to_mxcsr();
                self.load_word(WORDS, 0, A, 0);
                self.imm(B, 0x7f00);
                self.op(asm::logic(true, Logic::And, A, A, B));
                self.store_word(WORDS, 0, A, 0);
            }
            M::Cpuid => self.cpuid(instr)?,
            M::Syscall => self.syscall(instr)?,
            M::Rdtsc => {
                self.op(MRS_CNTVCT | A);
                self.op(asm::mov(false, 0, A));
                self.op(asm::bitfield(true, Bitfield::Unsigned, 2, A, 32, 63));
            }
            M::Xgetbv => {
                // XCR0 (ECX == 0) = 0x7 (x87 | SSE | AVX); other indices return 0.
                self.op(asm::mov(false, A, 1));
                self.op(asm::mov(true, 0, ZR));
                self.op(asm::mov(true, 2, ZR));
                let done = self.forward(asm::cbnz(A));
                asm::mov_imm(&mut self.code, 0, 0x7);
                self.land(instr, done)?;
            }
            M::Ldmxcsr | M::Vldmxcsr => {
                self.point(instr)?;
                self.access(&at_pointer(), Size::W, true, A);
                self.set_mxcsr();
            }
            M::Stmxcsr | M::Vstmxcsr => {
                self.point(instr)?;
                self.mxcsr();
                self.access(&at_pointer(), Size::W, false, A);
            }
            M::Fldcw => {
                self.point(instr)?;
                self.access(&at_pointer(), Size::H, true, A);
                self.store_word(WORDS, 1, A, CONTROL_RESET);
            }
            M::Fnstcw | M::Fstcw => {
                self.point(instr)?;
                self.load_word(WORDS, 1, A, CONTROL_RESET);
                self.access(&at_pointer(), Size::H, false, A);
            }
            M::Fnstsw | M::Fstsw => {
                if instr.op0_kind() == OpKind::Memory {
                    self.point(instr)?;
                    self.status_word();
                    self.access(&at_pointer(), Size::H, false, A);
                } else {
                    self.status_word();
                    self.op(asm::bitfield(true, Bitfield::Insert, 0, A, 0, 15));
                }
            }
            M::Fld if instr.op0_kind() == OpKind::Memory && instr.memory_size().size() == 10 => {
                self.point(instr)?;
                self.load_extended(instr, 0)?;
                self.push_st(V);
            }
            M::Fstp if instr.op0_kind() == OpKind::Memory && instr.memory_size().size() == 10 => {
                self.point(instr)?;
                self.store_extended(instr, ST, 0)?;
                self.pop_st();
            }
            M::Fld => {
                if instr.op0_kind() == OpKind::Memory {
                    self.float_operand(instr, V)?;
                } else {
                    self.op(two(FMOV_D, V, ST + Self::stack_index(instr)));
                }
                self.push_st(V);
            }
            M::Fild => {
                self.integer_operand(instr)?;
                self.op(two(SCVTF_DX, V, A));
                self.push_st(V);
            }
            M::Fldz => {
                self.op(FMOV_ZERO | V);
                self.push_st(V);
            }
            M::Fldpi | M::Fldl2e | M::Fldl2t | M::Fldlg2 | M::Fldln2 => {
                let value = match mnemonic {
                    M::Fldpi => std::f64::consts::PI,
                    M::Fldl2e => std::f64::consts::LOG2_E,
                    M::Fldl2t => std::f64::consts::LOG2_10,
                    M::Fldlg2 => std::f64::consts::LOG10_2,
                    _ => std::f64::consts::LN_2,
                };
                asm::mov_imm(&mut self.code, A, value.to_bits());
                self.op(two(FMOV_DX, V, A));
                self.push_st(V);
            }
            M::Fxch => {
                let other = ST + Self::stack_index(instr);
                self.op(two(FMOV_D, V, ST));
                self.op(two(FMOV_D, ST, other));
                self.op(two(FMOV_D, other, V));
            }
            M::Frndint => {
                self.round_by_control(instr)?;
                self.op(two(FMOV_D, ST, V));
            }
            M::Fisttp => {
                self.point(instr)?;
                let width = instr.memory_size().size() as u32 * 8;
                self.op(two(FRINTZ, V, ST));
                self.saturate_integer(instr, width)?;
                self.store_integer(width);
                self.pop_st();
            }
            M::Fcomi | M::Fcomip | M::Fucomi | M::Fucomip => {
                let other = ST + Self::stack_index(instr);
                self.op(FCMP_D | (other << 16) | (ST << 5));
                self.compare_flags();
                if matches!(mnemonic, M::Fcomip | M::Fucomip) {
                    self.pop_st();
                }
            }
            M::Fld1 => {
                self.op(FMOV_ONE | V);
                self.push_st(V);
            }
            M::Fst | M::Fstp => {
                if instr.op0_kind() == OpKind::Memory {
                    self.point(instr)?;
                    match instr.memory_size().size() {
                        4 => {
                            self.op(two(FCVT_SD, V, ST));
                            self.op(two(FMOV_WS, A, V));
                            self.access(&at_pointer(), Size::W, false, A);
                        }
                        8 => {
                            self.op(two(FMOV_XD, A, ST));
                            self.access(&at_pointer(), Size::X, false, A);
                        }
                        _ => return Err(unsupported(instr)),
                    }
                } else {
                    let i = Self::stack_index(instr);
                    self.op(two(FMOV_D, ST + i, ST));
                }
                if mnemonic == M::Fstp {
                    self.pop_st();
                }
            }
            M::Fist | M::Fistp => {
                self.point(instr)?;
                let width = instr.memory_size().size() as u32 * 8;
                self.round_by_control(instr)?;
                self.saturate_integer(instr, width)?;
                self.store_integer(width);
                if mnemonic == M::Fistp {
                    self.pop_st();
                }
            }
            M::Fchs => self.op(two(FNEG_D, ST, ST)),
            M::Fabs => self.op(two(FABS_D, ST, ST)),
            M::Fsqrt => self.op(two(FSQRT_D, ST, ST)),
            M::Fadd
            | M::Faddp
            | M::Fiadd
            | M::Fsub
            | M::Fsubp
            | M::Fisub
            | M::Fsubr
            | M::Fsubrp
            | M::Fisubr
            | M::Fmul
            | M::Fmulp
            | M::Fimul
            | M::Fdiv
            | M::Fdivp
            | M::Fidiv
            | M::Fdivr
            | M::Fdivrp
            | M::Fidivr => self.x87_arithmetic(instr)?,
            M::Fcom
            | M::Fcomp
            | M::Fcompp
            | M::Ficom
            | M::Ficomp
            | M::Fucom
            | M::Fucomp
            | M::Fucompp
            | M::Ftst => self.x87_compare(instr)?,
            _ => return self.x87_extra(instr),
        }
        Ok(())
    }

    /// `into` = the exceptions raised since `FPSR` was last cleared, as the low
    /// six bits of `MXCSR` and of the x87 status word lay them out.
    ///
    /// SSE and x87 arithmetic both raise them here, and the hardware does not
    /// say which did: each unit's own word reports the other's as well.
    fn raised(&mut self, into: u32) {
        const U: u32 = 19;
        self.op(MRS_FPSR | T);
        self.op(asm::bitfield(true, Bitfield::Unsigned, into, T, 0, 0));
        self.op(asm::bitfield(true, Bitfield::Unsigned, U, T, 1, 4));
        self.op(asm::add_sub(true, false, false, into, into, U, 2));
        self.op(asm::bitfield(true, Bitfield::Unsigned, U, T, 7, 7));
        self.op(asm::add_sub(true, false, false, into, into, U, 1));
    }

    /// `A` = `MXCSR`.
    pub(super) fn mxcsr(&mut self) {
        self.raised(B);
        self.load_word(MXCSR, 0, A, MXCSR_RESET);
        self.op(asm::logic(true, Logic::Orr, A, A, B));
    }

    /// `A` = the x87 status word.
    pub(super) fn status_word(&mut self) {
        self.raised(B);
        self.load_word(WORDS, 0, A, 0);
        self.op(asm::logic(true, Logic::Orr, A, A, B));
    }

    /// `MXCSR` = `A`, which decides the rounding and the flushing of denormals.
    pub(super) fn set_mxcsr(&mut self) {
        const VALUE: u32 = 28;
        self.op(asm::mov(false, VALUE, A));
        // What was raised so far may be the x87 unit's.
        self.status_word();
        self.store_word(WORDS, 0, A, 0);
        self.op(MSR_FPSR | ZR);
        self.store_word(MXCSR, 0, VALUE, MXCSR_RESET);
        self.imm(B, FPCR_BASE);
        // `RC` (its bits the other way round), `FTZ` and `DAZ`.
        for (from, to) in [(13, 23), (14, 22), (15, 24), (6, 0)] {
            self.op(asm::bitfield(
                true,
                Bitfield::Unsigned,
                T,
                VALUE,
                from,
                from,
            ));
            self.op(asm::add_sub(true, false, false, B, B, T, to));
        }
        self.op(MSR_FPCR | B);
    }

    /// Before the x87 status word is replaced: what was raised so far stays
    /// visible in `MXCSR`, whose it may be.
    pub(super) fn leave_exceptions_to_mxcsr(&mut self) {
        self.mxcsr();
        self.store_word(MXCSR, 0, A, MXCSR_RESET);
        self.op(MSR_FPSR | ZR);
    }

    /// `register` = lane `lane` of `vector`, XOR `reset`.
    pub(super) fn load_word(&mut self, vector: u32, lane: u32, register: u32, reset: u64) {
        self.op(asm::ins_element(2, W, 0, vector, lane));
        self.op(two(FMOV_WS, register, W));
        if reset != 0 {
            asm::mov_imm(&mut self.code, T, reset);
            self.op(asm::logic(true, Logic::Eor, register, register, T));
        }
    }

    pub(super) fn store_word(&mut self, vector: u32, lane: u32, register: u32, reset: u64) {
        asm::mov_imm(&mut self.code, T, reset);
        self.op(asm::logic(true, Logic::Eor, T, register, T));
        self.op(asm::ins_from_gpr(2, vector, lane, T));
    }

    /// `fmov` chains: `st(0)` becomes `from`, the old `st(7)` is overwritten.
    pub(super) fn push_st(&mut self, from: u32) {
        for i in (1..8).rev() {
            self.op(two(FMOV_D, ST + i, ST + i - 1));
        }
        self.op(two(FMOV_D, ST, from));
    }

    /// The popped value becomes `st(7)`, as it stays in its physical slot.
    pub(super) fn pop_st(&mut self) {
        self.op(two(FMOV_D, W, ST));
        for i in 0..7 {
            self.op(two(FMOV_D, ST + i, ST + i + 1));
        }
        self.op(two(FMOV_D, ST + 7, W));
    }

    /// The `st(i)` a register form names besides `st(0)`: the greater of its
    /// stack operands, and 1 when it names none.
    pub(super) fn stack_index(instr: &Instruction) -> u32 {
        [instr.op0_register(), instr.op1_register()]
            .into_iter()
            .filter_map(st_of)
            .max()
            .unwrap_or(1)
    }

    /// `V` = the nearest double to the 80-bit number at `[PTR + offset]`, ties
    /// to even, as [`crate::exec`]'s conversion does it. In general registers
    /// and flag-free: the guest's flags are live across an x87 load. `PTR`
    /// stays.
    pub(super) fn load_extended(
        &mut self,
        instr: &Instruction,
        offset: i64,
    ) -> Result<(), TranslateError> {
        const SIGNIFICAND: u32 = A;
        const TOP: u32 = B;
        const BITS: u32 = 28;
        const E: u32 = 19;
        const U: u32 = 21;
        self.access(&beyond_pointer(offset), Size::X, true, SIGNIFICAND);
        self.access(&beyond_pointer(offset + 8), Size::H, true, TOP);
        let (sign, other) = (18, T);
        self.lsr_imm(sign, TOP, 15);
        self.lsl_imm(sign, sign, 63);
        self.op(asm::bitfield(true, Bitfield::Unsigned, E, TOP, 0, 14));
        // Infinity or NaN: an all-ones exponent, which one more makes bit 15.
        self.op(asm::add_sub_imm(true, false, false, other, E, 1));
        self.lsr_imm(other, other, 15);
        let finite = self.forward(asm::cbz(other));
        self.lsl_imm(U, SIGNIFICAND, 1);
        self.imm(BITS, 0x7ff0_0000_0000_0000);
        let infinity = self.forward(asm::cbz(U));
        self.imm(BITS, 0x7ff8_0000_0000_0000);
        self.lsr_imm(U, U, 12);
        self.op(asm::logic(true, Logic::Orr, BITS, BITS, U));
        self.land(instr, infinity)?;
        let special = self.forward(asm::B);
        self.land(instr, finite)?;
        self.op(asm::mov(true, BITS, ZR));
        let zero = self.forward(asm::cbz(SIGNIFICAND));
        // Normalise, then rebias: `E` = exponent - shift - 15360.
        self.op(asm::clz(U, SIGNIFICAND));
        self.op(asm::lslv(true, SIGNIFICAND, SIGNIFICAND, U));
        self.op(asm::add_sub(true, true, false, E, E, U, 0));
        self.imm(U, 15360);
        self.op(asm::add_sub(true, true, false, E, E, U, 0));
        // Too large: `E >= 0x7ff`, i.e. `E - 0x7ff` is not negative.
        self.op(asm::add_sub_imm(true, true, false, other, E, 0x7ff));
        self.lsr_imm(other, other, 63);
        let in_range = self.forward(asm::cbnz(other));
        self.imm(BITS, 0x7ff0_0000_0000_0000);
        let huge = self.forward(asm::B);
        self.land(instr, in_range)?;
        // `other` = bits to drop, `E` = what the exponent field starts from:
        // 11 and `E - 1` for a normal result (`E >= 1`), `12 - E` and 0 for a
        // denormal one.
        self.op(asm::add_sub_imm(true, true, false, other, E, 1));
        self.lsr_imm(other, other, 63);
        let normal = self.forward(asm::cbz(other));
        self.imm(other, 12);
        self.op(asm::add_sub(true, true, false, other, other, E, 0));
        self.op(asm::mov(true, E, ZR));
        let chosen = self.forward(asm::B);
        self.land(instr, normal)?;
        self.imm(other, 11);
        self.op(asm::add_sub_imm(true, true, false, E, E, 1));
        self.land(instr, chosen)?;
        // Past 64 dropped bits there is nothing left, not even to round.
        self.imm(U, 64);
        self.op(asm::add_sub(true, true, false, U, U, other, 0));
        self.lsr_imm(U, U, 63);
        let gone = self.forward(asm::cbnz(U));
        // Shift by one less first: the bit that falls out last is the guard,
        // and no shift here is by 64.
        self.op(asm::add_sub_imm(true, true, false, other, other, 1));
        self.op(asm::lsrv(true, U, SIGNIFICAND, other));
        // What lies below the guard bit, moved to the top.
        self.imm(TOP, 64);
        self.op(asm::add_sub(true, true, false, TOP, TOP, other, 0));
        self.op(asm::lslv(true, TOP, SIGNIFICAND, TOP));
        // `kept`, then round up if guard and (sticky or odd).
        self.lsr_imm(other, U, 1);
        let no_sticky = self.forward(asm::cbz(TOP));
        self.imm(TOP, 1);
        self.land(instr, no_sticky)?;
        self.op(asm::logic(true, Logic::Orr, TOP, TOP, other));
        self.op(asm::logic(true, Logic::And, TOP, TOP, U));
        self.op(asm::bitfield(true, Bitfield::Unsigned, TOP, TOP, 0, 0));
        self.op(asm::add_sub(true, false, false, other, other, TOP, 0));
        self.op(asm::add_sub(true, false, false, BITS, other, E, 52));
        self.land(instr, gone)?;
        self.land(instr, huge)?;
        self.land(instr, zero)?;
        self.land(instr, special)?;
        self.op(asm::logic(true, Logic::Orr, BITS, BITS, sign));
        self.op(two(FMOV_DX, V, BITS));
        Ok(())
    }

    /// Store the double in `from` at `[PTR + offset]` in the 80-bit format.
    /// Exact: nothing is rounded.
    pub(super) fn store_extended(
        &mut self,
        instr: &Instruction,
        from: u32,
        offset: i64,
    ) -> Result<(), TranslateError> {
        const BITS: u32 = A;
        const TOP: u32 = B;
        const SIGNIFICAND: u32 = 28;
        const E: u32 = 19;
        const U: u32 = 21;
        self.op(two(FMOV_XD, BITS, from));
        self.op(asm::bitfield(true, Bitfield::Unsigned, E, BITS, 52, 62));
        // The fraction where the 80-bit significand wants it, under the
        // integer bit.
        self.lsl_imm(SIGNIFICAND, BITS, 12);
        self.lsr_imm(SIGNIFICAND, SIGNIFICAND, 1);
        self.imm(U, 1 << 63);
        let denormal = self.forward(asm::cbz(E));
        self.op(asm::logic(true, Logic::Orr, SIGNIFICAND, SIGNIFICAND, U));
        // 0x7ff becomes 0x7fff, everything else is rebiased by 15360.
        self.imm(TOP, 0x7ff);
        self.op(asm::logic(true, Logic::Eor, TOP, TOP, E));
        let ordinary = self.forward(asm::cbnz(TOP));
        self.imm(E, 0x7fff);
        let special = self.forward(asm::B);
        self.land(instr, ordinary)?;
        self.imm(U, 15360);
        self.op(asm::add_sub(true, false, false, E, E, U, 0));
        let normal = self.forward(asm::B);
        self.land(instr, denormal)?;
        // Zero, or a double denormal, which is a normal 80-bit number.
        let zero = self.forward(asm::cbz(SIGNIFICAND));
        // The fraction is one bit lower than the shift count assumes.
        self.lsl_imm(SIGNIFICAND, SIGNIFICAND, 1);
        self.lsr_imm(SIGNIFICAND, SIGNIFICAND, 12);
        self.op(asm::clz(U, SIGNIFICAND));
        self.op(asm::lslv(true, SIGNIFICAND, SIGNIFICAND, U));
        self.imm(E, 15372);
        self.op(asm::add_sub(true, true, false, E, E, U, 0));
        self.land(instr, zero)?;
        self.land(instr, normal)?;
        self.land(instr, special)?;
        self.lsr_imm(TOP, BITS, 63);
        self.op(asm::add_sub(true, false, false, TOP, E, TOP, 15));
        self.access(&beyond_pointer(offset), Size::X, false, SIGNIFICAND);
        self.access(&beyond_pointer(offset + 8), Size::H, false, TOP);
        Ok(())
    }

    /// A `m32fp`/`m64fp` operand as a double in `into`.
    fn float_operand(&mut self, instr: &Instruction, into: u32) -> Result<(), TranslateError> {
        self.point(instr)?;
        match instr.memory_size().size() {
            4 => {
                self.access(&at_pointer(), Size::W, true, A);
                self.op(two(FMOV_SW, into, A));
                self.op(two(FCVT_DS, into, into));
            }
            8 => {
                self.access(&at_pointer(), Size::X, true, A);
                self.op(two(FMOV_DX, into, A));
            }
            _ => return Err(unsupported(instr)),
        }
        Ok(())
    }

    /// A signed integer memory operand, sign-extended into `A`.
    fn integer_operand(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        self.point(instr)?;
        let (size, top) = match instr.memory_size().size() {
            2 => (Size::H, 15),
            4 => (Size::W, 31),
            8 => (Size::X, 63),
            _ => return Err(unsupported(instr)),
        };
        self.access(&at_pointer(), size, true, A);
        self.op(asm::bitfield(true, Bitfield::Signed, A, A, 0, top));
        Ok(())
    }

    /// `V` = `st(0)` rounded to an integer as the control word's `RC` field
    /// (bits 10..11) says: nearest, down, up, toward zero. All are computed in
    /// turn and the right one kept, without touching the flags.
    pub(super) fn round_by_control(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        self.load_word(WORDS, 1, A, CONTROL_RESET);
        self.op(asm::bitfield(true, Bitfield::Unsigned, B, A, 10, 11));
        self.op(two(FRINTN, V, ST));
        for (code, round) in [(1_u32, FRINTM), (2, FRINTP), (3, FRINTZ)] {
            self.op(asm::add_sub_imm(true, true, false, T, B, code));
            let other = self.forward(asm::cbnz(T));
            self.op(two(round, V, ST));
            self.land(instr, other)?;
        }
        Ok(())
    }

    /// `A` = the integer in `V` as `width` bits; out of range, and for a NaN,
    /// x86's "integer indefinite".
    fn saturate_integer(&mut self, instr: &Instruction, width: u32) -> Result<(), TranslateError> {
        if !matches!(width, 16 | 32 | 64) {
            return Err(unsupported(instr));
        }
        // The 64-bit range check, which also turns a NaN into the indefinite.
        self.op(two(FRINT64Z, V, V));
        self.op(two(FCVTZS_XD, A, V));
        if width < 64 {
            // Back from `width` bits must give the same value.
            self.op(asm::bitfield(true, Bitfield::Signed, B, A, 0, width - 1));
            self.op(asm::logic(true, Logic::Eor, B, B, A));
            let fits = self.forward(asm::cbz(B));
            asm::mov_imm(&mut self.code, A, 1_u64 << (width - 1));
            self.land(instr, fits)?;
        }
        Ok(())
    }

    /// `[PTR]` = the low `width` bits of `A`.
    fn store_integer(&mut self, width: u32) {
        let size = match width {
            16 => Size::H,
            32 => Size::W,
            _ => Size::X,
        };
        self.access(&at_pointer(), size, false, A);
    }

    fn x87_arithmetic(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        use Mnemonic as M;
        let mnemonic = instr.mnemonic();
        let integer = matches!(
            mnemonic,
            M::Fiadd | M::Fisub | M::Fisubr | M::Fimul | M::Fidiv | M::Fidivr
        );
        let pops = matches!(
            mnemonic,
            M::Faddp | M::Fsubp | M::Fsubrp | M::Fmulp | M::Fdivp | M::Fdivrp
        );
        let operation = match mnemonic {
            M::Fadd | M::Faddp | M::Fiadd => asm::Float::Add,
            M::Fmul | M::Fmulp | M::Fimul => asm::Float::Mul,
            M::Fsub | M::Fsubp | M::Fisub | M::Fsubr | M::Fsubrp | M::Fisubr => asm::Float::Sub,
            _ => asm::Float::Div,
        };
        let reversed = matches!(
            mnemonic,
            M::Fsubr | M::Fsubrp | M::Fisubr | M::Fdivr | M::Fdivrp | M::Fidivr
        );
        let (destination, source) = if instr.op0_kind() == OpKind::Memory {
            if integer {
                self.integer_operand(instr)?;
                self.op(two(SCVTF_DX, V, A));
            } else {
                self.float_operand(instr, V)?;
            }
            (ST, V)
        } else {
            let i = Self::stack_index(instr);
            if instr.op0_register() == Register::ST0 {
                (ST, ST + i)
            } else {
                (ST + i, ST)
            }
        };
        let (left, right) = if reversed {
            (source, destination)
        } else {
            (destination, source)
        };
        // Into scratch first: a scalar operation keeps the upper bits of its
        // first source, which must not be the other operand's.
        self.op(asm::float(operation, W, left, right));
        self.op(two(FMOV_D, destination, W));
        if pops {
            self.pop_st();
        }
        Ok(())
    }

    /// `fcom` and its kin: `C0`, `C2`, `C3` of the status word, with the
    /// guest's own flags saved around the compare.
    fn x87_compare(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        use Mnemonic as M;
        let mnemonic = instr.mnemonic();
        let other = if mnemonic == M::Ftst {
            self.op(FMOV_ZERO | V);
            V
        } else if instr.op0_kind() == OpKind::Memory {
            if matches!(mnemonic, M::Ficom | M::Ficomp) {
                self.integer_operand(instr)?;
                self.op(two(SCVTF_DX, V, A));
            } else {
                self.float_operand(instr, V)?;
            }
            V
        } else {
            ST + Self::stack_index(instr)
        };
        self.op(asm::mrs_nzcv(B));
        self.op(FCMP_D | (other << 16) | (ST << 5));
        // After `fcmp`: `N` less, `Z` equal, `V` unordered.
        self.op(asm::cset(A, asm::Cond::Mi));
        self.op(asm::cset(T, asm::Cond::Vs));
        self.op(asm::logic(true, Logic::Orr, A, A, T));
        // `C0` is bit 8, `C2` bit 10, `C3` bit 14.
        self.op(asm::add_sub(true, false, false, A, ZR, A, 8));
        self.op(asm::add_sub(true, false, false, A, A, T, 10));
        self.op(asm::cset(PTR, asm::Cond::Eq));
        self.op(asm::logic(true, Logic::Orr, T, T, PTR));
        self.op(asm::add_sub(true, false, false, A, A, T, 14));
        // Saved `NZCV` is bits 31..28: rotate them to the low nibble.
        self.op(asm::rmif(B, 28, 0b1111));
        self.store_word(WORDS, 0, A, 0);
        match mnemonic {
            M::Fcomp | M::Ficomp | M::Fucomp => self.pop_st(),
            M::Fcompp | M::Fucompp => {
                self.pop_st();
                self.pop_st();
            }
            _ => {}
        }
        Ok(())
    }

    /// `syscall`: land on the fake-API slot for the SSN in `eax`.
    ///
    /// The slot VA carries the SSN into the session's existing host-stop
    /// channel (see [`crate::syscall`]), so translated code does not need an
    /// exit kind of its own: computing the slot and leaving with
    /// [`super::EXIT_LOOKUP`] is the same path `call <fake api>` already takes.
    ///
    /// `eax` pays for the address, and the handler writes the NTSTATUS back
    /// into `rax` before anything resumes. `rcx` receives the address after the
    /// `syscall` — what the instruction does — and the session reads it back as
    /// the point to resume at, so the stub's `ret` needs no help.
    fn syscall(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        // x17 = (eax & 0xfff) << 4: the SSN's offset inside the slot window.
        // `mov w17, w0` zero-extends, so a guest that leaves junk in the upper
        // half of RAX cannot address outside the window.
        self.op(asm::mov(false, VALUE, RAX));
        self.op(
            asm::logic_imm(true, asm::Logic::And, VALUE, VALUE, SYSCALL_SSN_MASK)
                .ok_or_else(|| unsupported(instr))?,
        );
        self.op(asm::bitfield(
            true,
            Bitfield::Unsigned,
            VALUE,
            VALUE,
            64 - 4,
            64 - 4 - 1,
        ));
        asm::mov_imm(&mut self.code, ADDR, syscall_slot_va(0));
        self.op(asm::add_sub(true, false, false, ADDR, ADDR, VALUE, 0));
        asm::mov_imm(&mut self.code, RCX, instr.next_ip());
        self.op(super::trap(super::EXIT_LOOKUP));
        Ok(())
    }

    /// Flag-free `cpuid` matching [`crate::exec::cpuid_leaf`].
    fn cpuid(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        // Snapshot input EAX (leaf) in `A`, ECX (subleaf) in `B`, zero RAX..RDX.
        self.op(asm::mov(false, A, 0));
        self.op(asm::mov(false, B, 1));
        for reg in 0..4 {
            self.op(asm::mov(true, reg, ZR));
        }
        let mut exits = Vec::with_capacity(5);
        for &(leaf, check_subleaf0) in &[
            (0_u32, false),
            (1, false),
            (7, true),
            (0x8000_0000, false),
            (0x8000_0001, false),
        ] {
            let (eax, ebx, ecx, edx) = crate::exec::cpuid_leaf(leaf, 0);
            if leaf == 0 {
                let skip = self.forward(asm::cbnz(A));
                self.emit_cpuid_regs(eax, ebx, ecx, edx);
                exits.push(self.forward(asm::B));
                self.land(instr, skip)?;
            } else {
                asm::mov_imm(&mut self.code, T, u64::from(leaf));
                self.op(asm::logic(true, Logic::Eor, T, A, T));
                if check_subleaf0 {
                    // Match only when `A == leaf && B == 0`.
                    self.op(asm::logic(true, Logic::Orr, T, T, B));
                }
                let skip = self.forward(asm::cbnz(T));
                self.emit_cpuid_regs(eax, ebx, ecx, edx);
                exits.push(self.forward(asm::B));
                self.land(instr, skip)?;
            }
        }
        for site in exits {
            self.land(instr, site)?;
        }
        Ok(())
    }

    fn emit_cpuid_regs(&mut self, eax: u32, ebx: u32, ecx: u32, edx: u32) {
        if eax != 0 {
            asm::mov_imm(&mut self.code, 0, u64::from(eax));
        }
        if ecx != 0 {
            asm::mov_imm(&mut self.code, 1, u64::from(ecx));
        }
        if edx != 0 {
            asm::mov_imm(&mut self.code, 2, u64::from(edx));
        }
        if ebx != 0 {
            asm::mov_imm(&mut self.code, 3, u64::from(ebx));
        }
    }
}
