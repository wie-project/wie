//! SSE3, SSSE3, SSE4.1, and SSE4.2 lowerings to AArch64 NEON and `FEAT_CRC32`.
//!
//! Covers all 128-bit integer/FP extensions and `crc32`; the packed string
//! compares are in `pcmp.rs`.

use iced_x86::{Instruction, Mnemonic, OpKind};

use super::asm::{self, Cond, Logic, Size, ZR};
use super::flags::LiveFlags;
use super::int::{access_size, address, gpr, is_high_byte};
use super::neon;
use super::translate::{AUX, Emitter, IMM, PRES, PTMP, TAIL, TranslateError, unsupported};
use super::vex::{HI_DST, HI_SRC};

/// Scratch vector registers (never guest XMM state).
const TEMP: u32 = 16;
const SCRATCH: u32 = 17;
const WORK: u32 = 18;

// Verified AArch64 NEON & FEAT_CRC32 base encodings.
const TRN1_4S: u32 = 0x4E80_2800;
const TRN2_4S: u32 = 0x4E80_6800;
const DUP_2D_0: u32 = 0x4E08_0400;
const FADDP_4S: u32 = 0x6E20_D400;
const FADDP_2D: u32 = 0x6E60_D400;
const UZP2_4S: u32 = 0x4E80_5800;
const UZP1_2D: u32 = 0x4EC0_1800;
const UZP2_2D: u32 = 0x4EC0_5800;
const UZP1_8H: u32 = 0x4E40_1800;
const ABS_16B: u32 = 0x4E20_B800;
const ABS_8H: u32 = 0x4E60_B800;
const ABS_4S: u32 = 0x4EA0_B800;
const ADDP_8H: u32 = 0x4E60_BC00;
const NEG_16B: u32 = 0x6E20_B800;
const NEG_8H: u32 = 0x6E60_B800;
const NEG_4S: u32 = 0x6EA0_B800;
const CMLT_16B: u32 = 0x4E20_A800;
const CMLT_8H: u32 = 0x4E60_A800;
const CMLT_4S: u32 = 0x4EA0_A800;
const CMLT_2D: u32 = 0x4EE0_A800;
const CMGT0_16B: u32 = 0x4E20_8800;
const CMGT0_8H: u32 = 0x4E60_8800;
const CMGT0_4S: u32 = 0x4EA0_8800;
const SMAX_16B: u32 = 0x4E20_6400;
const SMIN_16B: u32 = 0x4E20_6C00;
const SMAX_4S: u32 = 0x4EA0_6400;
const SMIN_4S: u32 = 0x4EA0_6C00;
const UMAX_8H: u32 = 0x6E60_6400;
const UMIN_8H: u32 = 0x6E60_6C00;
const UMAX_4S: u32 = 0x6EA0_6400;
const UMIN_4S: u32 = 0x6EA0_6C00;
const MUL_4S: u32 = 0x4EA0_9C00;
const SMULL_2D: u32 = 0x0EA0_C000;
const CMEQ_2D: u32 = 0x6EE0_8C00;
const CMGT_2D: u32 = 0x4EE0_3400;
const SQXTUN_4H: u32 = 0x2E61_2800;
const SQXTUN2_8H: u32 = 0x6E61_2800;
const SXTL_8H: u32 = 0x0F08_A400;
const SXTL_4S: u32 = 0x0F10_A400;
const UXTL_8H: u32 = 0x2F08_A400;
const SXTL2_8H: u32 = 0x4F08_A400;
const UXTL2_8H: u32 = 0x6F08_A400;
const UXTL_4S: u32 = 0x2F10_A400;
const UXTL_2D: u32 = 0x2F20_A400;
const BSL_16B: u32 = 0x6E60_1C00;
const UABDL_8H: u32 = 0x2E20_7000;
const UABAL_8H: u32 = 0x2E20_5000;
const UMINV_8H: u32 = 0x6E71_A800;
const DUP_8H_0: u32 = 0x4E02_0400;
const XTN_8B: u32 = 0x0E21_2800;
const RSHRN_4H_15: u32 = 0x0F11_8C00;
const RSHRN2_8H_15: u32 = 0x4F11_8C00;

