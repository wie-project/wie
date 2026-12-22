//! Scalar double and 128-bit register moves. `xmm0`..`xmm15` are `v0`..`v15`.

use iced_x86::{Instruction, Mnemonic, OpKind, Register};

use super::asm::{self, Float, Size};
use super::int::{access_size, address, gpr};
use super::translate::{ADDR, AUX, Emitter, TranslateError, unsupported};

/// Scratch vector register.
const TEMP: u32 = 16;
/// Scratch vector register for a shuffle's byte indices, kept apart from
/// `TEMP` because the table being permuted may have been loaded into it.
const INDEX: u32 = 17;

/// The lane width of a packed-integer op, in log2 bytes: the suffix says it.
fn lane_size(mnemonic: Mnemonic) -> u32 {
    match mnemonic {
        Mnemonic::Paddb
        | Mnemonic::Psubb
        | Mnemonic::Pcmpeqb
        | Mnemonic::Punpcklbw
        | Mnemonic::Punpckhbw => 0,
        Mnemonic::Paddw
        | Mnemonic::Psubw
        | Mnemonic::Pcmpeqw
        | Mnemonic::Punpcklwd
        | Mnemonic::Punpckhwd => 1,
        Mnemonic::Paddd | Mnemonic::Psubd | Mnemonic::Pcmpeqd => 2,
        Mnemonic::Paddq | Mnemonic::Psubq => 3,
        _ => 2,
    }
}

pub(super) fn xmm(instr: &Instruction, reg: Register) -> Result<u32, TranslateError> {
    match reg.number() {
        n @ 0..16 if reg.is_xmm() => Ok(super::translate::alias_xmm(n as u32)),
        _ => Err(unsupported(instr)),
    }
}

