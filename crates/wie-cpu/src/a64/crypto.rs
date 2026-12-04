//! Hardware-accelerated AES-NI, PCLMULQDQ, and SHA-256 lowerings using
//! ARMv8 `FEAT_AES`, `FEAT_PMULL`, and `FEAT_SHA256`.

use iced_x86::{Instruction, Mnemonic, OpKind};

use super::asm::{self, Logic};
use super::translate::{AUX, Emitter, IMM, TranslateError, unsupported};

const TEMP: u32 = 16;
const SCRATCH: u32 = 17;
const WORK: u32 = 18;

// Verified ARMv8 Crypto encodings.
const AESE: u32 = 0x4E28_4800; // aese v0.16b, v0.16b
const AESD: u32 = 0x4E28_5800; // aesd v0.16b, v0.16b
const AESMC: u32 = 0x4E28_6800; // aesmc v0.16b, v0.16b
const AESIMC: u32 = 0x4E28_7800; // aesimc v0.16b, v0.16b
const PMULL: u32 = 0x0EE0_E000; // pmull v0.1q, v0.1d, v0.1d
const PMULL2: u32 = 0x4EE0_E000; // pmull2 v0.1q, v0.2d, v0.2d
const SHA256SU0: u32 = 0x5E28_2800; // sha256su0 v0.4s, v0.4s
const SHA256SU1: u32 = 0x5E00_6000; // sha256su1 v0.4s, v0.4s, v0.4s

fn two(base: u32, rd: u32, rn: u32) -> u32 {
    base | (rn << 5) | rd
}

fn three(base: u32, rd: u32, rn: u32, rm: u32) -> u32 {
    base | (rm << 16) | (rn << 5) | rd
}

fn xmm_reg(instr: &Instruction, operand: u32) -> Result<u32, TranslateError> {
    let reg = instr.op_register(operand);
    match reg.number() {
        n @ 0..16 if reg.is_xmm() => Ok(super::translate::alias_xmm(n as u32)),
        _ => Err(unsupported(instr)),
    }
}

impl Emitter {
    fn crypto_src(&mut self, instr: &Instruction) -> Result<u32, TranslateError> {
        if instr.op1_kind() == OpKind::Memory {
            self.vector_access(instr, 16, true, TEMP)?;
            Ok(TEMP)
        } else {
            xmm_reg(instr, 1)
        }
    }

    /// Lower AES-NI, PCLMULQDQ, and SHA-256 schedule instructions to ARMv8 crypto.
    pub(super) fn crypto(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        use Mnemonic as M;
        match instr.mnemonic() {
            M::Aesenc | M::Aesenclast => {
                let rd = xmm_reg(instr, 0)?;
                let key = self.crypto_src(instr)?;
                self.op(asm::vector_mov(SCRATCH, rd));
                self.op(asm::vector_movi(WORK, 0));
                self.op(two(AESE, SCRATCH, WORK));
                if instr.mnemonic() == M::Aesenc {
                    self.op(two(AESMC, SCRATCH, SCRATCH));
                }
                self.op(asm::vector_eor(rd, SCRATCH, key));
            }
            M::Aesdec | M::Aesdeclast => {
                let rd = xmm_reg(instr, 0)?;
                let key = self.crypto_src(instr)?;
                self.op(asm::vector_mov(SCRATCH, rd));
                self.op(asm::vector_movi(WORK, 0));
                self.op(two(AESD, SCRATCH, WORK));
                if instr.mnemonic() == M::Aesdec {
                    self.op(two(AESIMC, SCRATCH, SCRATCH));
                }
                self.op(asm::vector_eor(rd, SCRATCH, key));
            }
            M::Aesimc => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.crypto_src(instr)?;
                self.op(two(AESIMC, rd, src));
            }
            M::Aeskeygenassist => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.crypto_src(instr)?;
                let rcon = u64::from(instr.immediate8());
                // Broadcast word 1 (all 4 columns identical => ShiftRows is identity),
                // apply SubBytes via `aese` with zero key, then rotate + XOR rcon.
                self.op(asm::vector_movi(WORK, 0));
                self.op(asm::vector_dup_s(SCRATCH, src, 1));
                self.op(two(AESE, SCRATCH, WORK));
                self.op(asm::fmov_to_gpr32(AUX, SCRATCH));
                self.op(asm::ror(false, IMM, AUX, 8));
                asm::mov_imm(&mut self.code, super::translate::TAIL, rcon);
                self.op(asm::logic(
                    false,
                    Logic::Eor,
                    IMM,
                    IMM,
                    super::translate::TAIL,
                ));

                // Same for word 3, before writing `rd` (safe if `rd == src`).
                self.op(asm::vector_dup_s(SCRATCH, src, 3));
                self.op(two(AESE, SCRATCH, WORK));
                self.op(asm::ins_from_gpr(2, rd, 0, AUX));
                self.op(asm::ins_from_gpr(2, rd, 1, IMM));
                self.op(asm::fmov_to_gpr32(AUX, SCRATCH));
                self.op(asm::ror(false, IMM, AUX, 8));
                self.op(asm::logic(
                    false,
                    Logic::Eor,
                    IMM,
                    IMM,
                    super::translate::TAIL,
                ));
                self.op(asm::ins_from_gpr(2, rd, 2, AUX));
                self.op(asm::ins_from_gpr(2, rd, 3, IMM));
            }
            M::Pclmulqdq => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.crypto_src(instr)?;
                let imm = instr.immediate8();
                let hi_a = imm & 0x01 != 0;
                let hi_b = imm & 0x10 != 0;
                match (hi_a, hi_b) {
                    (false, false) => self.op(three(PMULL, rd, rd, src)),
                    (true, true) => self.op(three(PMULL2, rd, rd, src)),
                    (true, false) => {
                        self.op(asm::ins_element(3, SCRATCH, 0, rd, 1));
                        self.op(three(PMULL, rd, SCRATCH, src));
                    }
                    (false, true) => {
                        self.op(asm::ins_element(3, SCRATCH, 0, src, 1));
                        self.op(three(PMULL, rd, rd, SCRATCH));
                    }
                }
            }
            M::Sha256msg1 => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.crypto_src(instr)?;
                self.op(two(SHA256SU0, rd, src));
            }
            M::Sha256msg2 => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.crypto_src(instr)?;
                // `sha256su1 rd, zero, [0, 0, src[2], src[3]]` matches x86 `sha256msg2` bit-for-bit.
                self.op(asm::vector_movi(WORK, 0));
                self.op(asm::vector_mov(SCRATCH, WORK));
                self.op(asm::ins_element(3, SCRATCH, 1, src, 1));
                self.op(three(SHA256SU1, rd, WORK, SCRATCH));
            }
            _ => return Err(unsupported(instr)),
        }
        Ok(())
    }
}
