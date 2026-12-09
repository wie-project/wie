//! The AVX2 and AVX forms DOOM Retro's libraries use that have no legacy
//! twin: variable shifts and blends picked by a fourth register.
//!
//! The memory operand is loaded before anything is written, so a fault leaves
//! the instruction undone.

use iced_x86::{Instruction, Mnemonic, OpKind};

use super::asm::{self, Size};
use super::translate::{AUX, Emitter, TranslateError, unsupported};
use super::vex::{HI_DST, WORK};

/// Further scratch registers.
const S0: u32 = 16;
const S1: u32 = 17;
const S2: u32 = 18;
/// Scratch GPR holding the memory operand's effective address (as in `general.rs`).
const PTR: u32 = 29;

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

fn vector_register(instr: &Instruction, operand: u32) -> Result<u32, TranslateError> {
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
    fn half(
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
    fn commit(&mut self, dest: u32, low: u32, high: Option<u32>) {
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
            M::Vpmaskmovd | M::Vpmaskmovq => self.masked_load(instr, wide),
            _ => Err(unsupported(instr)),
        }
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

    /// `vpmaskmovd`/`vpmaskmovq` load form: read only lanes whose mask sign bit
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
        let qword = instr.mnemonic() == Mnemonic::Vpmaskmovq;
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
}
