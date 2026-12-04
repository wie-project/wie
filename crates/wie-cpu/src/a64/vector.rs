//! SSE and SSE2: single precision, packed floating point, the conversions and
//! the rest of the packed integers. One NEON instruction each for most.
//!
//! `FPCR.AH` gives x86 its NaN choice and its `min`/`max`, `FPCR.NEP` keeps
//! the destination's upper bits in the scalar forms, and the rounding mode is
//! the one `ldmxcsr` writes.

use iced_x86::{Instruction, Mnemonic, OpKind};

use super::asm::{self, Cond, Float};
use super::int::gpr;
use super::neon;
use super::translate::{AUX, Emitter, IMM, TAIL, TranslateError, unsupported};

/// Scratch vector registers: above `v15`, so never guest state.
const TEMP: u32 = 16;
const SCRATCH: u32 = 17;
const WORK: u32 = 18;

/// `op rd, rn, rm` on vector registers.
fn three(base: u32, rd: u32, rn: u32, rm: u32) -> u32 {
    base | (rm << 16) | (rn << 5) | rd
}

/// `op rd, rn`.
fn two(base: u32, rd: u32, rn: u32) -> u32 {
    base | (rn << 5) | rd
}

fn xmm(instr: &Instruction, operand: u32) -> Result<u32, TranslateError> {
    let reg = instr.op_register(operand);
    match reg.number() {
        n @ 0..16 if reg.is_xmm() => Ok(super::translate::alias_xmm(n as u32)),
        _ => Err(unsupported(instr)),
    }
}

impl Emitter {
    /// Operand `operand` in a vector register, loading a memory one into
    /// [`TEMP`] with as many bytes as the instruction reads.
    fn vector_operand(&mut self, instr: &Instruction, operand: u32) -> Result<u32, TranslateError> {
        if instr.op_kind(operand) == OpKind::Memory {
            let bytes = u32::try_from(instr.memory_size().size()).unwrap_or(0);
            if !matches!(bytes, 4 | 8 | 16) {
                return Err(unsupported(instr));
            }
            self.vector_access(instr, bytes, true, TEMP)?;
            Ok(TEMP)
        } else {
            xmm(instr, operand)
        }
    }

    /// The forms that are `op xmm, xmm/m` and one NEON `op rd, rd, rm`.
    fn lane_binary(instr: &Instruction) -> Option<u32> {
        use Mnemonic as M;
        Some(match instr.mnemonic() {
            M::Addps => neon::FADD4S,
            M::Subps => neon::FSUB4S,
            M::Mulps => neon::FMUL4S,
            M::Divps => neon::FDIV4S,
            M::Minps => neon::FMIN4S,
            M::Maxps => neon::FMAX4S,
            M::Addpd => neon::FADD2D,
            M::Subpd => neon::FSUB2D,
            M::Mulpd => neon::FMUL2D,
            M::Divpd => neon::FDIV2D,
            M::Minpd => neon::FMIN2D,
            M::Maxpd => neon::FMAX2D,
            M::Minss => neon::FMIN_S,
            M::Maxss => neon::FMAX_S,
            M::Minsd => neon::FMIN_D,
            M::Maxsd => neon::FMAX_D,
            M::Unpcklps => neon::ZIP1_4S,
            M::Unpckhps => neon::ZIP2_4S,
            M::Unpcklpd => neon::ZIP1_2D,
            M::Unpckhpd => neon::ZIP2_2D,
            M::Paddsb => neon::SQADD16B,
            M::Paddsw => neon::SQADD8H,
            M::Paddusb => neon::UQADD16B,
            M::Paddusw => neon::UQADD8H,
            M::Psubsb => neon::SQSUB16B,
            M::Psubsw => neon::SQSUB8H,
            M::Psubusb => neon::UQSUB16B,
            M::Psubusw => neon::UQSUB8H,
            M::Pavgb => neon::URHADD16B,
            M::Pavgw => neon::URHADD8H,
            M::Pcmpgtb => neon::CMGT16B,
            M::Pcmpgtw => neon::CMGT8H,
            M::Pcmpgtd => neon::CMGT4S,
            M::Pmaxub => neon::UMAX16B,
            M::Pminub => neon::UMIN16B,
            M::Pmaxsw => neon::SMAX8H,
            M::Pminsw => neon::SMIN8H,
            M::Pmullw => neon::MUL8H,
            _ => return None,
        })
    }

