//! `pcmpistri` in the four modes DOOM Retro's binaries use. The others are left
//! to the interpreter.
//!
//! | `imm8` | elements | aggregation | result |
//! | --- | --- | --- | --- |
//! | 0x0C, 0x0E | bytes | equal ordered (`strstr`) | lowest index |
//! | 0x40, 0x42 | bytes | equal any | highest index |
//! | 0x41, 0x43 | words | equal any | highest index |
//! | 0x15 | unsigned words | ranges, negated | lowest index |
//!
//! `xmm1` is the needle, set or range list and ends at its first zero element,
//! so the lowering walks it and leaves there: a short one costs little. For
//! "equal ordered" it builds the mask of *failed* positions: a needle element
//! past the haystack's terminator fails, one past the last element passes. For
//! the others it builds the mask of positions found.

use iced_x86::{Instruction, OpKind};
use smallvec::SmallVec;

use super::asm;
use super::flags::LiveFlags;
use super::translate::{AUX, Emitter, IMM, PRES, PTMP, TAIL, TranslateError, unsupported};

/// Scratch vector registers; `v16` may hold a memory operand.
const MEMORY: u32 = 16;
const FOUND: u32 = 17;
const ROW: u32 = 18;
const ENDED: u32 = 19;
const ZERO: u32 = 22;

/// Scratch general registers: [`TAIL`], [`IMM`] and [`AUX`].
const RCX: u32 = 1;

fn three(base: u32, rd: u32, rn: u32, rm: u32) -> u32 {
    base | (rm << 16) | (rn << 5) | rd
}

const CMEQ_16B: u32 = 0x6E20_8C00;
const CMHS_8H: u32 = 0x6E60_3C00;
const AND_16B: u32 = 0x4E20_1C00;
/// A second scratch vector, for the upper bound of a range.
const BOUND: u32 = 23;
const ORR_16B: u32 = 0x4EA0_1C00;
const BIC_16B: u32 = 0x4E60_1C00;
const EXT_16B: u32 = 0x6E00_0000;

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
            _ => return Err(unsupported(instr)),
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
}
