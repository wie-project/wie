//! MMX. `mm(n)` is the low 64 bits of `v24 + n`; what is above them is nobody's.
//!
//! The interpreter keeps `mm(n)` in physical x87 register `n` and resets the top
//! of stack, which in the translator's rotating layout ([`super::state`]) is
//! `st(n)`.
//!
//! Almost every form is the low half of its `xmm` namesake, so [`Emitter::mmx`]
//! runs that lowering on the `mm` registers. The ones that mix the two operands
//! across a lane differ: the packs and the horizontal sums read the pair as one
//! 128-bit row, and the high unpacks are the upper half of the low one.

use iced_x86::{Instruction, Mnemonic, OpKind, Register};

use super::asm::{self, Size, ZR};
use super::flags::LiveFlags;
use super::state::{ST, WORDS};
use super::translate::{AUX, Emitter, SEG, TranslateError, unsupported};
use super::vex::{HI_DST, HI_SRC, legacy_code};

const A: u32 = 26;
/// Holds a byte mask's address, out of reach of [`Emitter::access`].
const PTR: u32 = 29;
const RDI: u32 = 7;

const FMOV_D: u32 = 0x1E60_4000;
const FMOV_SW: u32 = 0x1E27_0000;
const FMOV_WS: u32 = 0x1E26_0000;
const FMOV_DX: u32 = 0x9E67_0000;
const FMOV_XD: u32 = 0x9E66_0000;
const ZIP2_2S: u32 = 0x0E80_7800;
const ZIP1_2D: u32 = 0x4EC0_3800;
const DUP_2D_0: u32 = 0x4E08_0400;
const SCVTF_2S: u32 = 0x0E21_D800;
const FRINT32X_2S: u32 = 0x2E21_E800;
const FRINT32Z_2S: u32 = 0x0E21_E800;
const FCVTZS_2S: u32 = 0x0EA1_B800;

fn two(base: u32, rd: u32, rn: u32) -> u32 {
    base | (rn << 5) | rd
}