    /// `Err` when the instruction is not one of these.
    pub(super) fn vector(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        use Mnemonic as M;
        let mnemonic = instr.mnemonic();
        // Registers are `xmm` throughout: the MMX forms share the mnemonics.
        if instr.op_count() > 0 && instr.op0_kind() == OpKind::Register {
            let reg = instr.op0_register();
            if !reg.is_xmm() && !reg.is_gpr() {
                return Err(unsupported(instr));
            }
        }
        if let Some(base) = Self::lane_binary(instr) {
            let rd = xmm(instr, 0)?;
            let src = self.vector_operand(instr, 1)?;
            self.op(three(base, rd, rd, src));
            return Ok(());
        }
        match mnemonic {
            M::Addss | M::Subss | M::Mulss | M::Divss => {
                let rd = xmm(instr, 0)?;
                let src = self.vector_operand(instr, 1)?;
                let op = match mnemonic {
                    M::Addss => Float::Add,
                    M::Subss => Float::Sub,
                    M::Mulss => Float::Mul,
                    _ => Float::Div,
                };
                self.op(asm::float32(op, rd, rd, src));
            }
            M::Sqrtss | M::Sqrtsd | M::Sqrtps | M::Sqrtpd => {
                let rd = xmm(instr, 0)?;
                let src = self.vector_operand(instr, 1)?;
                let base = match mnemonic {
                    M::Sqrtss => neon::FSQRT_S,
                    M::Sqrtsd => neon::FSQRT_D,
                    M::Sqrtps => neon::FSQRT4S,
                    _ => neon::FSQRT2D,
                };
                self.op(two(base, rd, src));
            }
            // The interpreter computes these exactly, so these do too.
            M::Rcpps | M::Rsqrtps => {
                let rd = xmm(instr, 0)?;
                let src = self.vector_operand(instr, 1)?;
                let divisor = if mnemonic == M::Rsqrtps {
                    self.op(two(neon::FSQRT4S, SCRATCH, src));
                    SCRATCH
                } else {
                    self.op(asm::vector_mov(SCRATCH, src));
                    SCRATCH
                };
                self.op(two(neon::FMOV1_4S, WORK, 0));
                self.op(three(neon::FDIV4S, rd, WORK, divisor));
            }
            M::Rcpss | M::Rsqrtss => {
                let rd = xmm(instr, 0)?;
                let src = self.vector_operand(instr, 1)?;
                if mnemonic == M::Rsqrtss {
                    self.op(two(neon::FSQRT_S, SCRATCH, src));
                } else {
                    self.op(asm::move_low_single(SCRATCH, src));
                }
                self.op(two(neon::FMOV1_S, WORK, 0));
                self.op(asm::float32(Float::Div, WORK, WORK, SCRATCH));
                self.op(asm::move_low_single(rd, WORK));
            }
            // Bitwise, whatever the lanes are said to be.
            M::Andps | M::Andpd | M::Orps | M::Orpd | M::Andnps | M::Andnpd => {
                let rd = xmm(instr, 0)?;
                let src = self.vector_operand(instr, 1)?;
                match mnemonic {
                    M::Andps | M::Andpd => self.op(asm::vector_and(rd, rd, src)),
                    M::Orps | M::Orpd => self.op(asm::vector_orr(rd, rd, src)),
                    // `~rd & src`.
                    _ => self.op(asm::vector_bic(rd, src, rd)),
                }
            }
            M::Cmpps | M::Cmppd | M::Cmpss | M::Cmpsd => self.float_compare(instr)?,
            M::Comiss | M::Ucomiss => {
                let rd = xmm(instr, 0)?;
                let src = self.vector_operand(instr, 1)?;
                self.op(three(neon::FCMP_S, 0, rd, src));
                self.compare_flags();
            }
            M::Cvtss2sd => {
                let rd = xmm(instr, 0)?;
                let src = self.vector_operand(instr, 1)?;
                self.op(two(neon::FCVT_DS, rd, src));
            }
            M::Cvtsd2ss => {
                let rd = xmm(instr, 0)?;
                let src = self.vector_operand(instr, 1)?;
                self.op(two(neon::FCVT_SD, rd, src));
            }
            M::Cvtss2si | M::Cvtsd2si => {
                let (rd, wide) = gpr(instr, instr.op0_register())?;
                let src = self.vector_operand(instr, 1)?;
                // Rounds as the current mode says, and gives x86's "integer
                // indefinite" out of range.
                if mnemonic == M::Cvtss2si {
                    let round = if wide {
                        neon::FRINT64X_S
                    } else {
                        neon::FRINT32X_S
                    };
                    self.op(two(round, SCRATCH, src));
                    self.op(asm::fcvtzs_single(wide, rd, SCRATCH));
                } else {
                    let round = if wide {
                        neon::FRINT64X_D
                    } else {
                        neon::FRINT32X_D
                    };
                    self.op(two(round, SCRATCH, src));
                    self.op(asm::fcvtzs(wide, rd, SCRATCH));
                }
            }
            M::Cvtps2dq | M::Cvttps2dq => {
                let rd = xmm(instr, 0)?;
                let src = self.vector_operand(instr, 1)?;
                let round = if mnemonic == M::Cvtps2dq {
                    neon::FRINT32X4S
                } else {
                    neon::FRINT32Z4S
                };
                self.op(two(round, SCRATCH, src));
                self.op(two(neon::FCVTZS4S, rd, SCRATCH));
            }
            M::Cvtpd2dq | M::Cvttpd2dq => {
                let rd = xmm(instr, 0)?;
                let src = self.vector_operand(instr, 1)?;
                let round = if mnemonic == M::Cvtpd2dq {
                    neon::FRINT32X2D
                } else {
                    neon::FRINT32Z2D
                };
                self.op(two(round, SCRATCH, src));
                self.op(two(neon::FCVTZS2D, SCRATCH, SCRATCH));
                // The two results in the low half, the upper half cleared.
                self.op(two(neon::XTN2S, rd, SCRATCH));
            }
            M::Cvtdq2ps | M::Cvtdq2pd | M::Cvtps2pd | M::Cvtpd2ps => {
                let rd = xmm(instr, 0)?;
                let src = self.vector_operand(instr, 1)?;
                match mnemonic {
                    M::Cvtdq2ps => self.op(two(neon::SCVTF4S, rd, src)),
                    M::Cvtdq2pd => {
                        self.op(two(neon::SXTL2D, SCRATCH, src));
                        self.op(two(neon::SCVTF2D, rd, SCRATCH));
                    }
                    M::Cvtps2pd => self.op(two(neon::FCVTL2D, rd, src)),
                    _ => self.op(two(neon::FCVTN2S, rd, src)),
                }
            }
            M::Movhpd | M::Movlps => {
                // The half that is moved: the upper for `movhpd`.
                let lane = u32::from(mnemonic == M::Movhpd);
                if instr.op0_kind() == OpKind::Memory {
                    let src = xmm(instr, 1)?;
                    self.op(asm::ins_element(3, SCRATCH, 0, src, lane));
                    self.vector_access(instr, 8, false, SCRATCH)?;
                } else {
                    let rd = xmm(instr, 0)?;
                    if instr.op1_kind() != OpKind::Memory {
                        return Err(unsupported(instr));
                    }
                    self.vector_access(instr, 8, true, SCRATCH)?;
                    self.op(asm::ins_element(3, rd, lane, SCRATCH, 0));
                }
            }
            M::Movhlps | M::Movlhps => {
                let (rd, src) = (xmm(instr, 0)?, xmm(instr, 1)?);
                let (to, from) = if mnemonic == M::Movhlps {
                    (0, 1)
                } else {
                    (1, 0)
                };
                self.op(asm::ins_element(3, rd, to, src, from));
            }
            M::Movmskps | M::Movmskpd => {
                let (rd, _) = gpr(instr, instr.op0_register())?;
                let src = xmm(instr, 1)?;
                // Each lane's sign bit, gathered from the top lane down.
                self.op(asm::mov(false, AUX, asm::ZR));
                let lanes: &[(u32, u32)] = if mnemonic == M::Movmskps {
                    &[
                        (neon::UMOV_S0, 31),
                        (neon::UMOV_S1, 31),
                        (neon::UMOV_S2, 31),
                        (neon::UMOV_S3, 31),
                    ]
                } else {
                    &[(neon::UMOV_D0, 63), (neon::UMOV_D1, 63)]
                };
                for (bit, &(read, sign)) in (0_u32..).zip(lanes) {
                    self.op(two(read, IMM, src));
                    self.op(asm::bitfield(
                        true,
                        asm::Bitfield::Unsigned,
                        IMM,
                        IMM,
                        sign,
                        63,
                    ));
                    self.op(asm::bitfield(
                        true,
                        asm::Bitfield::Insert,
                        AUX,
                        IMM,
                        (64 - bit) % 64,
                        0,
                    ));
                }
                self.op(asm::mov(true, rd, AUX));
            }
            M::Pmovmskb => {
                let (rd, _) = gpr(instr, instr.op0_register())?;
                let src = xmm(instr, 1)?;
                // Shift each byte's sign down, then fold neighbours together
                // until each half holds its eight bits in its low byte.
                self.op(two(neon::USHR16B, SCRATCH, src));
                self.op(two(neon::USRA8H, SCRATCH, SCRATCH));
                self.op(two(neon::USRA4S, SCRATCH, SCRATCH));
                self.op(two(neon::USRA2D, SCRATCH, SCRATCH));
                self.op(two(neon::UMOV_B8, IMM, SCRATCH));
                self.op(two(neon::UMOV_B0, rd, SCRATCH));
                self.op(asm::bitfield(false, asm::Bitfield::Insert, rd, IMM, 24, 7));
            }
            M::Shufps | M::Shufpd | M::Pshuflw | M::Pshufhw => self.shuffle(instr)?,
            M::Psrldq | M::Pslldq => {
                let rd = xmm(instr, 0)?;
                let bytes = u32::from(instr.immediate8());
                self.op(asm::vector_eor(SCRATCH, SCRATCH, SCRATCH));
                if bytes >= 16 {
                    self.op(asm::vector_mov(rd, SCRATCH));
                } else if bytes != 0 {
                    // `ext` takes sixteen bytes of `rm:rn` from an offset.
                    let (low, high, from) = if mnemonic == M::Psrldq {
                        (rd, SCRATCH, bytes)
                    } else {
                        (SCRATCH, rd, 16 - bytes)
                    };
                    self.op(three(neon::EXT, rd, low, high) | (from << 11));
                }
            }
            M::Packsswb | M::Packssdw => {
                let rd = xmm(instr, 0)?;
                let src = self.vector_operand(instr, 1)?;
                let (low, high) = if mnemonic == M::Packsswb {
                    (neon::SQXTN8B, neon::SQXTN16B)
                } else {
                    (neon::SQXTN4H, neon::SQXTN8H)
                };
                // Built aside: the source may be the destination.
                self.op(two(low, SCRATCH, rd));
                self.op(two(high, SCRATCH, src));
                self.op(asm::vector_mov(rd, SCRATCH));
            }
            M::Pmulhw | M::Pmulhuw | M::Pmaddwd => {
                let rd = xmm(instr, 0)?;
                let src = self.vector_operand(instr, 1)?;
                let (low, high) = if mnemonic == M::Pmulhuw {
                    (neon::UMULL4S, neon::UMULL2_4S)
                } else {
                    (neon::SMULL4S, neon::SMULL2_4S)
                };
                self.op(three(low, SCRATCH, rd, src));
                self.op(three(high, WORK, rd, src));
                if mnemonic == M::Pmaddwd {
                    self.op(three(neon::ADDP4S, rd, SCRATCH, WORK));
                } else {
                    // The upper half of each 32-bit product.
                    self.op(three(neon::UZP2_8H, rd, SCRATCH, WORK));
                }
            }
            M::Pmuludq => {
                let rd = xmm(instr, 0)?;
                let src = self.vector_operand(instr, 1)?;
                // Lanes 0 and 2 of each, side by side, then widened.
                self.op(three(neon::UZP1_4S, SCRATCH, rd, rd));
                self.op(three(neon::UZP1_4S, WORK, src, src));
                self.op(three(neon::UMULL2D, rd, SCRATCH, WORK));
            }
            M::Psadbw => {
                let rd = xmm(instr, 0)?;
                let src = self.vector_operand(instr, 1)?;
                self.op(three(neon::UABD16B, rd, rd, src));
                self.op(two(neon::UADDLP8H, rd, rd));
                self.op(two(neon::UADDLP4S, rd, rd));
                self.op(two(neon::UADDLP2D, rd, rd));
            }
            M::Pshufb => {
                let rd = xmm(instr, 0)?;
                let src = self.vector_operand(instr, 1)?;
                // x86 takes the low four bits and zeroes on bit 7; `tbl`
                // zeroes any index past 15, which bit 7 kept makes it.
                self.op(asm::vector_movi(WORK, 0x8f));
                self.op(asm::vector_and(WORK, src, WORK));
                self.op(asm::tbl(rd, rd, WORK));
            }
            _ => return Err(unsupported(instr)),
        }
        Ok(())
    }

