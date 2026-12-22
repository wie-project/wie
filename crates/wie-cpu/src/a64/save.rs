//! The instructions that save and restore the whole floating-point state:
//! `fnstenv`, `fnsave`, `fxsave`, `xsave` and what undoes them.
//!
//! The model has no x87 tags, instruction pointers or stack index to save, so
//! those fields are written as constants and ignored when read back, as
//! [`crate::exec`] does.

use iced_x86::{Instruction, Mnemonic};

use super::asm::{self, Bitfield, Logic, Size, ZR};
use super::state::{CONTROL_RESET, ST, WORDS, beyond_pointer};
use super::translate::{Emitter, RAX, TranslateError, unsupported};

const A: u32 = 26;
const B: u32 = 27;
const C: u32 = 28;
const PTR: u32 = 29;
const T: u32 = 17;
/// Scratch vector registers: what `load_extended` leaves its result in, and
/// one for a `ymm` upper half.
const V: u32 = 16;
const HI: u32 = 22;
const FMOV_D: u32 = 0x1E60_4000;

/// Bits of the component mask in `eax`.
const X87_BIT: u32 = 0;
const SSE_BIT: u32 = 1;
const AVX_BIT: u32 = 2;
/// Offsets in the `fxsave` image and what `xsave` puts behind it.
const MXCSR_AT: i64 = 24;
const ST_AT: i64 = 32;
const XMM_AT: u32 = 160;
const XSTATE_BV_AT: i64 = 512;
const YMM_AT: u32 = 576;
const FXSAVE_BYTES: i64 = 512;
const XSAVE_BYTES: i64 = 832;
/// `fnstenv`'s image, which `fnsave` puts the registers behind.
const ENVIRONMENT: i64 = 28;
const FNSAVE_BYTES: i64 = 108;
/// The status word without its stack index.
const SW_MASK: u64 = 0xc7ff;

impl Emitter {
    pub(super) fn save_state(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        use Mnemonic as M;
        self.point(instr)?;
        match instr.mnemonic() {
            M::Fnstenv | M::Fstenv => {
                self.store_environment();
                // Storing the environment also masks every exception.
                self.load_word(WORDS, 1, A, CONTROL_RESET);
                self.imm(B, 0x3f);
                self.op(asm::logic(true, Logic::Orr, A, A, B));
                self.store_word(WORDS, 1, A, CONTROL_RESET);
            }
            M::Fnsave | M::Fsave => {
                self.store_environment();
                self.store_stack(instr, ENVIRONMENT, 10)?;
                self.leave_exceptions_to_mxcsr();
                self.op(asm::vector_movi(WORDS, 0));
            }
            M::Fldenv => {
                self.probe_end(ENVIRONMENT);
                self.load_environment(0, 4);
            }
            M::Frstor => {
                self.probe_end(FNSAVE_BYTES);
                self.load_environment(0, 4);
                self.load_stack(instr, ENVIRONMENT, 10)?;
            }
            M::Fxsave | M::Fxsave64 => {
                self.store_x87(instr)?;
                self.store_mxcsr();
                self.xmm_file(false);
            }
            M::Fxrstor | M::Fxrstor64 => {
                self.probe_end(FXSAVE_BYTES);
                self.load_x87(instr)?;
                self.load_mxcsr();
                self.xmm_file(true);
            }
            M::Xsave | M::Xsave64 | M::Xsaveopt | M::Xsaveopt64 => self.xsave(instr)?,
            M::Xrstor | M::Xrstor64 => self.xrstor(instr)?,
            _ => return Err(unsupported(instr)),
        }
        Ok(())
    }

    /// Read the last bytes of a `bytes`-long operand, so that a fault on its
    /// second page comes before anything is loaded.
    fn probe_end(&mut self, bytes: i64) {
        self.access(&beyond_pointer(bytes - 8), Size::X, true, A);
    }

    /// The upper half of each control word is reserved and reads as ones.
    fn store_environment(&mut self) {
        self.status_word();
        self.op(asm::mov(true, C, A));
        self.load_word(WORDS, 1, A, CONTROL_RESET);
        self.imm(B, 0xffff_0000);
        for register in [A, C] {
            self.op(asm::logic(true, Logic::Orr, register, register, B));
        }
        self.access(&beyond_pointer(0), Size::W, false, A);
        self.access(&beyond_pointer(4), Size::W, false, C);
        self.imm(A, 0xffff_ffff);
        self.access(&beyond_pointer(8), Size::W, false, A);
        for offset in [12, 16, 20] {
            self.access(&beyond_pointer(offset), Size::W, false, ZR);
        }
        self.access(&beyond_pointer(24), Size::W, false, B);
    }

    /// The control word from offset `control`, the status word from `status`.
    fn load_environment(&mut self, control: i64, status: i64) {
        self.leave_exceptions_to_mxcsr();
        self.access(&beyond_pointer(control), Size::H, true, A);
        self.store_word(WORDS, 1, A, CONTROL_RESET);
        self.access(&beyond_pointer(status), Size::H, true, A);
        self.imm(B, SW_MASK);
        self.op(asm::logic(true, Logic::And, A, A, B));
        self.store_word(WORDS, 0, A, 0);
    }