/// Whether `instr` is one for [`Emitter::mmx`].
pub(super) fn is_mmx(instr: &Instruction) -> bool {
    use Mnemonic as M;
    // The conversions name no `mm` register when they read memory.
    matches!(
        instr.mnemonic(),
        M::Emms | M::Femms | M::Cvtpi2ps | M::Cvtpi2pd
    ) || (0..instr.op_count())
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
    pub(super) fn mmx(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        use Mnemonic as M;
        match instr.mnemonic() {
            M::Emms | M::Femms => {
                self.op(asm::mov(true, A, ZR));
                self.store_word(WORDS, 0, A, 0);
                Ok(())
            }
            M::Movd => self.mmx_move(instr, 4),
            M::Movq | M::Movntq => self.mmx_move(instr, 8),
            M::Movq2dq | M::Movdq2q => {
                let dest = self.mmx_operand(instr, 0)?;
                let source = self.mmx_operand(instr, 1)?;
                self.op(two(FMOV_D, dest, source));
                Ok(())
            }
            M::Cvtpi2ps | M::Cvtpi2pd | M::Cvtps2pi | M::Cvttps2pi | M::Cvtpd2pi | M::Cvttpd2pi => {
                self.mmx_convert(instr, flags_live)
            }
            M::Maskmovq => {
                let data = self.mmx_operand(instr, 1)?;
                let mask = self.mmx_operand(instr, 2)?;
                self.masked_bytes(instr, data, mask, 8)
            }
            _ => self.mmx_by_twin(instr, flags_live),
        }
    }

    /// The register of a vector operand, or the scratch one its memory was
    /// loaded into.
    fn mmx_operand(&mut self, instr: &Instruction, operand: u32) -> Result<u32, TranslateError> {
        match instr.op_kind(operand) {
            OpKind::Memory => {
                let bytes = u32::try_from(instr.memory_size().size()).unwrap_or(0);
                if !matches!(bytes, 4 | 8 | 16) {
                    return Err(unsupported(instr));
                }
                self.vector_access(instr, bytes, true, HI_SRC)?;
                Ok(HI_SRC)
            }
            OpKind::Register => match mm(instr, operand) {
                Some(register) => Ok(register),
                None => super::sse::xmm(instr, instr.op_register(operand)),
            },
            _ => Err(unsupported(instr)),
        }
    }

    /// Everything that is its `xmm` namesake on 64 bits.
    fn mmx_by_twin(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        use Mnemonic as M;
        let mnemonic = instr.mnemonic();
        let name = match mnemonic {
            // Four words are the low half of eight.
            M::Pshufw => "Pshuflw_xmm_xmmm128_imm8".to_owned(),
            M::Punpckhbw => "Punpcklbw_xmm_xmmm128".to_owned(),
            M::Punpckhwd => "Punpcklwd_xmm_xmmm128".to_owned(),
            _ => format!("{:?}", instr.code())
                .replace("_mmm64", "_xmmm128")
                .replace("_mmm32", "_xmmm128")
                .replace("_mm", "_xmm"),
        };
        let mut twin = *instr;
        twin.set_code(legacy_code(&name).ok_or_else(|| unsupported(instr))?);
        // `xmm0` and `xmm1` are the placeholders `on_registers` renames.
        let dest = mm(instr, 0);
        if dest.is_some() {
            twin.set_op0_register(Register::XMM0);
        }
        // `pinsrw`'s word and a shift's count byte are not vectors.
        let source = if mm(instr, 1).is_some()
            || (instr.op1_kind() == OpKind::Memory && mnemonic != M::Pinsrw)
        {
            let source = self.mmx_operand(instr, 1)?;
            twin.set_op1_kind(OpKind::Register);
            twin.set_op1_register(Register::XMM1);
            Some(source)
        } else {
            None
        };
        let Some(dest) = dest else {
            // Into a general register: `pmovmskb` and `pextrw`.
            let source = source.ok_or_else(|| unsupported(instr))?;
            if mnemonic == M::Pextrw {
                twin.set_immediate8(instr.immediate8() & 3);
            }
            self.op(two(FMOV_D, HI_SRC, source));
            return self.on_registers(&twin, [HI_DST, HI_SRC], flags_live);
        };
        let Some(source) = source else {
            if mnemonic == M::Pinsrw {
                twin.set_immediate8(instr.immediate8() & 3);
            }
            return self.on_registers(&twin, [dest, HI_SRC], flags_live);
        };
        let row = |low: u32, high: u32| ZIP1_2D | (high << 16) | (low << 5) | HI_DST;
        match mnemonic {
            M::Punpckhdq => self.op(ZIP2_2S | (source << 16) | (dest << 5) | dest),
            M::Punpckhbw | M::Punpckhwd => {
                self.op(asm::vector_mov(HI_DST, dest));
                self.on_registers(&twin, [HI_DST, source], flags_live)?;
                self.op(asm::ins_element(3, dest, 0, HI_DST, 1));
            }
            M::Packsswb
            | M::Packssdw
            | M::Packuswb
            | M::Phaddw
            | M::Phaddd
            | M::Phaddsw
            | M::Phsubw
            | M::Phsubd
            | M::Phsubsw => {
                self.op(row(dest, source));
                self.on_registers(&twin, [HI_DST, HI_DST], flags_live)?;
                self.op(two(FMOV_D, dest, HI_DST));
            }
            M::Palignr => {
                let bytes = u32::from(instr.immediate8());
                if bytes < 16 {
                    self.op(row(source, dest));
                    self.op(asm::vector_movi(HI_SRC, 0));
                    self.op(asm::vector_ext(dest, HI_DST, HI_SRC, bytes));
                } else {
                    self.op(asm::vector_movi(dest, 0));
                }
            }
            M::Pshufb => {
                // Three index bits count here and four there: with the eight
                // bytes twice over, the fourth makes no difference.
                self.op(two(DUP_2D_0, HI_DST, dest));
                self.on_registers(&twin, [HI_DST, source], flags_live)?;
                self.op(two(FMOV_D, dest, HI_DST));
            }
            _ => return self.on_registers(&twin, [dest, source], flags_live),
        }
        Ok(())
    }

    /// Between two integers in an `mm` and two floats in an `xmm`. The singles
    /// take the 64-bit vector forms: what is above them must raise nothing.
    fn mmx_convert(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        use Mnemonic as M;
        let dest = self.mmx_operand(instr, 0)?;
        let source = self.mmx_operand(instr, 1)?;
        let code = match instr.mnemonic() {
            M::Cvtpi2ps => {
                self.op(two(SCVTF_2S, HI_DST, source));
                self.op(asm::ins_element(3, dest, 0, HI_DST, 0));
                return Ok(());
            }
            M::Cvtps2pi | M::Cvttps2pi => {
                let round = if instr.mnemonic() == M::Cvtps2pi {
                    FRINT32X_2S
                } else {
                    FRINT32Z_2S
                };
                self.op(two(round, HI_DST, source));
                self.op(two(FCVTZS_2S, dest, HI_DST));
                return Ok(());
            }
            M::Cvtpi2pd => iced_x86::Code::Cvtdq2pd_xmm_xmmm64,
            M::Cvtpd2pi => iced_x86::Code::Cvtpd2dq_xmm_xmmm128,
            _ => iced_x86::Code::Cvttpd2dq_xmm_xmmm128,
        };
        let mut twin = *instr;
        twin.set_code(code);
        twin.set_op0_register(Register::XMM0);
        twin.set_op1_kind(OpKind::Register);
        twin.set_op1_register(Register::XMM1);
        self.on_registers(&twin, [dest, source], flags_live)
    }

    /// Store at `[rdi]` the bytes of `data` whose `mask` byte has its top bit
    /// set. One store per byte, so the others are neither read nor written.
    pub(super) fn masked_bytes(
        &mut self,
        instr: &Instruction,
        data: u32,
        mask: u32,
        count: u32,
    ) -> Result<(), TranslateError> {
        self.op(asm::mov(instr.op0_kind() != OpKind::MemorySegEDI, PTR, RDI));
        if matches!(instr.segment_prefix(), Register::FS | Register::GS) {
            self.add(PTR, PTR, SEG);
        }
        for byte in 0..count {
            // `umov w, v.b[byte]`.
            let read = |vector: u32| 0x0E00_3C00 | (((byte << 1) | 1) << 16) | (vector << 5) | AUX;
            self.op(read(mask));
            let skip = self.forward(asm::tbz(AUX, 7));
            self.op(read(data));
            self.op(asm::mem_unscaled(Size::B, false, AUX, PTR, byte as i32));
            self.land(instr, skip)?;
        }
        Ok(())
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
