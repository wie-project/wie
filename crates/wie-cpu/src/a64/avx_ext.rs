//! The rest of AVX and AVX2: permutes picked by a vector, blends whose
//! immediate spans both lanes, gathers, the reductions of a `ymm`, the compare
//! predicates `cmpps` lacks, and the conversions whose two sides differ in
//! width.
//!
//! The memory operand is loaded before anything is written, so a fault leaves
//! the instruction undone.

use iced_x86::{Code, Instruction, Mnemonic, OpKind, Register};

use super::asm::{self, Bitfield, Size};
use super::avx2::vector_register;
use super::flags::LiveFlags;
use super::neon;
use super::translate::{ADDR, AUX, Emitter, IMM, TranslateError, unsupported};
use super::vex::{HI_DST, HI_SRC, WORK};

/// Further scratch registers. The legacy lowerings own all three.
const S0: u32 = 16;
const S1: u32 = 17;
const S2: u32 = 18;
/// A gather's base address, or a borrowed `FPCR`: nothing below touches it.
const PTR: u32 = 29;

const TBL_1: u32 = 0x4E00_0000;
const TBL_2: u32 = 0x4E00_2000;
const MUL_4S: u32 = 0x4EA0_9C00;
const BSL: u32 = 0x6E60_1C00;
const DUP_2D_0: u32 = 0x4E08_0400;
const DUP_2D_1: u32 = 0x4E18_0400;
const FCVTL2_2D: u32 = 0x4E61_7800;
const SXTL2_2D: u32 = 0x4F20_A400;
const FCVTL_4S: u32 = 0x0E21_7800;
const FCVTL2_4S: u32 = 0x4E21_7800;
const FCVTN_4H: u32 = 0x0E21_6800;
const FMOV_D: u32 = 0x1E60_4000;
const MRS_FPCR: u32 = 0xD53B_4400;
const MSR_FPCR: u32 = 0xD51B_4400;

fn three(base: u32, rd: u32, rn: u32, rm: u32) -> u32 {
    base | (rm << 16) | (rn << 5) | rd
}

fn two(base: u32, rd: u32, rn: u32) -> u32 {
    base | (rn << 5) | rd
}

/// Both halves, the high one only for a 256-bit form, and first: its result
/// waits in [`HI_DST`] while the low one is built in [`WORK`].
fn halves(wide: bool) -> &'static [(bool, u32)] {
    if wide {
        &[(true, HI_DST), (false, WORK)]
    } else {
        &[(false, WORK)]
    }
}

/// The legacy instruction `code`, `xmm0` and `xmm1` its operands, with the
/// immediate of `instr` when it has one.
fn twin_of(instr: &Instruction, code: Code) -> Instruction {
    let mut twin = *instr;
    twin.set_code(code);
    twin.set_op0_kind(OpKind::Register);
    twin.set_op1_kind(OpKind::Register);
    twin.set_op1_register(Register::XMM1);
    if twin.op0_register().is_xmm() || twin.op0_register().is_ymm() {
        twin.set_op0_register(Register::XMM0);
    }
    if twin.op_count() > 2 {
        twin.set_op2_kind(OpKind::Immediate8);
    }
    twin
}