    fn store_stack(
        &mut self,
        instr: &Instruction,
        at: i64,
        stride: i64,
    ) -> Result<(), TranslateError> {
        for i in 0..8_u32 {
            self.store_extended(instr, ST + i, at + stride * i64::from(i))?;
        }
        Ok(())
    }

    fn load_stack(
        &mut self,
        instr: &Instruction,
        at: i64,
        stride: i64,
    ) -> Result<(), TranslateError> {
        for i in 0..8_u32 {
            self.load_extended(instr, at + stride * i64::from(i))?;
            self.op(FMOV_D | (V << 5) | (ST + i));
        }
        Ok(())
    }

    /// The x87 part of the `fxsave` image: control and status words, abridged
    /// tags (all in use), zero pointers, and the stack.
    fn store_x87(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        self.status_word();
        self.op(asm::mov(true, C, A));
        self.load_word(WORDS, 1, A, CONTROL_RESET);
        self.op(asm::add_sub(true, false, false, A, A, C, 16));
        self.imm(B, 0xff);
        self.op(asm::add_sub(true, false, false, A, A, B, 32));
        self.access(&beyond_pointer(0), Size::X, false, A);
        self.access(&beyond_pointer(8), Size::X, false, ZR);
        self.access(&beyond_pointer(16), Size::X, false, ZR);
        self.store_stack(instr, ST_AT, 16)
    }

    fn load_x87(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        self.load_environment(0, 2);
        self.load_stack(instr, ST_AT, 16)
    }

    /// `MXCSR` and the mask of the bits it has.
    fn store_mxcsr(&mut self) {
        self.mxcsr();
        self.imm(B, 0xffff);
        self.op(asm::add_sub(true, false, false, A, A, B, 32));
        self.access(&beyond_pointer(MXCSR_AT), Size::X, false, A);
    }

    fn load_mxcsr(&mut self) {
        self.access(&beyond_pointer(MXCSR_AT), Size::W, true, A);
        self.set_mxcsr();
    }

    fn xmm_file(&mut self, load: bool) {
        self.guard(Some(PTR), 16, load);
        for i in 0..16 {
            self.op(asm::vector_mem(true, load, i, PTR, XMM_AT / 16 + i));
        }
    }

    fn ymm_file(&mut self, load: bool) {
        self.guard(Some(PTR), 16, load);
        self.ymm_page();
        for i in 0..16 {
            let memory = asm::vector_mem(true, load, HI, PTR, YMM_AT / 16 + i);
            if load {
                self.op(memory);
                self.ymm_slot(false, HI, i);
            } else {
                self.ymm_slot(true, HI, i);
                self.op(memory);
            }
        }
    }

    /// Skip what follows, up to [`Emitter::land`], unless `eax` asks for it.
    fn unless_asked(&mut self, bit: u32) -> usize {
        self.forward(asm::tbz(RAX, bit))
    }

    /// Skip what follows when `eax` asks for neither half of the registers
    /// `MXCSR` goes with.
    fn unless_vectors(&mut self) -> usize {
        self.op(asm::bitfield(
            true,
            Bitfield::Unsigned,
            T,
            RAX,
            SSE_BIT,
            AVX_BIT,
        ));
        self.forward(asm::cbz(T))
    }

    fn xsave(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let skip = self.unless_asked(X87_BIT);
        self.store_x87(instr)?;
        self.land(instr, skip)?;
        let skip = self.unless_vectors();
        self.store_mxcsr();
        self.land(instr, skip)?;
        let skip = self.unless_asked(SSE_BIT);
        self.xmm_file(false);
        self.land(instr, skip)?;
        let skip = self.unless_asked(AVX_BIT);
        self.ymm_file(false);
        self.land(instr, skip)?;
        self.access(&beyond_pointer(XSTATE_BV_AT), Size::X, true, A);
        self.op(asm::bitfield(
            true,
            Bitfield::Unsigned,
            B,
            RAX,
            X87_BIT,
            AVX_BIT,
        ));
        self.op(asm::logic(true, Logic::Orr, A, A, B));
        self.access(&beyond_pointer(XSTATE_BV_AT), Size::X, false, A);
        Ok(())
    }

    /// A part asked for that the image does not hold is reset.
    fn xrstor(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        self.probe_end(XSAVE_BYTES);
        for bit in [X87_BIT, SSE_BIT, AVX_BIT] {
            if bit == SSE_BIT {
                let skip = self.unless_vectors();
                self.load_mxcsr();
                self.land(instr, skip)?;
            }
            let skip = self.unless_asked(bit);
            self.access(&beyond_pointer(XSTATE_BV_AT), Size::X, true, A);
            let absent = self.forward(asm::tbz(A, bit));
            match bit {
                X87_BIT => self.load_x87(instr)?,
                SSE_BIT => self.xmm_file(true),
                _ => self.ymm_file(true),
            }
            let loaded = self.forward(asm::B);
            self.land(instr, absent)?;
            match bit {
                X87_BIT => {
                    self.leave_exceptions_to_mxcsr();
                    self.op(asm::vector_movi(WORDS, 0));
                    for i in 0..8 {
                        self.op(asm::vector_movi(ST + i, 0));
                    }
                }
                SSE_BIT => {
                    for i in 0..16 {
                        self.op(asm::vector_movi(i, 0));
                    }
                }
                _ => self.zero_all_ymm_hi(),
            }
            self.land(instr, loaded)?;
            self.land(instr, skip)?;
        }
        Ok(())
    }
}
