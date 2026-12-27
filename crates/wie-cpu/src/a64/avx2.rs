//! The AVX2 and AVX forms no legacy twin covers as it stands: variable shifts
//! and blends picked by a fourth register, the widenings (`vpmov*`, whose two
//! destination lanes come from one narrower source) and the 128-bit lane
//! permutes (`vperm2i128`/`vperm2f128`).
//!
//! The memory operand is loaded before anything is written, so a fault leaves
//! the instruction undone.

use iced_x86::{Instruction, Mnemonic, OpKind};

use super::asm::{self, Size};
use super::translate::{AUX, Emitter, TranslateError, unsupported};
use super::vex::{HI_DST, HI_SRC, WORK};

/// Further scratch registers.
const S0: u32 = 16;
const S1: u32 = 17;
const S2: u32 = 18;
/// Scratch GPR holding the memory operand's effective address (as in `general.rs`).
const PTR: u32 = 29;

/// `ushll v0.8h, v0.8b, #0`: widen each element of the *low* half of `rn` to
/// twice its width, filling a whole vector. The `immh` bit moves up one place
/// per element width (b→h, h→s, s→d), bit 30 makes it `ushll2` (the upper half
/// of the source instead), and clearing bit 29 makes it `sshll`/`sshll2`.
const WIDEN: u32 = 0x2F00_A400;
/// `immh` for a byte-wide source, doubling per step: 1, 2 and 4.
const WIDEN_WIDTH: u32 = 1 << 19;
const WIDEN_UPPER: u32 = 1 << 30;
const WIDEN_SIGNED: u32 = 1 << 29;

const AND: u32 = 0x4E20_1C00;
const BSL: u32 = 0x6E60_1C00;
const USHL_4S: u32 = 0x6EA0_4400;
const USHL_2D: u32 = 0x6EE0_4400;
const SSHL_4S: u32 = 0x4EA0_4400;
const NEG_4S: u32 = 0x6EA0_B800;
const NEG_2D: u32 = 0x6EE0_B800;
const UMIN_4S: u32 = 0x6EA0_6C00;

fn three(base: u32, rd: u32, rn: u32, rm: u32) -> u32 {
    base | (rm << 16) | (rn << 5) | rd
}

fn two(base: u32, rd: u32, rn: u32) -> u32 {
    base | (rn << 5) | rd
}

/// `ushll`/`ushll2`/`sshll`/`sshll2` from a source `from_log2` bytes wide to
/// twice that, on the low or the upper half of `rn`.
fn widen(from_log2: u32, upper: bool, signed: bool) -> u32 {
    let word = WIDEN | (WIDEN_WIDTH << from_log2);
    let word = if upper { word | WIDEN_UPPER } else { word };
    if signed { word & !WIDEN_SIGNED } else { word }
}

/// The `vpmovzx*`/`vpmovsx*` element widths in log2 bytes — the one it reads
/// and the one it writes — and whether it sign-extends.
fn pmov_widths(mnemonic: Mnemonic) -> Option<(u32, u32, bool)> {
    use Mnemonic as M;
    Some(match mnemonic {
        M::Vpmovzxbw => (0, 1, false),
        M::Vpmovsxbw => (0, 1, true),
        M::Vpmovzxbd => (0, 2, false),
        M::Vpmovsxbd => (0, 2, true),
        M::Vpmovzxbq => (0, 3, false),
        M::Vpmovsxbq => (0, 3, true),
        M::Vpmovzxwd => (1, 2, false),
        M::Vpmovsxwd => (1, 2, true),
        M::Vpmovzxwq => (1, 3, false),
        M::Vpmovsxwq => (1, 3, true),
        M::Vpmovzxdq => (2, 3, false),
        M::Vpmovsxdq => (2, 3, true),
        _ => return None,
    })
}

pub(super) fn vector_register(instr: &Instruction, operand: u32) -> Result<u32, TranslateError> {
    if instr.op_kind(operand) != OpKind::Register {
        return Err(unsupported(instr));
    }
    let reg = instr.op_register(operand);
    match reg.number() {
        n @ 0..16 if reg.is_xmm() || reg.is_ymm() => Ok(n as u32),
        _ => Err(unsupported(instr)),
    }
}

