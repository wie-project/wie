//! The packed string compares. [`Emitter::pcmpstr`] does every mode of the four;
//! `pcmpistri` in the modes `strlen`, `strstr` and their kin use has a shorter
//! lowering of its own:
//!
//! | `imm8` | elements | aggregation | result |
//! | --- | --- | --- | --- |
//! | 0x0C, 0x0E | bytes | equal ordered (`strstr`) | lowest index |
//! | 0x40, 0x42 | bytes | equal any | highest index |
//! | 0x41, 0x43 | words | equal any | highest index |
//! | 0x15 | unsigned words | ranges, negated | lowest index |
//!
//! `xmm1` is the needle, set or range list and ends at its first zero element,
//! so that lowering walks it and leaves there: a short one costs little. For
//! "equal ordered" it builds the mask of *failed* positions: a needle element
//! past the haystack's terminator fails, one past the last element passes. For
//! the others it builds the mask of positions found.

use iced_x86::{Instruction, Mnemonic, OpKind};
use smallvec::SmallVec;

use super::asm::{self, Bitfield, Cond, ZR};
use super::flags::LiveFlags;
use super::translate::{AUX, Emitter, IMM, PRES, PTMP, TAIL, TranslateError};

/// Scratch vector registers; `v16` may hold a memory operand.
const MEMORY: u32 = 16;
const FOUND: u32 = 17;
const ROW: u32 = 18;
const ENDED: u32 = 19;
const ZERO: u32 = 22;

/// Guest GPR indices (`rax`, `rcx`, `rdx`) and scratch GPRs (`A`, `B`, `C`).
const RAX: u32 = 0;
const RCX: u32 = 1;
const RDX: u32 = 2;
const LEN_A: u32 = 26;
const LEN_B: u32 = 27;
const CNT: u32 = 28;

fn three(base: u32, rd: u32, rn: u32, rm: u32) -> u32 {
    base | (rm << 16) | (rn << 5) | rd
}

const CMEQ_16B: u32 = 0x6E20_8C00;
const CMHS_16B: u32 = 0x6E20_3C00;
const CMHS_8H: u32 = 0x6E60_3C00;
const CMGE_16B: u32 = 0x4E20_3C00;
const CMHI_16B: u32 = 0x6E20_3400;
const AND_16B: u32 = 0x4E20_1C00;
const EOR_16B: u32 = 0x6E20_1C00;
/// A second scratch vector, for the upper bound of a range or lane indices.
const BOUND: u32 = 23;
const ORR_16B: u32 = 0x4EA0_1C00;
const BIC_16B: u32 = 0x4E60_1C00;
const EXT_16B: u32 = 0x6E00_0000;

/// `csneg wd, wn, wn, pl`: 32-bit `cneg wd, wn, mi` (negate when negative).
fn cneg_mi_32(rd: u32, rn: u32) -> u32 {
    0x5A80_0400 | (rn << 16) | ((Cond::Pl as u32) << 12) | (rn << 5) | rd
}

/// `cmeq vd, vn, #0` on bytes, or on words when `words`.
fn cmeq_zero(words: bool, rd: u32, rn: u32) -> u32 {
    0x4E20_9800 | (u32::from(words) << 22) | (rn << 5) | rd
}

fn not(rd: u32, rn: u32) -> u32 {
    0x6E20_5800 | (rn << 5) | rd
}

/// `shrn v.8b, v.8h, #4` then `fmov x, d`: four mask bits per byte of `vector`.
fn lane_mask(emitter: &mut Emitter, rd: u32, vector: u32) {
    emitter.op(0x0F0C_8400 | (vector << 5) | ROW);
    emitter.op(0x9E66_0000 | (ROW << 5) | rd);
}

/// `cmp xn, #0`.
fn compare_zero(rn: u32) -> u32 {
    0xF100_001F | (rn << 5)
}

const CSET_NE: u32 = 0x1A9F_07E0;
const CSET_EQ: u32 = 0x1A9F_17E0;

