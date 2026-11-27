//! Scalar double and 128-bit register moves. `xmm0`..`xmm15` are `v0`..`v15`.

use iced_x86::{Instruction, Mnemonic, OpKind, Register};

use super::asm::{self, Float};
use super::int::{address, gpr};
use super::translate::{ADDR, Emitter, TranslateError, unsupported};

/// Scratch vector register.
const TEMP: u32 = 16;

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
        quad: bool,
        load: bool,
        rt: u32,
    ) -> Result<(), TranslateError> {
        let a = address(instr)?;
        let size = if quad { 16 } else { 8 };
        match (a.base, a.index) {
            // The guest's own base register, so the core can pair it with
            // neighbouring integer accesses.
            (Some(base), None) if a.disp >= 0 && a.disp % size == 0 && a.disp / size < 4096 => {
                self.op(asm::vector_mem(
                    quad,
                    load,
                    rt,
                    base,
                    (a.disp / size) as u32,
                ));
            }
            _ => {
                self.lea(&a, ADDR);
                self.op(asm::vector_mem(quad, load, rt, ADDR, 0));
            }
        }
        Ok(())
    }

    /// The source operand as a register, loading a memory operand into `TEMP`.
    fn vector_source(&mut self, instr: &Instruction) -> Result<u32, TranslateError> {
        if instr.op1_kind() == OpKind::Memory {
            let quad = instr.memory_size().size() == 16;
            self.vector_access(instr, quad, true, TEMP)?;
            Ok(TEMP)
        } else {
            xmm(instr, instr.op1_register())
        }
    }

    pub(super) fn sse(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let mnemonic = instr.mnemonic();
        if mnemonic == Mnemonic::Cvttsd2si {
            let (rd, wide) = gpr(instr, instr.op0_register())?;
            let src = self.vector_source(instr)?;
            self.op(asm::frint_to_int_range(wide, TEMP, src));
            self.op(asm::fcvtzs(wide, rd, TEMP));
            return Ok(());
        }
        if instr.op0_kind() == OpKind::Memory {
            let src = xmm(instr, instr.op1_register())?;
            let quad = match mnemonic {
                Mnemonic::Movsd => false,
                Mnemonic::Movapd | Mnemonic::Movaps | Mnemonic::Movupd | Mnemonic::Movups => true,
                _ => return Err(unsupported(instr)),
            };
            return self.vector_access(instr, quad, false, src);
        }
        let rd = xmm(instr, instr.op0_register())?;
        match mnemonic {
            // A load clears the upper half; a register move keeps it.
            Mnemonic::Movsd if instr.op1_kind() == OpKind::Memory => {
                self.vector_access(instr, false, true, rd)?;
            }
            Mnemonic::Movsd => {
                let src = xmm(instr, instr.op1_register())?;
                self.op(asm::move_low_double(rd, src));
            }
            Mnemonic::Movapd | Mnemonic::Movaps | Mnemonic::Movupd | Mnemonic::Movups => {
                if instr.op1_kind() == OpKind::Memory {
                    self.vector_access(instr, true, true, rd)?;
                } else {
                    let src = xmm(instr, instr.op1_register())?;
                    self.op(asm::vector_mov(rd, src));
                }
            }
            Mnemonic::Pxor | Mnemonic::Xorpd | Mnemonic::Xorps => {
                let src = self.vector_source(instr)?;
                self.op(asm::vector_eor(rd, rd, src));
            }
            Mnemonic::Comisd | Mnemonic::Ucomisd => {
                let src = self.vector_source(instr)?;
                self.op(asm::fcmp(rd, src));
                self.op(asm::AXFLAG);
            }
            _ => {
                let op = match mnemonic {
                    Mnemonic::Addsd => Float::Add,
                    Mnemonic::Subsd => Float::Sub,
                    Mnemonic::Mulsd => Float::Mul,
                    Mnemonic::Divsd => Float::Div,
                    _ => return Err(unsupported(instr)),
                };
                let src = self.vector_source(instr)?;
                self.op(asm::float(op, rd, rd, src));
            }
        }
        Ok(())
    }
}