impl Emitter {
    /// One 128-bit half of operand `operand` in a vector register: the guest's
    /// own for a low half, `scratch` loaded from the page or from memory
    /// (`bytes` of it) otherwise.
    pub(super) fn half(
        &mut self,
        instr: &Instruction,
        operand: u32,
        high: bool,
        bytes: u32,
        scratch: u32,
    ) -> Result<u32, TranslateError> {
        if instr.op_kind(operand) == OpKind::Memory {
            let mut access = *instr;
            if high {
                super::vex::next_sixteen(&mut access);
            }
            self.vector_access(&access, bytes, true, scratch)?;
            return Ok(scratch);
        }
        let n = vector_register(instr, operand)?;
        if !high {
            return Ok(n);
        }
        self.ymm_page();
        self.ymm_slot(true, scratch, n);
        Ok(scratch)
    }

    /// Write the destination: `low` into the `xmm`, `high` into the upper half,
    /// which a 128-bit result clears.
    pub(super) fn commit(&mut self, dest: u32, low: u32, high: Option<u32>) {
        if low != dest {
            self.op(asm::vector_mov(dest, low));
        }
        match high {
            Some(high) => {
                self.ymm_page();
                self.ymm_slot(false, high, dest);
            }
            None => self.zero_ymm_hi(dest),
        }
    }

    /// `Err` when the instruction is not one of these.
    pub(super) fn avx2(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        use Mnemonic as M;
        let wide = instr.op0_kind() == OpKind::Register && instr.op0_register().is_ymm();
        match instr.mnemonic() {
            M::Vpsllvd | M::Vpsllvq | M::Vpsrlvd | M::Vpsrlvq | M::Vpsravd => {
                self.variable_shift(instr, wide)
            }
            M::Vblendvps | M::Vblendvpd | M::Vpblendvb => self.blend_by_register(instr, wide),
            M::Vpmaskmovd | M::Vpmaskmovq | M::Vmaskmovps | M::Vmaskmovpd => {
                if instr.op0_kind() == OpKind::Memory {
                    self.masked_store(instr)
                } else {
                    self.masked_load(instr, wide)
                }
            }
            M::Vperm2i128 | M::Vperm2f128 => self.permute_lanes(instr),
            M::Vpermq | M::Vpermpd => self.permute_qwords(instr),
            M::Vpmovzxbw
            | M::Vpmovsxbw
            | M::Vpmovzxbd
            | M::Vpmovsxbd
            | M::Vpmovzxbq
            | M::Vpmovsxbq
            | M::Vpmovzxwd
            | M::Vpmovsxwd
            | M::Vpmovzxwq
            | M::Vpmovsxwq
            | M::Vpmovzxdq
            | M::Vpmovsxdq => self.widen_elements(instr, wide),
            _ => Err(unsupported(instr)),
        }
    }

    /// `vpmovzx*`/`vpmovsx*`: widen the elements of the source into the
    /// destination's lanes.
    ///
    /// The source is *narrower* than the destination, so a 256-bit form takes
    /// both of its lanes from the source's low 128 bits — the opposite of what
    /// [`super::vex::per_lane`] assumes, which is why the twin pass cannot do
    /// this one. Each widening step halves the elements available, so the first
    /// `steps - 1` of them serve both lanes out of one scratch register and only
    /// the last is done twice, once per half of it.
    fn widen_elements(&mut self, instr: &Instruction, wide: bool) -> Result<(), TranslateError> {
        let (from_log2, to_log2, signed) =
            pmov_widths(instr.mnemonic()).ok_or_else(|| unsupported(instr))?;
        let dest = vector_register(instr, 0)?;
        // The operand is one register or 2, 4, 8 or 16 bytes of memory: the read
        // is exactly that wide, so a fault on it leaves the destination alone.
        let elements = (if wide { 256 } else { 128 }) >> (to_log2 + 3);
        let bytes = elements << from_log2;
        let source = if instr.op1_kind() == OpKind::Memory {
            self.vector_access(instr, bytes, true, S1)?;
            S1
        } else {
            vector_register(instr, 1)?
        };
        let mut shared = source;
        for step in 0..to_log2 - from_log2 - 1 {
            self.op(two(widen(from_log2 + step, false, signed), S0, shared));
            shared = S0;
        }
        // The last step gives the low lane from the low half of `shared` and,
        // in a 256-bit form, the high lane from its upper half.
        self.op(two(widen(to_log2 - 1, false, signed), WORK, shared));
        if wide {
            self.op(two(widen(to_log2 - 1, true, signed), HI_DST, shared));
        }
        self.commit(dest, WORK, wide.then_some(HI_DST));
        Ok(())
    }

