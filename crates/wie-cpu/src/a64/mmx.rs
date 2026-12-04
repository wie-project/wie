//! The MMX forms found in DOOM Retro's binaries: `movd`, `movq`, `punpckhdq`
//! and `emms`/`femms`.
//!
//! `mm(n)` is the low 64 bits of `v24 + n`. The interpreter keeps `mm(n)` in
//! physical x87 register `n` and resets the top of stack, which in the
//! translator's rotating layout ([`super::state`]) is `st(n)`.

use iced_x86::{Instruction, Mnemonic, OpKind, Register};

use super::asm::{self, ZR};
use super::state::{ST, WORDS};
use super::translate::{Emitter, TranslateError, unsupported};

/// Scratch vector register a memory operand is loaded into.
const MEMORY: u32 = 16;
const A: u32 = 26;

const FMOV_D: u32 = 0x1E60_4000;
const FMOV_SW: u32 = 0x1E27_0000;
const FMOV_WS: u32 = 0x1E26_0000;
const FMOV_DX: u32 = 0x9E67_0000;
const FMOV_XD: u32 = 0x9E66_0000;
const ZIP2_2S: u32 = 0x0E80_7800;

/// Whether `instr` is one for [`Emitter::mmx`].
pub(super) fn is_mmx(instr: &Instruction) -> bool {
    matches!(instr.mnemonic(), Mnemonic::Emms | Mnemonic::Femms)
        || (0..instr.op_count())
            .any(|i| instr.op_kind(i) == OpKind::Register && instr.op_register(i).is_mm())
}

/// The NEON register of an `mm` operand.
fn mm(instr: &Instruction, operand: u32) -> Option<u32> {
    let reg = instr.op_register(operand);
    (instr.op_kind(operand) == OpKind::Register && reg.is_mm()).then(|| ST + reg.number() as u32)
}

fn general(instr: &Instruction, operand: u32) -> Result<u32, TranslateError> {
    let reg: Register = instr.op_register(operand);
    if instr.op_kind(operand) == OpKind::Register && (reg.is_gpr32() || reg.is_gpr64()) {
        Ok(reg.full_register().number() as u32)
    } else {
        Err(unsupported(instr))
    }
}

impl Emitter {
    pub(super) fn mmx(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        use Mnemonic as M;
        match instr.mnemonic() {
            M::Emms | M::Femms => {
                self.op(asm::mov(true, A, ZR));
                self.store_word(WORDS, 0, A, 0);
                Ok(())
            }
            M::Movd => self.mmx_move(instr, 4),
            M::Movq => self.mmx_move(instr, 8),
            M::Punpckhdq => {
                let dest = mm(instr, 0).ok_or_else(|| unsupported(instr))?;
                let source = match mm(instr, 1) {
                    Some(register) => register,
                    None => {
                        self.vector_access(instr, 8, true, MEMORY)?;
                        MEMORY
                    }
                };
                self.op(ZIP2_2S | (source << 16) | (dest << 5) | dest);
                Ok(())
            }
            _ => Err(unsupported(instr)),
        }
    }

    /// `movd`/`movq` into, out of, or between `mm` registers. A load or a
    /// narrower source clears the rest of the register.
    fn mmx_move(&mut self, instr: &Instruction, bytes: u32) -> Result<(), TranslateError> {
        let wide = bytes == 8;
        match (mm(instr, 0), mm(instr, 1)) {
            (Some(dest), Some(source)) => self.op(FMOV_D | (source << 5) | dest),
            (Some(dest), None) if instr.op1_kind() == OpKind::Memory => {
                self.vector_access(instr, bytes, true, dest)?;
            }
            (Some(dest), None) => {
                let from = general(instr, 1)?;
                let base = if wide { FMOV_DX } else { FMOV_SW };
                self.op(base | (from << 5) | dest);
            }
            (None, Some(source)) if instr.op0_kind() == OpKind::Memory => {
                self.vector_access(instr, bytes, false, source)?;
            }
            (None, Some(source)) => {
                let to = general(instr, 0)?;
                let base = if wide { FMOV_XD } else { FMOV_WS };
                self.op(base | (source << 5) | to);
            }
            (None, None) => return Err(unsupported(instr)),
        }
        Ok(())
    }
}