    /// The flags of a `comis`/`ucomis`, after the `fcmp`: `NZCV` by `axflag`,
    /// and `PF` set exactly when the operands were unordered, which `jp` is
    /// how compiled code asks.
    pub(super) fn compare_flags(&mut self) {
        // `V` marks unordered until `axflag` folds it away. The record gets 1
        // (odd parity, `PF` clear) when ordered and 0 when not.
        self.op(asm::cset(TAIL, Cond::Vc));
        self.op(asm::AXFLAG);
        self.shadow_value(TAIL);
    }

    /// Make the `PF`/`AF` record say: `PF` from `register`'s low byte, `AF`
    /// clear.
    fn shadow_value(&mut self, register: u32) {
        self.op(asm::mov(true, super::translate::PRES, register));
        self.op(asm::mov(true, super::translate::PTMP, register));
    }

    /// `cmpps` and its kin: each lane all ones or all zeroes, by the predicate
    /// in the immediate.
    fn float_compare(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        use Mnemonic as M;
        let mnemonic = instr.mnemonic();
        if instr.op_count() < 3 || instr.op2_kind() != OpKind::Immediate8 {
            return Err(unsupported(instr));
        }
        let rd = xmm(instr, 0)?;
        let src = self.vector_operand(instr, 1)?;
        let double = matches!(mnemonic, M::Cmppd | M::Cmpsd);
        let scalar = matches!(mnemonic, M::Cmpss | M::Cmpsd);
        let (eq, gt, ge) = if double {
            (neon::FCMEQ2D, neon::FCMGT2D, neon::FCMGE2D)
        } else {
            (neon::FCMEQ4S, neon::FCMGT4S, neon::FCMGE4S)
        };
        let predicate = instr.immediate8() & 7;
        match predicate & 3 {
            0 => self.op(three(eq, SCRATCH, rd, src)),
            // `a < b` is `b > a`.
            1 => self.op(three(gt, SCRATCH, src, rd)),
            2 => self.op(three(ge, SCRATCH, src, rd)),
            // Ordered: both are themselves.
            _ => {
                self.op(three(eq, SCRATCH, rd, rd));
                self.op(three(eq, WORK, src, src));
                self.op(asm::vector_and(SCRATCH, SCRATCH, WORK));
            }
        }
        // 3 is "unordered" and 4..6 the negations; 7 is "ordered".
        if matches!(predicate, 3..=6) {
            self.op(two(neon::NOT16B, SCRATCH, SCRATCH));
        }
        if scalar {
            self.op(asm::ins_element(
                if double { 3 } else { 2 },
                rd,
                0,
                SCRATCH,
                0,
            ));
        } else {
            self.op(asm::vector_mov(rd, SCRATCH));
        }
        Ok(())
    }