    /// `vperm2i128` and `vperm2f128`: the destination's two lanes are two
    /// 128-bit halves of the two sources, picked by `imm8` — bits 1:0 and 5:4
    /// select (0 and 1 from the first source, 2 and 3 from the second), and bits
    /// 3 and 7 zero the lane instead. The two only differ in what the lanes are
    /// taken to hold, which no 128-bit move cares about.
    fn permute_lanes(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        if instr.op_count() < 4 || instr.op1_kind() != OpKind::Register {
            return Err(unsupported(instr));
        }
        let dest = vector_register(instr, 0)?;
        let first = vector_register(instr, 1)?;
        // Both halves of a memory operand are read before anything is written:
        // hardware reads the whole 32 bytes whatever `imm8` selects.
        let (second_low, second_high) = if instr.op2_kind() == OpKind::Memory {
            let mut upper = *instr;
            super::vex::next_sixteen(&mut upper);
            self.vector_access(instr, 16, true, S0)?;
            self.vector_access(&upper, 16, true, S1)?;
            (S0, S1)
        } else {
            let second = vector_register(instr, 2)?;
            self.ymm_page();
            self.ymm_slot(true, S2, second);
            (second, S2)
        };
        self.ymm_page();
        self.ymm_slot(true, HI_SRC, first);
        let imm = instr.immediate8();
        let pick = |selector: u8| match selector {
            0 => first,
            1 => HI_SRC,
            2 => second_low,
            _ => second_high,
        };
        // The high lane first: its result waits in `HI_DST` while the low one is
        // built, which is what makes `dest == first` (or the second source) safe.
        if imm & 0x80 != 0 {
            self.op(asm::vector_movi(HI_DST, 0));
        } else {
            self.op(asm::vector_mov(HI_DST, pick((imm >> 4) & 3)));
        }
        if imm & 0x08 != 0 {
            self.op(asm::vector_movi(WORK, 0));
        } else {
            self.op(asm::vector_mov(WORK, pick(imm & 3)));
        }
        self.commit(dest, WORK, Some(HI_DST));
        Ok(())
    }

    /// `vpermq` and `vpermpd`: the destination's four qwords are the source's,
    /// picked by `imm8` two bits at a time — `dest.q[i] = src.q[(imm >> 2i) & 3]`.
    /// The two only differ in what the qwords are taken to hold, which no
    /// 64-bit element move cares about.
    fn permute_qwords(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        if instr.op_count() < 3 {
            return Err(unsupported(instr));
        }
        let dest = vector_register(instr, 0)?;
        // Both halves of a memory operand are read before anything is written:
        // hardware reads the whole 32 bytes whatever `imm8` selects.
        let (low, high) = if instr.op1_kind() == OpKind::Memory {
            let mut upper = *instr;
            super::vex::next_sixteen(&mut upper);
            self.vector_access(instr, 16, true, S0)?;
            self.vector_access(&upper, 16, true, S1)?;
            (S0, S1)
        } else {
            let source = vector_register(instr, 1)?;
            self.ymm_page();
            self.ymm_slot(true, S0, source);
            (source, S0)
        };
        // All four moves go into `WORK` and `HI_DST`, so `dest == source` is
        // safe: nothing of `dest` is written before `commit`.
        let imm = instr.immediate8();
        for i in 0..4 {
            let (result, lane) = if i < 2 { (WORK, i) } else { (HI_DST, i - 2) };
            let pick = u32::from((imm >> (2 * i)) & 3);
            let (source, index) = if pick < 2 {
                (low, pick)
            } else {
                (high, pick - 2)
            };
            self.op(asm::ins_element(3, result, lane, source, index));
        }
        self.commit(dest, WORK, Some(HI_DST));
        Ok(())
    }