const FRINTN_4S: u32 = 0x4E21_8800;
const FRINTM_4S: u32 = 0x4E21_9800;
const FRINTP_4S: u32 = 0x4EA1_8800;
const FRINTZ_4S: u32 = 0x4EA1_9800;
const FRINTI_4S: u32 = 0x6EA1_9800;
const FRINTN_2D: u32 = 0x4E61_8800;
const FRINTM_2D: u32 = 0x4E61_9800;
const FRINTP_2D: u32 = 0x4EE1_8800;
const FRINTZ_2D: u32 = 0x4EE1_9800;
const FRINTI_2D: u32 = 0x6EE1_9800;
const FRINTN_S: u32 = 0x1E24_4000;
const FRINTM_S: u32 = 0x1E25_4000;
const FRINTP_S: u32 = 0x1E24_C000;
const FRINTZ_S: u32 = 0x1E25_C000;
const FRINTI_S: u32 = 0x1E27_C000;
const FRINTN_D: u32 = 0x1E64_4000;
const FRINTM_D: u32 = 0x1E65_4000;
const FRINTP_D: u32 = 0x1E64_C000;
const FRINTZ_D: u32 = 0x1E65_C000;
const FRINTI_D: u32 = 0x1E67_C000;

const CRC32CB: u32 = 0x1AC0_5000;
const CRC32CH: u32 = 0x1AC0_5400;
const CRC32CW: u32 = 0x1AC0_5800;
const CRC32CX: u32 = 0x9AC0_5C00;

fn three(base: u32, rd: u32, rn: u32, rm: u32) -> u32 {
    base | (rm << 16) | (rn << 5) | rd
}

fn two(base: u32, rd: u32, rn: u32) -> u32 {
    base | (rn << 5) | rd
}

/// `umov rd, v<rn>.<size>[index]` (`size`: 0=B, 1=H, 2=S, 3=D).
fn umov(size: u32, rd: u32, rn: u32, index: u32) -> u32 {
    let q = u32::from(size == 3) << 30;
    let imm5 = ((index << 1) | 1) << size;
    0x0E00_3C00 | q | (imm5 << 16) | (rn << 5) | rd
}

fn xmm_reg(instr: &Instruction, operand: u32) -> Result<u32, TranslateError> {
    let reg = instr.op_register(operand);
    match reg.number() {
        n @ 0..16 if reg.is_xmm() => Ok(super::translate::alias_xmm(n as u32)),
        _ => Err(unsupported(instr)),
    }
}

/// A vector operand of either width: `ymm<n>` is `xmm<n>` above bits 128..255.
fn vex_vec_reg(instr: &Instruction, operand: u32) -> Result<u32, TranslateError> {
    let reg = instr.op_register(operand);
    match reg.number() {
        n @ 0..16 if reg.is_xmm() || reg.is_ymm() => Ok(super::translate::alias_xmm(n as u32)),
        _ => Err(unsupported(instr)),
    }
}

impl Emitter {
    /// Load operand `operand` (reg or memory of `bytes` bytes) into a vector register.
    fn ext_vec_op(
        &mut self,
        instr: &Instruction,
        operand: u32,
        bytes: u32,
    ) -> Result<u32, TranslateError> {
        if instr.op_kind(operand) == OpKind::Memory {
            self.vector_access(instr, bytes, true, TEMP)?;
            Ok(TEMP)
        } else {
            xmm_reg(instr, operand)
        }
    }