    /// The shuffles that pick lanes by the immediate.
    fn shuffle(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        use Mnemonic as M;
        let mnemonic = instr.mnemonic();
        let rd = xmm(instr, 0)?;
        let src = self.vector_operand(instr, 1)?;
        let select = u32::from(instr.immediate8());
        // Built aside: any source may be the destination.
        match mnemonic {
            M::Shufps => {
                for lane in 0..4 {
                    let from = if lane < 2 { rd } else { src };
                    self.op(asm::ins_element(
                        2,
                        WORK,
                        lane,
                        from,
                        (select >> (2 * lane)) & 3,
                    ));
                }
            }
            M::Shufpd => {
                self.op(asm::ins_element(3, WORK, 0, rd, select & 1));
                self.op(asm::ins_element(3, WORK, 1, src, (select >> 1) & 1));
            }
            _ => {
                // One half is shuffled, the other copied.
                let base = if mnemonic == M::Pshufhw { 4 } else { 0 };
                self.op(asm::vector_mov(WORK, src));
                for lane in 0..4 {
                    self.op(asm::ins_element(
                        1,
                        WORK,
                        base + lane,
                        src,
                        base + ((select >> (2 * lane)) & 3),
                    ));
                }
            }
        }
        self.op(asm::vector_mov(rd, WORK));
        Ok(())
    }
}