impl Emitter {
    /// `Err` when the instruction is not one of these.
    pub(super) fn avx_ext(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        use Mnemonic as M;
        let is_ymm = |operand: u32| {
            instr.op_kind(operand) == OpKind::Register && instr.op_register(operand).is_ymm()
        };
        let wide = is_ymm(0);
        match instr.mnemonic() {
            M::Vpermd | M::Vpermps => self.permute_dwords(instr),
            M::Vpermilps | M::Vpermilpd => self.permute_in_lane(instr, wide, flags_live),
            M::Vpblendd => self.blend_by_bits(instr, wide, 2),
            M::Vblendps if wide => self.blend_by_bits(instr, true, 2),
            M::Vblendpd if wide => self.blend_by_bits(instr, true, 3),
            M::Vcmpps | M::Vcmppd | M::Vcmpss | M::Vcmpsd if instr.immediate8() >= 8 => {
                self.compare_extended(instr, wide)
            }
            M::Vpsllw
            | M::Vpslld
            | M::Vpsllq
            | M::Vpsrlw
            | M::Vpsrld
            | M::Vpsrlq
            | M::Vpsraw
            | M::Vpsrad
                if wide && instr.op2_kind() == OpKind::Memory =>
            {
                self.shift_by_memory(instr, flags_live)
            }
            M::Vcvtps2pd | M::Vcvtdq2pd if wide => {
                let (low, high) = if instr.mnemonic() == M::Vcvtps2pd {
                    (neon::FCVTL2D, FCVTL2_2D)
                } else {
                    (neon::SXTL2D, SXTL2_2D)
                };
                self.widen_floats(instr, low, high, wide, 16)?;
                Ok(())
            }
            M::Vcvtph2ps => {
                self.widen_floats(instr, FCVTL_4S, FCVTL2_4S, wide, if wide { 16 } else { 8 })
            }
            M::Vcvtps2ph => self.narrow_to_half(instr),
            M::Vmovmskps | M::Vmovmskpd if is_ymm(1) => self.sign_mask(instr, flags_live),
            M::Vpgatherdd
            | M::Vpgatherdq
            | M::Vpgatherqd
            | M::Vpgatherqq
            | M::Vgatherdps
            | M::Vgatherdpd
            | M::Vgatherqps
            | M::Vgatherqpd => self.gather(instr),
            M::Vmaskmovdqu => {
                let data = vector_register(instr, 1)?;
                let mask = vector_register(instr, 2)?;
                self.masked_bytes(instr, data, mask, 16)
            }
            M::Vzeroall => {
                self.zero_all_ymm_hi();
                for register in 0..16 {
                    self.op(asm::vector_movi(register, 0));
                }
                Ok(())
            }
            _ => Err(unsupported(instr)),
        }
    }

    /// Turn dword indices into the byte indices `tbl` wants. The caller has cut
    /// each to its bits and multiplied it by four; `ones` is a scratch register.
    fn dword_indices(&mut self, indices: &[u32], ones: u32) {
        self.op(asm::vector_movi(ones, 1));
        for &index in indices {
            self.op(three(MUL_4S, index, index, ones));
        }
        self.imm(AUX, 0x0302_0100);
        self.op(asm::dup_general(ones, AUX, 2));
        for &index in indices {
            self.op(asm::vector_add(true, 2, index, index, ones));
        }
    }

    /// `vpermd`/`vpermps`: eight dwords, each picked from all eight.
    fn permute_dwords(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let dest = vector_register(instr, 0)?;
        let indices = vector_register(instr, 1)?;
        // The table is two registers in a row.
        let high = self.half(instr, 2, true, 16, S1)?;
        let low = self.half(instr, 2, false, 16, S0)?;
        debug_assert_eq!(high, S1);
        if low != S0 {
            self.op(asm::vector_mov(S0, low));
        }
        self.ymm_page();
        self.ymm_slot(true, HI_DST, indices);
        for (to, from) in [(HI_DST, HI_DST), (WORK, indices)] {
            // The low three bits, times four.
            self.op(asm::vector_shift(true, false, 2, to, from, 29));
            self.op(asm::vector_shift(false, false, 2, to, to, 27));
        }
        self.dword_indices(&[HI_DST, WORK], HI_SRC);
        self.op(three(TBL_2, HI_DST, S0, HI_DST));
        self.op(three(TBL_2, WORK, S0, WORK));
        self.commit(dest, WORK, Some(HI_DST));
        Ok(())
    }

