//! Scalar double and 128-bit register moves. `xmm0`..`xmm15` are `v0`..`v15`.

use iced_x86::{Instruction, Mnemonic, OpKind, Register};

use super::asm::{self, Float, Size};
use super::int::{address, gpr};
use super::translate::{ADDR, AUX, Emitter, TranslateError, unsupported};

/// Scratch vector register.
const TEMP: u32 = 16;
/// Scratch vector register for a shuffle's byte indices, kept apart from
/// `TEMP` because the table being permuted may have been loaded into it.
const INDEX: u32 = 17;

fn xmm(instr: &Instruction, reg: Register) -> Result<u32, TranslateError> {
    match reg.number() {
        n @ 0..16 if reg.is_xmm() => Ok(n as u32),
        _ => Err(unsupported(instr)),
    }
}

impl Emitter {
    fn vector_access(
        &mut self,
        instr: &Instruction,
        bytes: u32,
        load: bool,
        rt: u32,
    ) -> Result<(), TranslateError> {
        let a = address(instr)?;
        let size = i64::from(bytes);
        let access = |at: u32, index: u32| {
            if bytes == 16 {
                asm::vector_mem(true, load, rt, at, index)
            } else {
                asm::scalar_mem(bytes.trailing_zeros(), load, rt, at, index)
            }
        };
        match (a.base, a.index) {
            // The guest's own base register, so the core can pair it with
            // neighbouring integer accesses.
            (Some(base), None) if a.disp >= 0 && a.disp % size == 0 && a.disp / size < 4096 => {
                self.op(access(base, (a.disp / size) as u32));
            }
            _ => {
                self.lea(&a, ADDR);
                self.op(access(ADDR, 0));
            }
        }
        Ok(())
    }

    /// The source operand as a register, loading a memory operand into `TEMP`.
    fn vector_source(&mut self, instr: &Instruction) -> Result<u32, TranslateError> {
        if instr.op1_kind() == OpKind::Memory {
            let bytes = if instr.memory_size().size() == 16 { 16 } else { 8 };
            self.vector_access(instr, bytes, true, TEMP)?;
            Ok(TEMP)
        } else {
            xmm(instr, instr.op1_register())
        }
    }

    /// `movd`, `movq`, `movss` and `movhps`: one family of register moves, told
    /// apart by how much of the destination each one writes.
    fn scalar_move(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let mnemonic = instr.mnemonic();
        // `movhps` is the only one that keeps the other half of its vector.
        let high_half = mnemonic == Mnemonic::Movhps;
        let bytes = if matches!(mnemonic, Mnemonic::Movq | Mnemonic::Movhps) {
            8
        } else {
            4
        };
        let to_vector = instr.op0_kind() == OpKind::Register && instr.op0_register().is_xmm();
        if high_half && instr.op0_kind() == OpKind::Register && !to_vector {
            return Err(unsupported(instr));
        }
        if instr.op0_kind() == OpKind::Memory {
            let src = xmm(instr, instr.op1_register())?;
            if high_half {
                self.op(asm::ins_element(3, TEMP, 0, src, 1));
                return self.vector_access(instr, bytes, false, TEMP);
            }
            return self.vector_access(instr, bytes, false, src);
        }
        if !to_vector {
            // `movd r32, xmm` / `movq r64, xmm`, which zero-extend.
            let (rd, _) = gpr(instr, instr.op0_register())?;
            let src = xmm(instr, instr.op1_register())?;
            self.op(if bytes == 8 {
                asm::fmov_to_gpr64(rd, src)
            } else {
                asm::fmov_to_gpr32(rd, src)
            });
            return Ok(());
        }
        let rd = xmm(instr, instr.op0_register())?;
        if instr.op1_kind() == OpKind::Memory {
            // A load clears the other half, except `movhps`, which keeps it.
            if high_half {
                self.vector_access(instr, bytes, true, TEMP)?;
                self.op(asm::ins_element(3, rd, 1, TEMP, 0));
                return Ok(());
            }
            return self.vector_access(instr, bytes, true, rd);
        }
        let src = instr.op1_register();
        if mnemonic == Mnemonic::Movss {
            let src = xmm(instr, src)?;
            self.op(asm::move_low_single(rd, src));
        } else if src.is_xmm() {
            let src = xmm(instr, src)?;
            self.op(asm::fmov_double(rd, src));
        } else {
            let (src, _) = gpr(instr, src)?;
            self.op(if bytes == 8 {
                asm::fmov_from_gpr64(rd, src)
            } else {
                asm::fmov_from_gpr32(rd, src)
            });
        }
        Ok(())
    }

    /// `pshufd`: four 32-bit lane selectors out of the immediate, as a byte
    /// index vector for `tbl`.
    fn pshufd(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let rd = xmm(instr, instr.op0_register())?;
        let src = self.vector_source(instr)?;
        let imm = instr.immediate8();
        let mut halves = [0_u64; 2];
        for lane in 0..4_u32 {
            let select = u32::from((imm >> (2 * lane)) & 3);
            for byte in 0..4_u32 {
                let index = u64::from(4 * select + byte);
                halves[(lane / 2) as usize] |= index << (8 * (4 * (lane % 2) + byte));
            }
        }
        asm::mov_imm(&mut self.code, AUX, halves[0]);
        self.op(asm::fmov_from_gpr64(INDEX, AUX));
        asm::mov_imm(&mut self.code, AUX, halves[1]);
        self.op(asm::ins_from_gpr(3, INDEX, 1, AUX));
        self.op(asm::tbl(rd, src, INDEX));
        Ok(())
    }