impl Emitter {
    pub(super) fn vector_access(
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
            (Some(base), None)
                if !a.segment && a.disp >= 0 && a.disp % size == 0 && a.disp / size < 4096 =>
            {
                self.guard(Some(base), bytes, load);
                self.op(access(base, (a.disp / size) as u32));
            }
            // Base plus a scaled index plus a displacement: same fold as the
            // integer path, one word cheaper than summing the whole address.
            (Some(base), Some((index, scale)))
                if !a.segment
                    && (0..4096).contains(&a.disp)
                    && (scale == 0 || scale == size.trailing_zeros())
                    && !crate::a64::translate::guard_enabled() =>
            {
                let base = if a.disp == 0 {
                    base
                } else {
                    let disp = a.disp as u32;
                    self.op(asm::add_sub_imm(true, false, false, ADDR, base, disp));
                    ADDR
                };
                self.op(asm::vector_indexed(
                    bytes,
                    load,
                    rt,
                    base,
                    index,
                    scale != 0,
                ));
            }
            _ => {
                let index = self.lea_for(&a, size);
                self.guard(None, bytes, load);
                self.op(access(ADDR, index));
            }
        }
        Ok(())
    }

    /// The source operand as a register, loading a memory operand into `TEMP`.
    fn vector_source(&mut self, instr: &Instruction) -> Result<u32, TranslateError> {
        if instr.op1_kind() == OpKind::Memory {
            let bytes = if instr.memory_size().size() == 16 {
                16
            } else {
                8
            };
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

    /// `pshufd`: four 32-bit lane selectors out of the immediate. Common
    /// patterns lower to 1–2 NEON instructions; general masks load from the
    /// literal pool for `tbl`.
    fn pshufd(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let rd = xmm(instr, instr.op0_register())?;
        let src = self.vector_source(instr)?;
        let imm = instr.immediate8();
        match imm {
            // Identity: `[0, 1, 2, 3]`.
            0xE4 => {
                if rd != src {
                    self.op(asm::vector_mov(rd, src));
                }
                return Ok(());
            }
            // Broadcast a single 32-bit lane: `[k, k, k, k]`.
            0x00 | 0x55 | 0xAA | 0xFF => {
                self.op(asm::vector_dup_s(rd, src, u32::from(imm & 3)));
                return Ok(());
            }
            // Swap 64-bit halves: `[2, 3, 0, 1]`.
            0x4E => {
                self.op(asm::vector_ext(rd, src, src, 8));
                return Ok(());
            }
            // Swap 32-bit pairs within each 64-bit half: `[1, 0, 3, 2]`.
            0xB1 => {
                self.op(asm::vector_rev64_s(rd, src));
                return Ok(());
            }
            // Full 4-lane reverse: `[3, 2, 1, 0]`.
            0x1B => {
                self.op(asm::vector_rev64_s(rd, src));
                self.op(asm::vector_ext(rd, rd, rd, 8));
                return Ok(());
            }
            _ => {}
        }
        let mut halves = [0_u64; 2];
        for lane in 0..4_u32 {
            let select = u32::from((imm >> (2 * lane)) & 3);
            for byte in 0..4_u32 {
                let index = u64::from(4 * select + byte);
                halves[(lane / 2) as usize] |= index << (8 * (4 * (lane % 2) + byte));
            }
        }
        self.literal(halves[0], AUX);
        self.op(asm::fmov_from_gpr64(INDEX, AUX));
        self.literal(halves[1], AUX);
        self.op(asm::ins_from_gpr(3, INDEX, 1, AUX));
        self.op(asm::tbl(rd, src, INDEX));
        Ok(())
    }

    /// `psll*`/`psrl*`/`psra*`, by an immediate or by the count in an `xmm`.
    ///
    /// x86 masks the count to the lane: shifting a 16-bit lane left by 16 or
    /// more clears it, and shifting it *arithmetically* right by that much
    /// leaves the sign in every bit. AArch64 has no shift-left by the full lane
    /// width (the immediate stops one short), so that case clears the register;
    /// the two right shifts do, so they are clamped and emitted.
    fn lane_shift(
        &mut self,
        instr: &Instruction,
        mnemonic: Mnemonic,
    ) -> Result<(), TranslateError> {
        let rd = xmm(instr, instr.op0_register())?;
        let size = match mnemonic {
            Mnemonic::Psllw | Mnemonic::Psrlw | Mnemonic::Psraw => 1,
            Mnemonic::Pslld | Mnemonic::Psrld | Mnemonic::Psrad => 2,
            _ => 3,
        };
        let left = matches!(
            mnemonic,
            Mnemonic::Psllw | Mnemonic::Pslld | Mnemonic::Psllq
        );
        let arith = matches!(mnemonic, Mnemonic::Psraw | Mnemonic::Psrad);
        let esize = 8_u32 << size; // the lane width in bits
        if instr.op1_kind() != OpKind::Immediate8 {
            // The count is the low 64 bits of the source and applies unmasked
            // to every lane, so a count past the lane width clears (or sign
            // fills) that lane. It is narrowed to a byte with saturation, so
            // that one far past the width stays past it. Broadcasting that byte
            // and clamping it to 127 keeps it a positive signed amount — the
            // per-lane shift saturates at the lane width beyond it — and a right
            // shift negates it, so one `ushl`/`sshl` covers both directions.
            // Nothing here touches the flags, which these packed shifts leave
            // alone.
            let src = self.vector_source(instr)?;
            // `uqxtn` from 64 bits to 32, to 16, to 8.
            self.op(0x7EA1_4800 | (src << 5) | TEMP);
            self.op(0x7E61_4800 | (TEMP << 5) | TEMP);
            self.op(0x7E21_4800 | (TEMP << 5) | TEMP);
            self.op(asm::vector_movi(INDEX, 0x7f));
            // `dup v.16b, v.b[0]`.
            self.op(0x4E01_0400 | (TEMP << 5) | TEMP);
            self.op(asm::vector_umin(1, TEMP, INDEX, TEMP));
            if !left {
                self.op(asm::vector_movi(INDEX, 0));
                self.op(asm::vector_sub(true, 0, TEMP, INDEX, TEMP));
            }
            self.op(asm::vector_shift_var(arith, size, rd, rd, TEMP));
            return Ok(());
        }
        let count = u32::from(instr.immediate8()) % 256;
        if count == 0 {
            return Ok(());
        }
        if left {
            if count < esize {
                self.op(asm::vector_shift(true, false, size, rd, rd, count));
            } else {
                // Shifted out entirely.
                self.op(asm::vector_eor(rd, rd, rd));
            }
        } else {
            // `ushr`/`sshr` take the full lane width, so clamping is exact.
            self.op(asm::vector_shift(
                false,
                arith,
                size,
                rd,
                rd,
                count.min(esize),
            ));
        }
        Ok(())
    }

    /// `cvtsi2ss`: the 32-bit source, converted and dropped into the low lane,
    /// which keeps the rest of the destination like the x86 instruction.
    fn cvtsi2ss(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let rd = xmm(instr, instr.op0_register())?;
        let (src, wide) = if instr.op1_kind() == OpKind::Memory {
            let size = access_size(instr)?;
            if !matches!(size, Size::W | Size::X) {
                return Err(unsupported(instr));
            }
            let a = address(instr)?;
            self.access(&a, size, true, INDEX);
            (INDEX, size == Size::X)
        } else {
            gpr(instr, instr.op1_register())?
        };
        // `sf` (bit 31) picks the 64-bit source: `scvtf s, x`.
        self.op(asm::scvtf_from_gpr32(INDEX, src) | (u32::from(wide) << 31));
        self.op(asm::ins_element(2, rd, 0, INDEX, 0));
        Ok(())
    }

    /// `cvtsi2sd`: the double of a signed 32- or 64-bit integer, merged into the
    /// low half of the destination (x86 keeps the upper 64 bits).
    fn cvtsi2sd(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let rd = xmm(instr, instr.op0_register())?;
        let (src, wide) = if instr.op1_kind() == OpKind::Memory {
            let size = access_size(instr)?;
            if !matches!(size, Size::W | Size::X) {
                return Err(unsupported(instr));
            }
            let a = address(instr)?;
            self.access(&a, size, true, INDEX);
            (INDEX, size == Size::X)
        } else {
            gpr(instr, instr.op1_register())?
        };
        self.op(asm::scvtf_to_double(wide, INDEX, src));
        // Lane size 3 is the 64-bit element: 2 would take only the low 32 bits
        // of the double, which is what `cvtsi2ss` wants and this does not.
        self.op(asm::ins_element(3, rd, 0, INDEX, 0));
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
            Mnemonic::Cvtsi2sd => return self.cvtsi2sd(instr),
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
                Mnemonic::Movsd | Mnemonic::Movlpd => 8,
                Mnemonic::Movapd
                | Mnemonic::Movaps
                | Mnemonic::Movupd
                | Mnemonic::Movups
                | Mnemonic::Movdqa
                | Mnemonic::Movdqu
                // Non-temporal stores: the cache hint is architecturally
                // invisible, so they are plain 16-byte stores. Left untranslated
                // they cost one interpreter round trip each (SDL_FillRect).
                | Mnemonic::Movntps
                | Mnemonic::Movntpd
                | Mnemonic::Movntdq => 16,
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
            // `movlpd` loads the low lane and leaves the upper one alone, where
            // `movsd` clears it — the one thing that separates the two.
            Mnemonic::Movlpd if instr.op1_kind() == OpKind::Memory => {
                let a = address(instr)?;
                self.lea(&a, ADDR);
                self.guard(None, 8, true);
                self.op(asm::scalar_mem(3, true, TEMP, ADDR, 0));
                self.op(asm::ins_element(3, rd, 0, TEMP, 0));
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
                let size = lane_size(mnemonic);
                let src = self.vector_source(instr)?;
                self.op(asm::vector_add(true, size, rd, rd, src));
            }
            Mnemonic::Psubb | Mnemonic::Psubw | Mnemonic::Psubd | Mnemonic::Psubq => {
                let size = lane_size(mnemonic);
                let src = self.vector_source(instr)?;
                self.op(asm::vector_sub(true, size, rd, rd, src));
            }
            Mnemonic::Pand => {
                let src = self.vector_source(instr)?;
                self.op(asm::vector_and(rd, rd, src));
            }
            Mnemonic::Por => {
                let src = self.vector_source(instr)?;
                self.op(asm::vector_orr(rd, rd, src));
            }
            // `pandn` is `~dst & src`, one `bic` with the operands swapped and
            // a copy back, since the destination is also a source.
            Mnemonic::Pandn => {
                let src = self.vector_source(instr)?;
                self.op(asm::vector_bic(TEMP, src, rd));
                self.op(asm::vector_mov(rd, TEMP));
            }
            Mnemonic::Punpcklbw
            | Mnemonic::Punpckhbw
            | Mnemonic::Punpcklwd
            | Mnemonic::Punpckhwd
            | Mnemonic::Punpckldq
            | Mnemonic::Punpckhdq
            | Mnemonic::Punpcklqdq
            | Mnemonic::Punpckhqdq => {
                let high = matches!(
                    mnemonic,
                    Mnemonic::Punpckhbw
                        | Mnemonic::Punpckhwd
                        | Mnemonic::Punpckhdq
                        | Mnemonic::Punpckhqdq
                );
                let size = match mnemonic {
                    Mnemonic::Punpcklbw | Mnemonic::Punpckhbw => 0,
                    Mnemonic::Punpcklwd | Mnemonic::Punpckhwd => 1,
                    Mnemonic::Punpckldq | Mnemonic::Punpckhdq => 2,
                    _ => 3,
                };
                let src = self.vector_source(instr)?;
                self.op(asm::vector_zip(high, size, rd, rd, src));
            }
            Mnemonic::Pcmpeqb | Mnemonic::Pcmpeqw | Mnemonic::Pcmpeqd => {
                let size = lane_size(mnemonic);
                let src = self.vector_source(instr)?;
                self.op(asm::vector_cmeq(size, rd, rd, src));
            }
            // `packuswb`: signed words saturated into unsigned bytes, the
            // destination's eight first and the source's behind them.
            Mnemonic::Packuswb => {
                let src = self.vector_source(instr)?;
                self.op(asm::sqxtun(false, rd, rd));
                self.op(asm::sqxtun(true, rd, src));
            }
            Mnemonic::Psllw
            | Mnemonic::Pslld
            | Mnemonic::Psllq
            | Mnemonic::Psrlw
            | Mnemonic::Psrld
            | Mnemonic::Psrlq
            | Mnemonic::Psraw
            | Mnemonic::Psrad => {
                self.lane_shift(instr, mnemonic)?;
            }
            Mnemonic::Comisd | Mnemonic::Ucomisd => {
                let src = self.vector_source(instr)?;
                self.op(asm::fcmp(rd, src));
                self.compare_flags();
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