    /// `vpermilps`/`vpermilpd`: each lane shuffled within itself, by the
    /// immediate or by a vector.
    fn permute_in_lane(
        &mut self,
        instr: &Instruction,
        wide: bool,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        let doubles = instr.mnemonic() == Mnemonic::Vpermilpd;
        let dest = vector_register(instr, 0)?;
        if instr.op2_kind() == OpKind::Immediate8 {
            let mut twin = twin_of(instr, Code::Pshufd_xmm_xmmm128_imm8);
            for &(high, result) in halves(wide) {
                // `pshufd` works in the first two scratch registers.
                let source = self.half(instr, 1, high, 16, HI_SRC)?;
                let imm = instr.immediate8();
                twin.set_immediate8(if doubles {
                    // A qword is two dwords.
                    let pair = |bit: u8| if (imm >> bit) & 1 != 0 { 0xE } else { 0x4 };
                    let first = if high { 2 } else { 0 };
                    pair(first) | (pair(first + 1) << 4)
                } else {
                    imm
                });
                self.on_registers(&twin, [result, source], flags_live)?;
            }
            self.commit(dest, WORK, wide.then_some(HI_DST));
            return Ok(());
        }
        for &(high, result) in halves(wide) {
            let control = self.half(instr, 2, high, 16, S2)?;
            let source = self.half(instr, 1, high, 16, S0)?;
            if doubles {
                // Bit 1 of each qword, smeared over it, picks the upper one.
                self.op(asm::vector_shift(true, false, 3, result, control, 62));
                self.op(asm::vector_shift(false, true, 3, result, result, 63));
                self.op(two(DUP_2D_1, S1, source));
                self.op(two(DUP_2D_0, HI_SRC, source));
                self.op(three(BSL, result, S1, HI_SRC));
            } else {
                self.op(asm::vector_shift(true, false, 2, result, control, 30));
                self.op(asm::vector_shift(false, false, 2, result, result, 28));
                self.dword_indices(&[result], HI_SRC);
                self.op(three(TBL_1, result, source, result));
            }
        }
        self.commit(dest, WORK, wide.then_some(HI_DST));
        Ok(())
    }

    /// `vpblendd`, `vblendps`, `vblendpd`: one immediate bit an element.
    fn blend_by_bits(
        &mut self,
        instr: &Instruction,
        wide: bool,
        size: u32,
    ) -> Result<(), TranslateError> {
        let dest = vector_register(instr, 0)?;
        let lanes = 16_u32 >> size;
        for &(high, result) in halves(wide) {
            let second = self.half(instr, 2, high, 16, S0)?;
            let first = self.half(instr, 1, high, 16, S1)?;
            self.op(asm::vector_mov(result, first));
            let bits = u32::from(instr.immediate8()) >> if high { lanes } else { 0 };
            for lane in (0..lanes).filter(|lane| (bits >> lane) & 1 != 0) {
                self.op(asm::ins_element(size, result, lane, second, lane));
            }
        }
        self.commit(dest, WORK, wide.then_some(HI_DST));
        Ok(())
    }

    /// The compare predicates from 8 up. Bit 4 only says which NaNs raise the
    /// invalid exception.
    fn compare_extended(&mut self, instr: &Instruction, wide: bool) -> Result<(), TranslateError> {
        use Mnemonic as M;
        let mnemonic = instr.mnemonic();
        let double = matches!(mnemonic, M::Vcmppd | M::Vcmpsd);
        let scalar = matches!(mnemonic, M::Vcmpss | M::Vcmpsd);
        let (eq, gt, ge) = if double {
            (neon::FCMEQ2D, neon::FCMGT2D, neon::FCMGE2D)
        } else {
            (neon::FCMEQ4S, neon::FCMGT4S, neon::FCMGE4S)
        };
        let bytes = match (scalar, double) {
            (false, _) => 16,
            (true, true) => 8,
            (true, false) => 4,
        };
        let dest = vector_register(instr, 0)?;
        for &(high, result) in halves(wide) {
            let b = self.half(instr, 2, high, bytes, S0)?;
            let a = self.half(instr, 1, high, 16, S1)?;
            let predicate = instr.immediate8() & 15;
            match predicate {
                0 | 4 => self.op(three(eq, S2, a, b)),
                1 | 5 => self.op(three(gt, S2, b, a)),
                2 | 6 => self.op(three(ge, S2, b, a)),
                3 | 7 => {
                    // Ordered: both are themselves.
                    self.op(three(eq, S2, a, a));
                    self.op(three(eq, result, b, b));
                    self.op(asm::vector_and(S2, S2, result));
                }
                8 | 12 => {
                    // Ordered and different.
                    self.op(three(gt, S2, a, b));
                    self.op(three(gt, result, b, a));
                    self.op(asm::vector_orr(S2, S2, result));
                }
                9 | 13 => self.op(three(ge, S2, a, b)),
                10 | 14 => self.op(three(gt, S2, a, b)),
                _ => self.op(asm::vector_movi(S2, 0)),
            }
            if matches!(predicate, 3..=6 | 8..=10 | 15) {
                self.op(two(neon::NOT16B, S2, S2));
            }
            if scalar {
                self.op(asm::vector_mov(result, a));
                self.op(asm::ins_element(2 + u32::from(double), result, 0, S2, 0));
            } else {
                self.op(asm::vector_mov(result, S2));
            }
        }
        self.commit(dest, WORK, wide.then_some(HI_DST));
        Ok(())
    }