/// `orr wd, wn, wm, lsl #shift`.
fn orr_shifted(rd: u32, rn: u32, rm: u32, shift: u32) -> u32 {
    0x2A00_0000 | (rm << 16) | (shift << 10) | (rn << 5) | rd
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Aggregation {
    Ordered,
    Any,
    Ranges,
}

impl Emitter {
    pub(super) fn pcmpistri(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        // Bit 1 picks signed elements, which only a range can see.
        let imm = instr.immediate8();
        let (words, aggregation) = match imm {
            0x0C | 0x0E => (false, Aggregation::Ordered),
            0x40 | 0x42 => (false, Aggregation::Any),
            0x41 | 0x43 => (true, Aggregation::Any),
            0x15 => (true, Aggregation::Ranges),
            _ => return self.pcmpstr(instr, flags_live),
        };
        let lanes: u32 = if words { 8 } else { 16 };
        // Bytes to a lane, and the width bit of the lane-wise encodings.
        let width: u32 = if words { 2 } else { 1 };
        let wide = u32::from(words) << 22;
        // The `imm5` of an element index, for `umov` and `dup`.
        let element = |i: u32| (i << if words { 2 } else { 1 }) | width;
        let needle = super::sse::xmm(instr, instr.op0_register())?;
        let haystack = if instr.op1_kind() == OpKind::Memory {
            self.vector_access(instr, 16, true, MEMORY)?;
            MEMORY
        } else {
            super::sse::xmm(instr, instr.op1_register())?
        };

        // `ENDED`: every haystack lane at or after its first zero element.
        self.op(asm::vector_movi(ZERO, 0));
        self.op(cmeq_zero(words, ENDED, haystack));
        let mut shift = width;
        while shift < 16 {
            self.op(three(EXT_16B | ((16 - shift) << 11), ROW, ZERO, ENDED));
            self.op(three(ORR_16B, ENDED, ENDED, ROW));
            shift *= 2;
        }

        self.op(asm::vector_movi(FOUND, 0));
        // A range takes two elements of `xmm1`, and ends if either is zero.
        let per_row = if aggregation == Aggregation::Ranges {
            2
        } else {
            1
        };
        let mut leaves = SmallVec::<[usize; 16]>::new();
        for row in 0..lanes / per_row {
            let first = row * per_row;
            for i in first..first + per_row {
                // `umov w, needle[i]` and `cbz` out at the terminator.
                self.op(0x0E00_3C00 | (element(i) << 16) | (needle << 5) | IMM);
                leaves.push(self.code.len());
                self.op(0x3400_0000 | IMM);
            }
            // `dup row, needle[first]`.
            self.op(0x4E00_0400 | (element(first) << 16) | (needle << 5) | ROW);
            if aggregation == Aggregation::Ranges {
                // `haystack >= low` and `high >= haystack`.
                self.op(three(CMHS_8H, ROW, haystack, ROW));
                self.op(0x4E00_0400 | (element(first + 1) << 16) | (needle << 5) | BOUND);
                self.op(three(CMHS_8H, BOUND, BOUND, haystack));
                self.op(three(AND_16B, ROW, ROW, BOUND));
            } else {
                self.op(three(CMEQ_16B | wide, ROW, ROW, haystack));
            }
            self.op(three(BIC_16B, ROW, ROW, ENDED));
            if aggregation == Aggregation::Ordered {
                self.op(not(ROW, ROW));
                self.op(three(EXT_16B | ((first * width) << 11), ROW, ROW, ZERO));
            }
            self.op(three(ORR_16B, FOUND, FOUND, ROW));
        }
        let done = self.code.len();
        for leave in leaves {
            let offset = u32::try_from(done - leave).unwrap_or(0);
            if let Some(word) = self.code.get_mut(leave) {
                *word |= offset << 5;
            }
        }

        // "Equal ordered" collected the failures, and 0x15 negates.
        if aggregation != Aggregation::Any {
            self.op(not(FOUND, FOUND));
        }
        lane_mask(self, AUX, FOUND);
        // `log2` of the mask bits to a lane, so that an index is a shift.
        let per_lane: u32 = if words { 3 } else { 2 };
        let lsr = 0x5300_7C00 | (per_lane << 16);
        if aggregation == Aggregation::Any {
            // Highest: `63 - clz`, which is `63 ^ clz` below 64.
            self.op(0xDAC0_1000 | (AUX << 5) | TAIL);
            self.op(0x5200_1400 | (TAIL << 5) | TAIL);
            self.op(lsr | (TAIL << 5) | TAIL);
            self.op(0x5280_0000 | (lanes << 5) | IMM); // mov w, #lanes
            self.op(compare_zero(AUX));
            // `csel wcx, wtail, wimm, ne`.
            self.op(0x1A80_1000 | (IMM << 16) | (TAIL << 5) | RCX);
        } else {
            // Lowest: `rbit; clz` counts 64 for an empty mask, giving `lanes`.
            self.op(0xDAC0_0000 | (AUX << 5) | TAIL);
            self.op(0xDAC0_1000 | (TAIL << 5) | TAIL);
            self.op(lsr | (TAIL << 5) | RCX);
        }

        if flags_live.any() {
            // `SF`: `xmm1` ends inside the register.
            self.op(cmeq_zero(words, FOUND, needle));
            lane_mask(self, TAIL, FOUND);
            self.op(compare_zero(TAIL));
            self.op(CSET_NE | TAIL);
            self.op(orr_shifted(IMM, 31, TAIL, 31));
            // `ZF`: so does the haystack.
            lane_mask(self, TAIL, ENDED);
            self.op(compare_zero(TAIL));
            self.op(CSET_NE | TAIL);
            self.op(orr_shifted(IMM, IMM, TAIL, 30));
            // `CF` (stored inverted): any bit set. `OF`: bit 0.
            self.op(compare_zero(AUX));
            self.op(CSET_EQ | TAIL);
            self.op(orr_shifted(IMM, IMM, TAIL, 29));
            self.op(0x1200_0000 | (AUX << 5) | TAIL);
            self.op(orr_shifted(IMM, IMM, TAIL, 28));
            self.op(0xD51B_4200 | IMM);
            // `AF` and `PF` come out clear.
            if self.shadow_live() {
                asm::mov_imm(&mut self.code, PRES, 1);
                self.op(asm::mov(true, PTMP, 31));
            }
        }
        Ok(())
    }

    /// Any of the four, legacy or VEX, in any `imm8` mode.
    ///
    /// The lengths are `eax`/`edx` (absolute value, at most `lanes`) or end at
    /// the first zero element. The result is an index in `rcx` or a mask in
    /// `xmm0`; `CF`/`ZF`/`SF`/`OF`/`AF`/`PF` match
    /// [`crate::exec::sse_ext::exec_pcmpstr`].
    pub(super) fn pcmpstr(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        use Mnemonic as M;
        let explicit = matches!(instr.mnemonic(), M::Pcmpestri | M::Pcmpestrm);
        let gives_mask = matches!(instr.mnemonic(), M::Pcmpestrm | M::Pcmpistrm);
        let imm = instr.immediate8();
        let words = imm & 1 != 0;
        let signed = imm & 2 != 0;
        let agg = (imm >> 2) & 3;
        let polarity = (imm >> 4) & 3;
        let output_sel = (imm >> 6) & 1 != 0;
        let lanes: u32 = if words { 8 } else { 16 };
        let width: u32 = if words { 2 } else { 1 };
        let wide = u32::from(words) << 22;
        let element = |i: u32| (i << if words { 2 } else { 1 }) | width;

        let needle = super::sse::xmm(instr, instr.op0_register())?;
        let haystack = if instr.op1_kind() == OpKind::Memory {
            self.vector_access(instr, 16, true, MEMORY)?;
            MEMORY
        } else {
            super::sse::xmm(instr, instr.op1_register())?
        };

        // `log2` of the mask bits to a lane, so that an index is a shift.
        let per_lane: u32 = if words { 3 } else { 2 };
        let lsr = 0x5300_7C00 | (per_lane << 16);
        if explicit {
            // Clamp `|eax as i32|` -> `LEN_A` and `|edx as i32|` -> `LEN_B` to `0..=lanes`.
            asm::mov_imm(&mut self.code, IMM, u64::from(lanes));
            for (src, dst) in [(RAX, LEN_A), (RDX, LEN_B)] {
                self.op(asm::add_sub_imm(false, true, true, ZR, src, 0));
                self.op(cneg_mi_32(dst, src));
                self.op(asm::add_sub(false, true, true, ZR, dst, IMM, 0));
                self.op(asm::csel(false, dst, IMM, dst, Cond::Hi));
            }
        } else {
            // The first zero element; `rbit; clz` counts 64 when there is none,
            // which the shift turns into `lanes`.
            for (vector, dst) in [(needle, LEN_A), (haystack, LEN_B)] {
                self.op(cmeq_zero(words, FOUND, vector));
                lane_mask(self, dst, FOUND);
                self.op(asm::rbit(dst, dst));
                self.op(asm::clz(dst, dst));
                self.op(lsr | (dst << 5) | dst);
            }
        }

        // Lane index vector `[0, 1, ..., lanes-1]` in `BOUND`, then `VALID_B`
        // (`j < len_b`) in `ENDED` (reusing the `v19` slot).
        let (idx_lo, idx_hi) = if words {
            (0x0003_0002_0001_0000_u64, 0x0007_0006_0005_0004_u64)
        } else {
            (0x0706_0504_0302_0100_u64, 0x0F0E_0D0C_0B0A_0908_u64)
        };
        self.literal(idx_lo, AUX);
        self.op(asm::fmov_from_gpr64(BOUND, AUX));
        self.literal(idx_hi, AUX);
        self.op(asm::ins_from_gpr(3, BOUND, 1, AUX));

        // `dup row.<16b|8h>, w_len_b`; `cmhi valid_b, row, idx`.
        self.op(0x4E00_0C00 | (width << 16) | (LEN_B << 5) | ROW);
        self.op(three(CMHI_16B | wide, ENDED, ROW, BOUND));

        match agg {
            // Equal any: bit j set iff j < len_b && exists i < len_a: a[i] == b[j].
            0 => {
                self.op(asm::vector_movi(FOUND, 0));
                self.op(asm::mov(false, CNT, LEN_A));
                let mut leaves = SmallVec::<[usize; 16]>::new();
                for i in 0..lanes {
                    leaves.push(self.forward(asm::cbz_sized(false, CNT)));
                    self.op(asm::add_sub_imm(false, true, false, CNT, CNT, 1));
                    self.op(0x4E00_0400 | (element(i) << 16) | (needle << 5) | ROW);
                    self.op(three(CMEQ_16B | wide, ROW, ROW, haystack));
                    self.op(three(ORR_16B, FOUND, FOUND, ROW));
                }
                for leave in leaves {
                    self.land(instr, leave)?;
                }
                self.op(three(AND_16B, FOUND, FOUND, ENDED));
            }
            // Ranges: bit j set iff j < len_b && exists p < len_a/2: a[2p] <= b[j] <= a[2p+1].
            1 => {
                let cmp_ge = (if signed { CMGE_16B } else { CMHS_16B }) | wide;
                self.op(asm::vector_movi(FOUND, 0));
                self.op(asm::bitfield(false, Bitfield::Unsigned, CNT, LEN_A, 1, 31));
                let mut leaves = SmallVec::<[usize; 8]>::new();
                for p in 0..lanes / 2 {
                    leaves.push(self.forward(asm::cbz_sized(false, CNT)));
                    self.op(asm::add_sub_imm(false, true, false, CNT, CNT, 1));
                    self.op(0x4E00_0400 | (element(2 * p) << 16) | (needle << 5) | ROW);
                    self.op(three(cmp_ge, ROW, haystack, ROW));
                    self.op(0x4E00_0400 | (element(2 * p + 1) << 16) | (needle << 5) | BOUND);
                    self.op(three(cmp_ge, BOUND, BOUND, haystack));
                    self.op(three(AND_16B, ROW, ROW, BOUND));
                    self.op(three(ORR_16B, FOUND, FOUND, ROW));
                }
                for leave in leaves {
                    self.land(instr, leave)?;
                }
                self.op(three(AND_16B, FOUND, FOUND, ENDED));
            }
            // Equal each: (a_valid & b_valid & (a == b)) | (!a_valid & !b_valid).
            2 => {
                // `BOUND` still holds `idx`.
                self.op(0x4E00_0C00 | (width << 16) | (LEN_A << 5) | FOUND);
                self.op(three(CMHI_16B | wide, ROW, FOUND, BOUND));
                // `BOUND` = both_valid, `ROW` = both_invalid.
                self.op(three(AND_16B, BOUND, ROW, ENDED));
                self.op(three(ORR_16B, ROW, ROW, ENDED));
                self.op(not(ROW, ROW));
                self.op(three(CMEQ_16B | wide, FOUND, needle, haystack));
                self.op(three(AND_16B, FOUND, FOUND, BOUND));
                self.op(three(ORR_16B, FOUND, FOUND, ROW));
            }
            // Equal ordered (substring match): accumulate failed positions, then invert.
            _ => {
                self.op(asm::vector_movi(ZERO, 0));
                self.op(asm::vector_movi(FOUND, 0));
                self.op(asm::mov(false, CNT, LEN_A));
                let mut leaves = SmallVec::<[usize; 16]>::new();
                for i in 0..lanes {
                    leaves.push(self.forward(asm::cbz_sized(false, CNT)));
                    self.op(asm::add_sub_imm(false, true, false, CNT, CNT, 1));
                    self.op(0x4E00_0400 | (element(i) << 16) | (needle << 5) | ROW);
                    self.op(three(CMEQ_16B | wide, ROW, ROW, haystack));
                    self.op(three(AND_16B, ROW, ROW, ENDED));
                    self.op(not(ROW, ROW));
                    if i > 0 {
                        self.op(three(EXT_16B | ((i * width) << 11), ROW, ROW, ZERO));
                    }
                    self.op(three(ORR_16B, FOUND, FOUND, ROW));
                }
                for leave in leaves {
                    self.land(instr, leave)?;
                }
                self.op(not(FOUND, FOUND));
            }
        }

        // Apply polarity to obtain IntRes2 in `FOUND`.
        match polarity {
            0 | 2 => {}
            1 => self.op(not(FOUND, FOUND)),
            _ => self.op(three(EOR_16B, FOUND, FOUND, ENDED)),
        }

        // Extract 64-bit lane mask (`4` bits/byte or `8` bits/word) into `AUX`.
        lane_mask(self, AUX, FOUND);
        if gives_mask {
            // Written last: `xmm0` may be an operand.
        } else if output_sel {
            // Highest set lane index, or `lanes` if empty.
            self.op(0xDAC0_1000 | (AUX << 5) | TAIL);
            self.op(0x5200_1400 | (TAIL << 5) | TAIL);
            self.op(lsr | (TAIL << 5) | TAIL);
            self.op(0x5280_0000 | (lanes << 5) | IMM);
            self.op(compare_zero(AUX));
            self.op(asm::csel(false, RCX, TAIL, IMM, Cond::Ne));
        } else {
            // Lowest set lane index, or `lanes` if empty (`rbit; clz` yields 64).
            self.op(0xDAC0_0000 | (AUX << 5) | TAIL);
            self.op(0xDAC0_1000 | (TAIL << 5) | TAIL);
            self.op(lsr | (TAIL << 5) | RCX);
        }

        if flags_live.any() {
            // `SF`: `len_a < lanes` (since `len_a <= lanes`, `len_a != lanes`).
            self.op(asm::add_sub_imm(false, true, true, ZR, LEN_A, lanes));
            self.op(CSET_NE | TAIL);
            self.op(orr_shifted(IMM, ZR, TAIL, 31));
            // `ZF`: `len_b < lanes`.
            self.op(asm::add_sub_imm(false, true, true, ZR, LEN_B, lanes));
            self.op(CSET_NE | TAIL);
            self.op(orr_shifted(IMM, IMM, TAIL, 30));
            // `CF` (stored inverted in `C`): `final_result != 0`.
            self.op(compare_zero(AUX));
            self.op(CSET_EQ | TAIL);
            self.op(orr_shifted(IMM, IMM, TAIL, 29));
            // `OF`: bit 0 of `final_result`.
            self.op(0x1200_0000 | (AUX << 5) | TAIL);
            self.op(orr_shifted(IMM, IMM, TAIL, 28));
            self.op(0xD51B_4200 | IMM);
            // `AF` and `PF` come out clear.
            if self.shadow_live() {
                asm::mov_imm(&mut self.code, PRES, 1);
                self.op(asm::mov(true, PTMP, ZR));
            }
        }
        if gives_mask && output_sel {
            // One element of ones for each bit.
            self.op(asm::vector_mov(0, FOUND));
        } else if gives_mask {
            if words {
                // `xtn v.8b, v.8h`: a byte a lane, and zeros above.
                self.op(0x0E21_2800 | (FOUND << 5) | FOUND);
            }
            // One bit a byte: each keeps its own, and three pairwise sums
            // gather eight of them.
            self.literal(0x8040_2010_0804_0201, AUX);
            self.op(asm::dup_general(ROW, AUX, 3));
            self.op(three(AND_16B, FOUND, FOUND, ROW));
            self.op(asm::vector_movi(ZERO, 0));
            for _ in 0..3 {
                // `addp v.16b`.
                self.op(three(0x4E20_BC00, FOUND, FOUND, ZERO));
            }
            self.op(asm::vector_mov(0, FOUND));
        }
        Ok(())
    }
}