    fn variable_shift(&mut self, instr: &Instruction, wide: bool) -> Result<(), TranslateError> {
        use Mnemonic as M;
        let mnemonic = instr.mnemonic();
        let dest = vector_register(instr, 0)?;
        // High half first: its result waits in `HI_DST` while the low half
        // is built in `WORK`.
        for high in [true, false] {
            if high && !wide {
                continue;
            }
            let result = if high { HI_DST } else { WORK };
            let count = self.half(instr, 2, high, 16, S0)?;
            let value = self.half(instr, 1, high, 16, S1)?;
            match mnemonic {
                M::Vpsllvd | M::Vpsrlvd | M::Vpsravd => {
                    // `ushl` reads one signed byte per lane, so clamp first:
                    // 32 shifts everything out, 31 keeps only the sign.
                    let limit = if mnemonic == M::Vpsravd {
                        0x4F00_07E0 // movi .4s, #31
                    } else {
                        0x4F01_0400 // movi .4s, #32
                    };
                    self.op(limit | S2);
                    self.op(three(UMIN_4S, S2, S2, count));
                    if mnemonic != M::Vpsllvd {
                        self.op(two(NEG_4S, S2, S2));
                    }
                    let shift = if mnemonic == M::Vpsravd {
                        SSHL_4S
                    } else {
                        USHL_4S
                    };
                    self.op(three(shift, result, value, S2));
                }
                _ => {
                    // No `umin .2d`: shift, then zero the lanes counting 64 or
                    // more (`ushr #6` leaves zero exactly for the rest).
                    if mnemonic == M::Vpsrlvq {
                        self.op(two(NEG_2D, S2, count));
                    } else {
                        self.op(asm::vector_mov(S2, count));
                    }
                    self.op(three(USHL_2D, result, value, S2));
                    self.op(two(0x6F7A_0400, S2, count));
                    self.op(two(0x4EE0_9800, S2, S2));
                    self.op(three(AND, result, result, S2));
                }
            }
        }
        self.commit(dest, WORK, wide.then_some(HI_DST));
        Ok(())
    }

    /// `vblendvps`/`pd`, `vpblendvb`: the fourth operand's sign bits pick.
    fn blend_by_register(&mut self, instr: &Instruction, wide: bool) -> Result<(), TranslateError> {
        let dest = vector_register(instr, 0)?;
        // `sshr` by lane width less one smears the sign over the lane.
        let smear = match instr.mnemonic() {
            Mnemonic::Vpblendvb => 0x4F09_0400,
            Mnemonic::Vblendvps => 0x4F21_0400,
            _ => 0x4F41_0400,
        };
        for high in [true, false] {
            if high && !wide {
                continue;
            }
            let result = if high { HI_DST } else { WORK };
            let second = self.half(instr, 2, high, 16, S0)?;
            let first = self.half(instr, 1, high, 16, S1)?;
            let mask = self.half(instr, 3, high, 16, S2)?;
            self.op(two(smear, result, mask));
            self.op(three(BSL, result, second, first));
        }
        self.commit(dest, WORK, wide.then_some(HI_DST));
        Ok(())
    }