    /// A 256-bit shift whose count is the low half of 16 bytes of memory.
    fn shift_by_memory(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        use Mnemonic as M;
        let dest = vector_register(instr, 0)?;
        let source = vector_register(instr, 1)?;
        let twin = twin_of(
            instr,
            match instr.mnemonic() {
                M::Vpsllw => Code::Psllw_xmm_xmmm128,
                M::Vpslld => Code::Pslld_xmm_xmmm128,
                M::Vpsllq => Code::Psllq_xmm_xmmm128,
                M::Vpsrlw => Code::Psrlw_xmm_xmmm128,
                M::Vpsrld => Code::Psrld_xmm_xmmm128,
                M::Vpsrlq => Code::Psrlq_xmm_xmmm128,
                M::Vpsraw => Code::Psraw_xmm_xmmm128,
                _ => Code::Psrad_xmm_xmmm128,
            },
        );
        self.vector_access(instr, 16, true, HI_SRC)?;
        self.ymm_page();
        self.ymm_slot(true, HI_DST, source);
        self.op(asm::vector_mov(WORK, source));
        self.on_registers(&twin, [HI_DST, HI_SRC], flags_live)?;
        self.on_registers(&twin, [WORK, HI_SRC], flags_live)?;
        self.commit(dest, WORK, Some(HI_DST));
        Ok(())
    }

    /// Conversions to elements twice as wide: `low` takes the lower half of the
    /// source and `high` the upper one. `vcvtdq2pd` still has integers then.
    fn widen_floats(
        &mut self,
        instr: &Instruction,
        low: u32,
        high: u32,
        wide: bool,
        bytes: u32,
    ) -> Result<(), TranslateError> {
        let dest = vector_register(instr, 0)?;
        let source = self.half(instr, 1, false, bytes, S0)?;
        let integers = instr.mnemonic() == Mnemonic::Vcvtdq2pd;
        let parts: &[(u32, u32)] = &[(WORK, low), (HI_DST, high)];
        for &(result, convert) in &parts[..1 + usize::from(wide)] {
            self.op(two(convert, result, source));
            if integers {
                self.op(two(neon::SCVTF2D, result, result));
            }
        }
        self.commit(dest, WORK, wide.then_some(HI_DST));
        Ok(())
    }

    /// `vcvtps2ph`: singles to halves, rounded as the immediate says.
    fn narrow_to_half(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let source = vector_register(instr, 1)?;
        let wide = instr.op1_register().is_ymm();
        let imm = instr.immediate8();
        if wide {
            self.ymm_page();
            self.ymm_slot(true, HI_SRC, source);
        }
        // Bit 2 keeps the mode of `MXCSR`; `RMode` has its two bits swapped.
        let own_mode = imm & 4 == 0;
        if own_mode {
            self.op(MRS_FPCR | AUX);
            self.op(asm::mov(true, PTR, AUX));
            self.imm(IMM, u64::from(((imm & 1) << 1) | ((imm >> 1) & 1)));
            // `bfi x29, x19, #22, #2`.
            self.op(asm::bitfield(true, Bitfield::Insert, PTR, IMM, 42, 1));
            self.op(MSR_FPCR | PTR);
        }
        self.op(two(FCVTN_4H, WORK, source));
        if wide {
            self.op(two(FCVTN_4H, HI_DST, HI_SRC));
            self.op(asm::ins_element(3, WORK, 1, HI_DST, 0));
        }
        if own_mode {
            self.op(MSR_FPCR | AUX);
        }
        if instr.op0_kind() == OpKind::Memory {
            return self.vector_access(instr, if wide { 16 } else { 8 }, false, WORK);
        }
        let dest = vector_register(instr, 0)?;
        self.commit(dest, WORK, None);
        Ok(())
    }