    /// Lower SSE3/SSSE3/SSE4.1/SSE4.2 instructions.
    pub(super) fn sse_ext(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        use Mnemonic as M;
        let m = instr.mnemonic();
        // Reject MMX forms so they don't alias XMM encodings.
        if instr.op_count() > 0
            && instr.op0_kind() == OpKind::Register
            && instr.op0_register().is_mm()
        {
            return Err(unsupported(instr));
        }

        // Single-instruction NEON binary ops: `op rd, rd, src`.
        if let Some(base) = match m {
            M::Haddps => Some(FADDP_4S),
            M::Haddpd => Some(FADDP_2D),
            M::Phaddw => Some(ADDP_8H),
            M::Phaddd => Some(neon::ADDP4S),
            M::Pmaxsb => Some(SMAX_16B),
            M::Pminsb => Some(SMIN_16B),
            M::Pmaxsd => Some(SMAX_4S),
            M::Pminsd => Some(SMIN_4S),
            M::Pmaxuw => Some(UMAX_8H),
            M::Pminuw => Some(UMIN_8H),
            M::Pmaxud => Some(UMAX_4S),
            M::Pminud => Some(UMIN_4S),
            M::Pmulld => Some(MUL_4S),
            M::Pcmpeqq => Some(CMEQ_2D),
            M::Pcmpgtq => Some(CMGT_2D),
            _ => None,
        } {
            let rd = xmm_reg(instr, 0)?;
            let src = self.ext_vec_op(instr, 1, 16)?;
            self.op(three(base, rd, rd, src));
            return Ok(());
        }

        match m {
            // ── SSE3 ──────────────────────────────────────────────────────
            M::Lddqu | M::Movntdqa => {
                let rd = xmm_reg(instr, 0)?;
                self.vector_access(instr, 16, true, rd)?;
            }
            M::Movsldup => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.ext_vec_op(instr, 1, 16)?;
                self.op(three(TRN1_4S, rd, src, src));
            }
            M::Movshdup => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.ext_vec_op(instr, 1, 16)?;
                self.op(three(TRN2_4S, rd, src, src));
            }
            M::Movddup => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.ext_vec_op(instr, 1, 8)?;
                self.op(two(DUP_2D_0, rd, src));
            }
            M::Hsubps => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.ext_vec_op(instr, 1, 16)?;
                self.op(three(neon::UZP1_4S, SCRATCH, rd, src));
                self.op(three(UZP2_4S, WORK, rd, src));
                self.op(three(neon::FSUB4S, rd, SCRATCH, WORK));
            }
            M::Hsubpd => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.ext_vec_op(instr, 1, 16)?;
                self.op(three(UZP1_2D, SCRATCH, rd, src));
                self.op(three(UZP2_2D, WORK, rd, src));
                self.op(three(neon::FSUB2D, rd, SCRATCH, WORK));
            }
            M::Addsubps => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.ext_vec_op(instr, 1, 16)?;
                self.op(three(neon::FSUB4S, SCRATCH, rd, src));
                self.op(three(neon::FADD4S, rd, rd, src));
                self.op(asm::ins_element(2, rd, 0, SCRATCH, 0));
                self.op(asm::ins_element(2, rd, 2, SCRATCH, 2));
            }
            M::Addsubpd => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.ext_vec_op(instr, 1, 16)?;
                self.op(three(neon::FSUB2D, SCRATCH, rd, src));
                self.op(three(neon::FADD2D, rd, rd, src));
                self.op(asm::ins_element(3, rd, 0, SCRATCH, 0));
            }

            // ── SSSE3 ─────────────────────────────────────────────────────
            M::Pabsb | M::Pabsw | M::Pabsd => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.ext_vec_op(instr, 1, 16)?;
                let base = match m {
                    M::Pabsb => ABS_16B,
                    M::Pabsw => ABS_8H,
                    _ => ABS_4S,
                };
                self.op(two(base, rd, src));
            }
            M::Palignr => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.ext_vec_op(instr, 1, 16)?;
                let imm = u32::from(instr.immediate8());
                match imm {
                    0 => {
                        if rd != src {
                            self.op(asm::vector_mov(rd, src));
                        }
                    }
                    1..=15 => self.op(asm::vector_ext(rd, src, rd, imm)),
                    16 => {}
                    17..=31 => {
                        self.op(asm::vector_movi(SCRATCH, 0));
                        self.op(asm::vector_ext(rd, rd, SCRATCH, imm - 16));
                    }
                    _ => self.op(asm::vector_movi(rd, 0)),
                }
            }
            M::Phsubw => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.ext_vec_op(instr, 1, 16)?;
                self.op(three(UZP1_8H, SCRATCH, rd, src));
                self.op(three(neon::UZP2_8H, WORK, rd, src));
                self.op(asm::vector_sub(true, 1, rd, SCRATCH, WORK));
            }
            M::Phsubd => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.ext_vec_op(instr, 1, 16)?;
                self.op(three(neon::UZP1_4S, SCRATCH, rd, src));
                self.op(three(UZP2_4S, WORK, rd, src));
                self.op(asm::vector_sub(true, 2, rd, SCRATCH, WORK));
            }
            M::Phaddsw | M::Phsubsw => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.ext_vec_op(instr, 1, 16)?;
                self.op(three(UZP1_8H, SCRATCH, rd, src));
                self.op(three(neon::UZP2_8H, WORK, rd, src));
                let op = if m == M::Phaddsw {
                    neon::SQADD8H
                } else {
                    neon::SQSUB8H
                };
                self.op(three(op, rd, SCRATCH, WORK));
            }
            M::Psignb | M::Psignw | M::Psignd => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.ext_vec_op(instr, 1, 16)?;
                let (cmlt, cmgt, neg) = match m {
                    M::Psignb => (CMLT_16B, CMGT0_16B, NEG_16B),
                    M::Psignw => (CMLT_8H, CMGT0_8H, NEG_8H),
                    _ => (CMLT_4S, CMGT0_4S, NEG_4S),
                };
                self.op(two(cmlt, SCRATCH, src));
                self.op(two(cmgt, WORK, src));
                self.op(two(neg, TEMP, rd));
                self.op(asm::vector_and(SCRATCH, SCRATCH, TEMP));
                self.op(asm::vector_and(WORK, WORK, rd));
                self.op(asm::vector_orr(rd, SCRATCH, WORK));
            }
            M::Pmaddubsw => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.ext_vec_op(instr, 1, 16)?;
                // Unsigned bytes of the destination by signed ones of the
                // source: each product fits sixteen bits, and only the sum of a
                // pair can saturate.
                self.op(two(UXTL_8H, SCRATCH, rd));
                self.op(two(SXTL_8H, WORK, src));
                self.op(three(neon::MUL8H, SCRATCH, SCRATCH, WORK));
                // The source may be the destination, so it is read out first.
                self.op(two(SXTL2_8H, WORK, src));
                self.op(two(UXTL2_8H, rd, rd));
                self.op(three(neon::MUL8H, rd, rd, WORK));
                self.op(three(neon::UZP2_8H, WORK, SCRATCH, rd));
                self.op(three(UZP1_8H, rd, SCRATCH, rd));
                self.op(three(neon::SQADD8H, rd, rd, WORK));
            }
            M::Pmulhrsw => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.ext_vec_op(instr, 1, 16)?;
                self.op(three(neon::SMULL4S, SCRATCH, rd, src));
                self.op(three(neon::SMULL2_4S, WORK, rd, src));
                self.op(two(RSHRN_4H_15, rd, SCRATCH));
                self.op(two(RSHRN2_8H_15, rd, WORK));
            }

            // ── SSE4.1 ────────────────────────────────────────────────────
            M::Pmuldq => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.ext_vec_op(instr, 1, 16)?;
                self.op(three(neon::UZP1_4S, SCRATCH, rd, rd));
                self.op(three(neon::UZP1_4S, WORK, src, src));
                self.op(three(SMULL_2D, rd, SCRATCH, WORK));
            }
            M::Packusdw => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.ext_vec_op(instr, 1, 16)?;
                self.op(two(SQXTUN_4H, SCRATCH, rd));
                self.op(two(SQXTUN2_8H, SCRATCH, src));
                self.op(asm::vector_mov(rd, SCRATCH));
            }
            M::Pmovsxbw | M::Pmovzxbw => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.ext_vec_op(instr, 1, 8)?;
                self.op(two(
                    if m == M::Pmovsxbw { SXTL_8H } else { UXTL_8H },
                    rd,
                    src,
                ));
            }
            M::Pmovsxbd | M::Pmovzxbd => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.ext_vec_op(instr, 1, 4)?;
                let (s1, s2) = if m == M::Pmovsxbd {
                    (SXTL_8H, SXTL_4S)
                } else {
                    (UXTL_8H, UXTL_4S)
                };
                self.op(two(s1, SCRATCH, src));
                self.op(two(s2, rd, SCRATCH));
            }
            M::Pmovsxbq | M::Pmovzxbq => {
                let rd = xmm_reg(instr, 0)?;
                let src = if instr.op1_kind() == OpKind::Memory {
                    let a = address(instr)?;
                    self.access(&a, Size::H, true, AUX);
                    self.op(asm::fmov_from_gpr32(TEMP, AUX));
                    TEMP
                } else {
                    xmm_reg(instr, 1)?
                };
                let (s1, s2, s3) = if m == M::Pmovsxbq {
                    (SXTL_8H, SXTL_4S, neon::SXTL2D)
                } else {
                    (UXTL_8H, UXTL_4S, UXTL_2D)
                };
                self.op(two(s1, SCRATCH, src));
                self.op(two(s2, SCRATCH, SCRATCH));
                self.op(two(s3, rd, SCRATCH));
            }
            M::Pmovsxwd | M::Pmovzxwd => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.ext_vec_op(instr, 1, 8)?;
                self.op(two(
                    if m == M::Pmovsxwd { SXTL_4S } else { UXTL_4S },
                    rd,
                    src,
                ));
            }
            M::Pmovsxwq | M::Pmovzxwq => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.ext_vec_op(instr, 1, 4)?;
                let (s1, s2) = if m == M::Pmovsxwq {
                    (SXTL_4S, neon::SXTL2D)
                } else {
                    (UXTL_4S, UXTL_2D)
                };
                self.op(two(s1, SCRATCH, src));
                self.op(two(s2, rd, SCRATCH));
            }
            M::Pmovsxdq | M::Pmovzxdq => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.ext_vec_op(instr, 1, 8)?;
                self.op(two(
                    if m == M::Pmovsxdq {
                        neon::SXTL2D
                    } else {
                        UXTL_2D
                    },
                    rd,
                    src,
                ));
            }
            M::Pcmpistri => self.pcmpistri(instr, flags_live)?,
            M::Pcmpestri | M::Pcmpestrm | M::Pcmpistrm => self.pcmpstr(instr, flags_live)?,
            M::Dpps | M::Dppd => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.ext_vec_op(instr, 1, 16)?;
                let imm = u32::from(instr.immediate8());
                let doubles = m == M::Dppd;
                let (mul, add) = if doubles {
                    (neon::FMUL2D, FADDP_2D)
                } else {
                    (neon::FMUL4S, FADDP_4S)
                };
                self.op(three(mul, SCRATCH, rd, src));
                self.keep_lanes(SCRATCH, imm >> 4, doubles);
                // `(p0 + p1) + (p2 + p3)`, in every lane.
                self.op(three(add, SCRATCH, SCRATCH, SCRATCH));
                if !doubles {
                    self.op(three(add, SCRATCH, SCRATCH, SCRATCH));
                }
                self.keep_lanes(SCRATCH, imm, doubles);
                self.op(asm::vector_mov(rd, SCRATCH));
            }
            M::Mpsadbw => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.ext_vec_op(instr, 1, 16)?;
                let imm = u32::from(instr.immediate8());
                let from = if imm & 4 != 0 { 4 } else { 0 };
                // Four bytes of the source against each run of four in the
                // destination: byte by byte, against eight runs at a time.
                self.op(umov(2, AUX, src, imm & 3));
                for byte in 0..4 {
                    self.op(asm::dup_general(TEMP, AUX, 0));
                    self.op(asm::vector_ext(WORK, rd, rd, from + byte));
                    let accumulate = if byte == 0 { UABDL_8H } else { UABAL_8H };
                    self.op(three(accumulate, SCRATCH, WORK, TEMP));
                    self.op(asm::bitfield(
                        false,
                        asm::Bitfield::Unsigned,
                        AUX,
                        AUX,
                        8,
                        31,
                    ));
                }
                self.op(asm::vector_mov(rd, SCRATCH));
            }
            M::Phminposuw => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.ext_vec_op(instr, 1, 16)?;
                self.op(two(UMINV_8H, SCRATCH, src));
                // Where it is first: a byte a word, then the trailing zeros.
                self.op(two(DUP_8H_0, WORK, SCRATCH));
                self.op(asm::vector_cmeq(1, WORK, WORK, src));
                self.op(two(XTN_8B, WORK, WORK));
                self.op(asm::fmov_to_gpr64(AUX, WORK));
                self.op(asm::rbit(AUX, AUX));
                self.op(asm::clz(AUX, AUX));
                self.op(asm::bitfield(
                    true,
                    asm::Bitfield::Unsigned,
                    AUX,
                    AUX,
                    3,
                    63,
                ));
                // `umin` left zeros above the minimum.
                self.op(asm::ins_from_gpr(1, SCRATCH, 1, AUX));
                self.op(asm::vector_mov(rd, SCRATCH));
            }
            M::Maskmovdqu => {
                let data = xmm_reg(instr, 1)?;
                let mask = xmm_reg(instr, 2)?;
                self.masked_bytes(instr, data, mask, 16)?;
            }
            M::Ptest => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.ext_vec_op(instr, 1, 16)?;
                if flags_live.any() {
                    self.ptest_bits(rd, src);
                    self.ptest_flags();
                }
            }
            M::Pblendw | M::Blendps | M::Blendpd => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.ext_vec_op(instr, 1, 16)?;
                let imm = instr.immediate8();
                let (lo_mask, hi_mask) = match m {
                    M::Pblendw => {
                        let mut lo = 0_u64;
                        let mut hi = 0_u64;
                        for i in 0..4 {
                            if (imm >> i) & 1 != 0 {
                                lo |= 0xffff_u64 << (i * 16);
                            }
                            if (imm >> (i + 4)) & 1 != 0 {
                                hi |= 0xffff_u64 << (i * 16);
                            }
                        }
                        (lo, hi)
                    }
                    M::Blendps => {
                        let lo = if imm & 1 != 0 { 0xffff_ffff } else { 0 }
                            | if imm & 2 != 0 {
                                0xffff_ffff_0000_0000
                            } else {
                                0
                            };
                        let hi = if imm & 4 != 0 { 0xffff_ffff } else { 0 }
                            | if imm & 8 != 0 {
                                0xffff_ffff_0000_0000
                            } else {
                                0
                            };
                        (lo, hi)
                    }
                    _ => (
                        if imm & 1 != 0 { u64::MAX } else { 0 },
                        if imm & 2 != 0 { u64::MAX } else { 0 },
                    ),
                };
                asm::mov_imm(&mut self.code, AUX, lo_mask);
                self.op(asm::fmov_from_gpr64(SCRATCH, AUX));
                asm::mov_imm(&mut self.code, AUX, hi_mask);
                self.op(asm::ins_from_gpr(3, SCRATCH, 1, AUX));
                self.op(three(BSL_16B, SCRATCH, src, rd));
                self.op(asm::vector_mov(rd, SCRATCH));
            }
            M::Pblendvb | M::Blendvps | M::Blendvpd => {
                let rd = xmm_reg(instr, 0)?;
                let src = self.ext_vec_op(instr, 1, 16)?;
                let cmlt = match m {
                    M::Pblendvb => CMLT_16B,
                    M::Blendvps => CMLT_4S,
                    _ => CMLT_2D,
                };
                // Implicit mask register is `xmm0` (`v0`).
                self.op(two(cmlt, SCRATCH, 0));
                self.op(three(BSL_16B, SCRATCH, src, rd));
                self.op(asm::vector_mov(rd, SCRATCH));
            }
            M::Pextrb | M::Pextrw | M::Pextrd | M::Pextrq | M::Extractps => {
                let src = xmm_reg(instr, 1)?;
                let (size_log2, lane_mask, mem_size) = match m {
                    M::Pextrb => (0_u32, 15_u8, Size::B),
                    M::Pextrw => (1, 7, Size::H),
                    M::Pextrd | M::Extractps => (2, 3, Size::W),
                    _ => (3, 1, Size::X),
                };
                let idx = u32::from(instr.immediate8() & lane_mask);
                if instr.op0_kind() == OpKind::Memory {
                    self.op(umov(size_log2, AUX, src, idx));
                    let a = address(instr)?;
                    self.access(&a, mem_size, false, AUX);
                } else {
                    let (rd, _) = gpr(instr, instr.op0_register())?;
                    self.op(umov(size_log2, rd, src, idx));
                }
            }
            M::Pinsrb | M::Pinsrw | M::Pinsrd | M::Pinsrq => {
                let rd = xmm_reg(instr, 0)?;
                let (size_log2, lane_mask, mem_size) = match m {
                    M::Pinsrb => (0_u32, 15_u8, Size::B),
                    M::Pinsrw => (1, 7, Size::H),
                    M::Pinsrd => (2, 3, Size::W),
                    _ => (3, 1, Size::X),
                };
                let idx = u32::from(instr.immediate8() & lane_mask);
                let src_gpr = if instr.op1_kind() == OpKind::Memory {
                    let a = address(instr)?;
                    self.access(&a, mem_size, true, AUX);
                    AUX
                } else {
                    let reg = instr.op1_register();
                    if is_high_byte(reg) {
                        return Err(unsupported(instr));
                    }
                    reg.full_register().number() as u32
                };
                self.op(asm::ins_from_gpr(size_log2, rd, idx, src_gpr));
            }
            M::Insertps => {
                let rd = xmm_reg(instr, 0)?;
                let imm = instr.immediate8();
                let count_d = u32::from((imm >> 4) & 3);
                if instr.op1_kind() == OpKind::Memory {
                    let a = address(instr)?;
                    self.access(&a, Size::W, true, AUX);
                    self.op(asm::ins_from_gpr(2, rd, count_d, AUX));
                } else {
                    let src = xmm_reg(instr, 1)?;
                    let count_s = u32::from((imm >> 6) & 3);
                    self.op(asm::ins_element(2, rd, count_d, src, count_s));
                }
                for lane in 0..4_u32 {
                    if (imm >> lane) & 1 != 0 {
                        self.op(asm::ins_from_gpr(2, rd, lane, ZR));
                    }
                }
            }
            M::Roundps | M::Roundpd | M::Roundss | M::Roundsd => {
                let rd = xmm_reg(instr, 0)?;
                let imm = instr.immediate8();
                let bytes = match m {
                    M::Roundss => 4,
                    M::Roundsd => 8,
                    _ => 16,
                };
                let src = self.ext_vec_op(instr, 1, bytes)?;
                let use_mxcsr = imm & 4 != 0;
                let base = match (m, use_mxcsr, imm & 3) {
                    (M::Roundps, true, _) => FRINTI_4S,
                    (M::Roundps, false, 0) => FRINTN_4S,
                    (M::Roundps, false, 1) => FRINTM_4S,
                    (M::Roundps, false, 2) => FRINTP_4S,
                    (M::Roundps, false, _) => FRINTZ_4S,
                    (M::Roundpd, true, _) => FRINTI_2D,
                    (M::Roundpd, false, 0) => FRINTN_2D,
                    (M::Roundpd, false, 1) => FRINTM_2D,
                    (M::Roundpd, false, 2) => FRINTP_2D,
                    (M::Roundpd, false, _) => FRINTZ_2D,
                    (M::Roundss, true, _) => FRINTI_S,
                    (M::Roundss, false, 0) => FRINTN_S,
                    (M::Roundss, false, 1) => FRINTM_S,
                    (M::Roundss, false, 2) => FRINTP_S,
                    (M::Roundss, false, _) => FRINTZ_S,
                    (M::Roundsd, true, _) => FRINTI_D,
                    (M::Roundsd, false, 0) => FRINTN_D,
                    (M::Roundsd, false, 1) => FRINTM_D,
                    (M::Roundsd, false, 2) => FRINTP_D,
                    (M::Roundsd, false, _) => FRINTZ_D,
                    _ => return Err(unsupported(instr)),
                };
                match m {
                    M::Roundss => {
                        self.op(two(base, SCRATCH, src));
                        self.op(asm::move_low_single(rd, SCRATCH));
                    }
                    M::Roundsd => {
                        self.op(two(base, SCRATCH, src));
                        self.op(asm::move_low_double(rd, SCRATCH));
                    }
                    _ => self.op(two(base, rd, src)),
                }
            }

            // ── SSE4.2 CRC32 ──────────────────────────────────────────────
            M::Crc32 => {
                let (rd, _) = gpr(instr, instr.op0_register())?;
                let (src_gpr, size) = if instr.op1_kind() == OpKind::Memory {
                    let s = access_size(instr)?;
                    let a = address(instr)?;
                    self.access(&a, s, true, AUX);
                    (AUX, s)
                } else {
                    let reg = instr.op1_register();
                    if is_high_byte(reg) {
                        return Err(unsupported(instr));
                    }
                    let s = match reg.size() {
                        1 => Size::B,
                        2 => Size::H,
                        4 => Size::W,
                        8 => Size::X,
                        _ => return Err(unsupported(instr)),
                    };
                    (reg.full_register().number() as u32, s)
                };
                let base = match size {
                    Size::B => CRC32CB,
                    Size::H => CRC32CH,
                    Size::W => CRC32CW,
                    Size::X => CRC32CX,
                };
                // `crc32c* wd, wn, wm/xm`: writes Wd (zero-extending to 64-bit, matching x86).
                self.op(three(base, rd, rd, src_gpr));
            }
            _ => return Err(unsupported(instr)),
        }
        Ok(())
    }

    /// `AUX` = any bit of `left & right`, `TAIL` = any bit of `right & !left`:
    /// what `PTEST` decides `ZF` and `CF` from.
    fn ptest_bits(&mut self, left: u32, right: u32) {
        self.op(asm::vector_and(SCRATCH, left, right));
        self.op(umov(3, AUX, SCRATCH, 0));
        self.op(umov(3, IMM, SCRATCH, 1));
        self.op(asm::logic(true, Logic::Orr, AUX, AUX, IMM));

        self.op(asm::vector_bic(WORK, right, left));
        self.op(umov(3, TAIL, WORK, 0));
        self.op(umov(3, IMM, WORK, 1));
        self.op(asm::logic(true, Logic::Orr, TAIL, TAIL, IMM));
    }

    /// `PTEST`'s flags from `AUX` and `TAIL` as [`Self::ptest_bits`] leaves
    /// them: `ZF` and `CF` from the two folds, everything else clear.
    fn ptest_flags(&mut self) {
        // IMM = 1 iff CF = 1 (stored inverted in C).
        self.op(asm::add_sub_imm(true, true, true, ZR, TAIL, 0));
        self.op(asm::cset(IMM, Cond::Eq));

        // Normalize AUX to 0/1 so `ands` sets Z = (AUX == 0) and N = 0, V = 0.
        self.op(asm::add_sub_imm(true, true, true, ZR, AUX, 0));
        self.op(asm::cset(AUX, Cond::Ne));
        self.op(asm::logic(true, Logic::Ands, ZR, AUX, AUX));
        self.op(asm::rmif(IMM, 63, 0b0010));
        self.op(asm::CFINV);
        if self.shadow_live() {
            asm::mov_imm(&mut self.code, PRES, 1);
            self.op(asm::mov(true, PTMP, ZR));
        }
    }

    /// Clear the lanes of `vector` whose bit in `keep` is unset.
    fn keep_lanes(&mut self, vector: u32, keep: u32, doubles: bool) {
        let (size, lanes) = if doubles { (3, 2) } else { (2, 4) };
        for lane in (0..lanes).filter(|lane| (keep >> lane) & 1 == 0) {
            self.op(asm::ins_from_gpr(size, vector, lane, ZR));
        }
    }

    /// `vptest ymm`, and `vtestps`/`vtestpd` at either width: one `ZF` and one
    /// `CF` over the whole operand, so the halves are folded together here
    /// instead of running the 128-bit `ptest` lowering twice, whose second pass
    /// would replace the first result.
    pub(super) fn vector_test(
        &mut self,
        instr: &Instruction,
        wide: bool,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        let low_of_left = vex_vec_reg(instr, 0)?;
        // The second operand's two halves first, then the first operand's upper
        // half: the only access that can fault is done before any arithmetic.
        let (mut low_of_right, mut high_of_right) = if instr.op1_kind() == OpKind::Memory {
            let low = self.ext_vec_op(instr, 1, 16)?;
            if wide {
                let mut upper = *instr;
                super::vex::next_sixteen(&mut upper);
                self.vector_access(&upper, 16, true, SCRATCH)?;
            }
            (low, SCRATCH)
        } else {
            let right = vex_vec_reg(instr, 1)?;
            if wide {
                self.ymm_page();
                self.ymm_slot(true, HI_SRC, right);
            }
            (right, HI_SRC)
        };
        if !flags_live.any() {
            return Ok(());
        }
        // `vtestps` and `vtestpd` look at sign bits only. Both folds take bits
        // of the right operand, so only it needs cutting down.
        let signs = match instr.mnemonic() {
            Mnemonic::Vtestps => Some((0x8000_0000, 2)),
            Mnemonic::Vtestpd => Some((1 << 63, 3)),
            _ => None,
        };
        if let Some((sign, size)) = signs {
            asm::mov_imm(&mut self.code, AUX, sign);
            self.op(asm::dup_general(WORK, AUX, size));
            self.op(asm::vector_and(TEMP, low_of_right, WORK));
            low_of_right = TEMP;
            if wide {
                self.op(asm::vector_and(HI_SRC, high_of_right, WORK));
                high_of_right = HI_SRC;
            }
        }
        if !wide {
            self.ptest_bits(low_of_left, low_of_right);
            self.ptest_flags();
            return Ok(());
        }
        self.ymm_page();
        self.ymm_slot(true, HI_DST, low_of_left);
        // Each half's `left & right` and `right & !left`, then one fold per
        // flag. `HI_DST` holds the left upper half until both are done with it.
        self.op(asm::vector_and(WORK, HI_DST, high_of_right));
        self.op(asm::vector_bic(HI_SRC, high_of_right, HI_DST));
        self.op(asm::vector_and(HI_DST, low_of_left, low_of_right));
        self.op(asm::vector_bic(SCRATCH, low_of_right, low_of_left));
        self.op(asm::vector_orr(WORK, WORK, HI_DST));
        self.op(asm::vector_orr(SCRATCH, SCRATCH, HI_SRC));

        self.op(umov(3, AUX, WORK, 0));
        self.op(umov(3, IMM, WORK, 1));
        self.op(asm::logic(true, Logic::Orr, AUX, AUX, IMM));
        self.op(umov(3, TAIL, SCRATCH, 0));
        self.op(umov(3, IMM, SCRATCH, 1));
        self.op(asm::logic(true, Logic::Orr, TAIL, TAIL, IMM));
        self.ptest_flags();
        Ok(())
    }
}