    /// `cvtsi2ss`: the 32-bit source, converted and dropped into the low lane,
    /// which keeps the rest of the destination like the x86 instruction.
    fn cvtsi2ss(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let rd = xmm(instr, instr.op0_register())?;
        let src = if instr.op1_kind() == OpKind::Memory {
            // A plain word load: the operand is an integer, and `w17` is the
            // same register as the `s17` the conversion writes.
            let a = address(instr)?;
            self.lea(&a, ADDR);
            self.op(asm::mem_unscaled(Size::W, true, INDEX, ADDR, 0));
            INDEX
        } else {
            gpr(instr, instr.op1_register())?.0
        };
        self.op(asm::scvtf_from_gpr32(INDEX, src));
        self.op(asm::ins_element(2, rd, 0, INDEX, 0));
        Ok(())
    }

    /// `cvttss2si`: truncate, with the out-of-range result x86 gives.
    fn cvttss2si(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let (rd, wide) = gpr(instr, instr.op0_register())?;
        let src = self.single_source(instr)?;
        self.op(asm::frint_to_int_range_single(wide, INDEX, src));
        self.op(asm::fcvtzs_single(wide, rd, INDEX));
        Ok(())
    }

    /// The low 32 bits of a single-precision source, loaded into `TEMP` when it
    /// is memory.
    fn single_source(&mut self, instr: &Instruction) -> Result<u32, TranslateError> {
        if instr.op1_kind() == OpKind::Memory {
            self.vector_access(instr, 4, true, TEMP)?;
            Ok(TEMP)
        } else {
            xmm(instr, instr.op1_register())
        }
    }

    pub(super) fn sse(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let mnemonic = instr.mnemonic();
        match mnemonic {
            Mnemonic::Movd | Mnemonic::Movq | Mnemonic::Movss | Mnemonic::Movhps => {
                return self.scalar_move(instr);
            }
            Mnemonic::Pshufd => return self.pshufd(instr),
            Mnemonic::Cvtsi2ss => return self.cvtsi2ss(instr),
            Mnemonic::Cvttss2si => return self.cvttss2si(instr),
            _ => {}
        }
        if mnemonic == Mnemonic::Cvttsd2si {
            let (rd, wide) = gpr(instr, instr.op0_register())?;
            let src = self.vector_source(instr)?;
            self.op(asm::frint_to_int_range(wide, TEMP, src));
            self.op(asm::fcvtzs(wide, rd, TEMP));
            return Ok(());
        }
        if instr.op0_kind() == OpKind::Memory {
            let src = xmm(instr, instr.op1_register())?;
            let bytes = match mnemonic {
                Mnemonic::Movsd => 8,
                Mnemonic::Movapd
                | Mnemonic::Movaps
                | Mnemonic::Movupd
                | Mnemonic::Movups
                | Mnemonic::Movdqa
                | Mnemonic::Movdqu => 16,
                _ => return Err(unsupported(instr)),
            };
            return self.vector_access(instr, bytes, false, src);
        }
        let rd = xmm(instr, instr.op0_register())?;
        match mnemonic {
            // A load clears the upper half; a register move keeps it.
            Mnemonic::Movsd if instr.op1_kind() == OpKind::Memory => {
                self.vector_access(instr, 8, true, rd)?;
            }
            Mnemonic::Movsd => {
                let src = xmm(instr, instr.op1_register())?;
                self.op(asm::move_low_double(rd, src));
            }
            Mnemonic::Movapd
            | Mnemonic::Movaps
            | Mnemonic::Movupd
            | Mnemonic::Movups
            | Mnemonic::Movdqa
            | Mnemonic::Movdqu => {
                if instr.op1_kind() == OpKind::Memory {
                    self.vector_access(instr, 16, true, rd)?;
                } else {
                    let src = xmm(instr, instr.op1_register())?;
                    self.op(asm::vector_mov(rd, src));
                }
            }
            Mnemonic::Pxor | Mnemonic::Xorpd | Mnemonic::Xorps => {
                let src = self.vector_source(instr)?;
                self.op(asm::vector_eor(rd, rd, src));
            }
            // Integer lanes: `paddd` is `add v.4s`, and the lane width is the
            // suffix.
            Mnemonic::Paddb | Mnemonic::Paddw | Mnemonic::Paddd | Mnemonic::Paddq => {
                let size = match mnemonic {
                    Mnemonic::Paddb => 0,
                    Mnemonic::Paddw => 1,
                    Mnemonic::Paddd => 2,
                    _ => 3,
                };
                let src = self.vector_source(instr)?;
                self.op(asm::vector_add(true, size, rd, rd, src));
            }
            Mnemonic::Comisd | Mnemonic::Ucomisd => {
                let src = self.vector_source(instr)?;
                self.op(asm::fcmp(rd, src));
                self.op(asm::AXFLAG);
            }
            _ => {
                let (op, single) = match mnemonic {
                    Mnemonic::Addsd => (Float::Add, false),
                    Mnemonic::Subsd => (Float::Sub, false),
                    Mnemonic::Mulsd => (Float::Mul, false),
                    Mnemonic::Divsd => (Float::Div, false),
                    Mnemonic::Divss => (Float::Div, true),
                    _ => return Err(unsupported(instr)),
                };
                if single {
                    let src = self.single_source(instr)?;
                    self.op(asm::float32(op, rd, rd, src));
                } else {
                    let src = self.vector_source(instr)?;
                    self.op(asm::float(op, rd, rd, src));
                }
            }
        }
        Ok(())
    }
}