    /// `vmovmskps`/`vmovmskpd r32, ymm`: the legacy mask of each half.
    fn sign_mask(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        let source = vector_register(instr, 1)?;
        let rd = instr.op0_register().full_register().number() as u32;
        let (code, lanes) = if instr.mnemonic() == Mnemonic::Vmovmskps {
            (Code::Movmskps_r32_xmm, 4)
        } else {
            (Code::Movmskpd_r32_xmm, 2)
        };
        let twin = twin_of(instr, code);
        self.ymm_page();
        self.ymm_slot(true, HI_SRC, source);
        self.on_registers(&twin, [0, HI_SRC], flags_live)?;
        // Keep the high mask in a vector register across the low half.
        self.op(asm::fmov_from_gpr32(HI_DST, rd));
        self.on_registers(&twin, [0, source], flags_live)?;
        self.op(asm::fmov_to_gpr32(IMM, HI_DST));
        // `orr wd, wd, w19, lsl #lanes`.
        self.op(0x2A00_0000 | (IMM << 16) | (lanes << 10) | (rd << 5) | rd);
        Ok(())
    }

    /// The gathers: one load an element whose mask sign is set. Nothing is
    /// written before the last of them, so a fault restarts the whole.
    fn gather(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        use Mnemonic as M;
        let mnemonic = instr.mnemonic();
        let index_size: u32 = match mnemonic {
            M::Vpgatherdd | M::Vpgatherdq | M::Vgatherdps | M::Vgatherdpd => 2,
            _ => 3,
        };
        let data_size: u32 = match mnemonic {
            M::Vpgatherdd | M::Vpgatherqd | M::Vgatherdps | M::Vgatherqps => 2,
            _ => 3,
        };
        let index_register = instr.memory_index();
        // A `67h` address would wrap at 32 bits.
        if instr.memory_base().is_gpr32() || instr.op1_kind() != OpKind::Memory {
            return Err(unsupported(instr));
        }
        let index = match index_register.number() {
            n @ 0..16 if index_register.is_xmm() || index_register.is_ymm() => n as u32,
            _ => return Err(unsupported(instr)),
        };
        let dest = vector_register(instr, 0)?;
        let mask = vector_register(instr, 2)?;
        let wide = instr.op0_register().is_ymm();
        let vector_bytes = |ymm: bool| if ymm { 32_u32 } else { 16 };
        let lanes = (vector_bytes(index_register.is_ymm()) >> index_size)
            .min(vector_bytes(wide) >> data_size);

        let mut base = *instr;
        base.set_memory_index(Register::None);
        self.point(&base)?;
        self.op(asm::vector_mov(WORK, dest));
        self.ymm_page();
        if wide {
            self.ymm_slot(true, HI_DST, dest);
            self.ymm_slot(true, S0, mask);
        }
        if index_register.is_ymm() {
            self.ymm_slot(true, S1, index);
        }
        let scale = instr.memory_index_scale().trailing_zeros();
        let size = if data_size == 3 { Size::X } else { Size::W };
        let element = |size: u32, lane: u32| (((lane << 1) | 1) << size) << 16;
        for lane in 0..lanes {
            let half = 16 >> data_size;
            let (result, enabled) = if lane < half {
                (WORK, mask)
            } else {
                (HI_DST, S0)
            };
            // `umov`, the 64-bit form for a qword.
            let q = u32::from(data_size == 3) << 30;
            self.op(two(
                0x0E00_3C00 | q | element(data_size, lane % half),
                AUX,
                enabled,
            ));
            let skip = self.forward(asm::tbz(AUX, (8 << data_size) - 1));
            let half_indices = 16 >> index_size;
            let from = if lane < half_indices { index } else { S1 };
            // `smov x, v.s[lane]` or `umov x, v.d[lane]`.
            let read = if index_size == 2 {
                0x4E00_2C00
            } else {
                0x4E00_3C00
            };
            self.op(two(
                read | element(index_size, lane % half_indices),
                AUX,
                from,
            ));
            self.op(asm::add_sub(true, false, false, ADDR, PTR, AUX, scale));
            self.op(asm::mem_unscaled(size, true, AUX, ADDR, 0));
            self.op(asm::ins_from_gpr(data_size, result, lane % half, AUX));
            self.land(instr, skip)?;
        }
        if lanes << data_size == 8 {
            // Two dwords from two qword indices: the rest is cleared.
            self.op(two(FMOV_D, WORK, WORK));
        }
        self.commit(dest, WORK, wide.then_some(HI_DST));
        self.op(asm::vector_movi(mask, 0));
        self.zero_ymm_hi(mask);
        Ok(())
    }
}