    /// `vpmaskmovd`/`vpmaskmovq`/`vmaskmovps`/`vmaskmovpd` load form: read only lanes whose mask sign bit
    /// is set (suppressing faults on masked-out lanes) and zero the rest.
    fn masked_load(&mut self, instr: &Instruction, wide: bool) -> Result<(), TranslateError> {
        if instr.op0_kind() != OpKind::Register
            || instr.op1_kind() != OpKind::Register
            || instr.op2_kind() != OpKind::Memory
        {
            return Err(unsupported(instr));
        }
        let dest = vector_register(instr, 0)?;
        let mask_reg = vector_register(instr, 1)?;
        let qword = matches!(
            instr.mnemonic(),
            Mnemonic::Vpmaskmovq | Mnemonic::Vmaskmovpd
        );
        let lane_bytes: u32 = if qword { 8 } else { 4 };
        let lanes_per_half: u32 = if qword { 2 } else { 4 };
        let elem_size: u32 = if qword { 3 } else { 2 };
        let mem_size = if qword { Size::X } else { Size::W };
        let sign_bit: u32 = if qword { 63 } else { 31 };

        // Effective address into `PTR`; does not touch flags.
        self.point(instr)?;

        // High half first into `HI_DST`, then low half into `WORK`. Any fault
        // on an enabled lane leaves `dest` untouched, and `dest == mask_reg`
        // aliasing stays safe.
        for high in [true, false] {
            if high && !wide {
                continue;
            }
            let result = if high { HI_DST } else { WORK };
            let mask = if high {
                self.ymm_page();
                self.ymm_slot(true, S0, mask_reg);
                S0
            } else {
                mask_reg
            };
            self.op(asm::vector_movi(result, 0));
            let base_off = if high { 16 } else { 0 };
            for lane in 0..lanes_per_half {
                // `umov aux, v<mask>.<s|d>[lane]`
                let q = u32::from(qword) << 30;
                let imm5 = ((lane << 1) | 1) << elem_size;
                self.op(0x0E00_3C00 | q | (imm5 << 16) | (mask << 5) | AUX);
                let skip = self.forward(asm::tbz(AUX, sign_bit));
                let byte_off = (base_off + lane * lane_bytes) as i32;
                self.op(asm::mem_unscaled(mem_size, true, AUX, PTR, byte_off));
                self.op(asm::ins_from_gpr(elem_size, result, lane, AUX));
                self.land(instr, skip)?;
            }
        }
        self.commit(dest, WORK, wide.then_some(HI_DST));
        Ok(())
    }

    /// The store form of the same four: write only the lanes whose mask sign bit
    /// is set. One store per enabled lane, so a masked-out lane neither faults
    /// nor writes back bytes another thread may own.
    fn masked_store(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        if instr.op1_kind() != OpKind::Register || instr.op2_kind() != OpKind::Register {
            return Err(unsupported(instr));
        }
        let mask_reg = vector_register(instr, 1)?;
        let data_reg = vector_register(instr, 2)?;
        let wide = instr.op1_register().is_ymm();
        let qword = matches!(
            instr.mnemonic(),
            Mnemonic::Vpmaskmovq | Mnemonic::Vmaskmovpd
        );
        let (elem_size, lanes, mem_size, sign_bit) = if qword {
            (3_u32, 2_u32, Size::X, 63)
        } else {
            (2, 4, Size::W, 31)
        };
        self.point(instr)?;
        let q = u32::from(qword) << 30;
        for high in [false, true] {
            if high && !wide {
                continue;
            }
            let (mask, data) = if high {
                self.ymm_page();
                self.ymm_slot(true, S0, mask_reg);
                self.ymm_slot(true, S1, data_reg);
                (S0, S1)
            } else {
                (mask_reg, data_reg)
            };
            for lane in 0..lanes {
                // `umov aux, v<n>.<s|d>[lane]`: the mask, then the data.
                let imm5 = ((lane << 1) | 1) << elem_size;
                let umov = |n: u32| 0x0E00_3C00 | q | (imm5 << 16) | (n << 5) | AUX;
                self.op(umov(mask));
                let skip = self.forward(asm::tbz(AUX, sign_bit));
                self.op(umov(data));
                let offset = (u32::from(high) * 16 + (lane << elem_size)) as i32;
                self.op(asm::mem_unscaled(mem_size, false, AUX, PTR, offset));
                self.land(instr, skip)?;
            }
        }
        Ok(())
    }
}
