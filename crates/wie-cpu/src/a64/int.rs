//! Integer instructions: operands, addressing, moves and arithmetic.

use iced_x86::{Instruction, Mnemonic, OpKind, Register};

use super::asm::{self, Bitfield, Cond, Logic, Size, ZR};
use super::flags::condition;
use super::translate::{ADDR, Emitter, IMM, RSP, TranslateError, VALUE, unsupported};

fn is_high_byte(reg: Register) -> bool {
    matches!(
        reg,
        Register::AH | Register::CH | Register::DH | Register::BH
    )
}

/// Host register for a 32- or 64-bit guest register, and whether it is 64-bit.
pub(super) fn gpr(instr: &Instruction, reg: Register) -> Result<(u32, bool), TranslateError> {
    if reg.is_gpr64() || reg.is_gpr32() {
        Ok((reg.full_register().number() as u32, reg.is_gpr64()))
    } else {
        Err(unsupported(instr))
    }
}

pub(super) fn access_size(instr: &Instruction) -> Result<Size, TranslateError> {
    match instr.memory_size().size() {
        1 => Ok(Size::B),
        2 => Ok(Size::H),
        4 => Ok(Size::W),
        8 => Ok(Size::X),
        _ => Err(unsupported(instr)),
    }
}

/// The memory operand of `instr`, as base, index, shift and displacement.
pub(super) struct Address {
    pub(super) base: Option<u32>,
    pub(super) index: Option<(u32, u32)>,
    pub(super) disp: i64,
}

pub(super) fn address(instr: &Instruction) -> Result<Address, TranslateError> {
    if instr.segment_prefix() == Register::FS || instr.segment_prefix() == Register::GS {
        return Err(unsupported(instr));
    }
    let wide = |reg: Register| -> Result<u32, TranslateError> {
        match gpr(instr, reg)? {
            (n, true) => Ok(n),
            _ => Err(unsupported(instr)),
        }
    };
    let base = match instr.memory_base() {
        // iced folds the next instruction pointer into the displacement.
        Register::None | Register::RIP => None,
        reg => Some(wide(reg)?),
    };
    let index = match instr.memory_index() {
        Register::None => None,
        reg => Some((wide(reg)?, instr.memory_index_scale().trailing_zeros())),
    };
    Ok(Address {
        base,
        index,
        disp: instr.memory_displacement64() as i64,
    })
}

impl Emitter {
    /// Compute an effective address into `rd`. Never touches the flags.
    pub(super) fn lea(&mut self, a: &Address, rd: u32) {
        // `rd` is written last or from itself only, so it may alias base/index.
        let mut disp = a.disp;
        match (a.base, a.index) {
            (Some(b), Some((i, s))) => self.op(asm::add_sub(true, false, false, rd, b, i, s)),
            (None, Some((i, s))) => self.op(asm::add_sub(true, false, false, rd, ZR, i, s)),
            (Some(b), None) if disp == 0 => self.op(asm::mov(true, rd, b)),
            (Some(b), None) if disp.unsigned_abs() < 4096 => {
                let imm = disp.unsigned_abs() as u32;
                self.op(asm::add_sub_imm(true, disp < 0, false, rd, b, imm));
                return;
            }
            (Some(b), None) => {
                asm::mov_imm(&mut self.code, IMM, disp as u64);
                self.op(asm::add_sub(true, false, false, rd, b, IMM, 0));
                return;
            }
            (None, None) => {
                asm::mov_imm(&mut self.code, rd, disp as u64);
                disp = 0;
            }
        }
        if disp == 0 {
        } else if disp.unsigned_abs() < 4096 {
            let imm = disp.unsigned_abs() as u32;
            self.op(asm::add_sub_imm(true, disp < 0, false, rd, rd, imm));
        } else {
            asm::mov_imm(&mut self.code, IMM, disp as u64);
            self.op(asm::add_sub(true, false, false, rd, rd, IMM, 0));
        }
    }

    /// Load or store `rt` at the memory operand, in one access where the
    /// addressing mode allows it. Clobbers `ADDR` and `IMM` only.
    pub(super) fn access(&mut self, a: &Address, size: Size, load: bool, rt: u32) {
        let bytes = 1_i64 << (size as u32);
        match (a.base, a.index) {
            (Some(b), None) if a.disp >= 0 && a.disp % bytes == 0 && a.disp / bytes < 4096 => {
                let index = (a.disp / bytes) as u32;
                self.op(asm::mem_scaled(size, load, rt, b, index));
            }
            (Some(b), None) if (-256..256).contains(&a.disp) => {
                self.op(asm::mem_unscaled(size, load, rt, b, a.disp as i32));
            }
            (Some(b), Some((i, s))) if a.disp == 0 && (s == 0 || s == size as u32) => {
                self.op(asm::mem_indexed(size, load, rt, b, i, s != 0));
            }
            _ => {
                self.lea(a, ADDR);
                self.op(asm::mem_scaled(size, load, rt, ADDR, 0));
            }
        }
    }

    /// A register holding the source operand `op` of a 32/64-bit instruction.
    /// Memory sources are loaded into `VALUE`, immediates into `IMM`.
    pub(super) fn source(&mut self, instr: &Instruction, op: u32) -> Result<u32, TranslateError> {
        match instr.op_kind(op) {
            OpKind::Register => Ok(gpr(instr, instr.op_register(op))?.0),
            OpKind::Memory => {
                let size = access_size(instr)?;
                self.access(&address(instr)?, size, true, VALUE);
                Ok(VALUE)
            }
            OpKind::Immediate8
            | OpKind::Immediate32
            | OpKind::Immediate64
            | OpKind::Immediate8to32
            | OpKind::Immediate8to64
            | OpKind::Immediate32to64 => {
                asm::mov_imm(&mut self.code, IMM, instr.immediate(op));
                Ok(IMM)
            }
            _ => Err(unsupported(instr)),
        }
    }

    /// `add`, `sub`, `cmp`, `and`, `or`, `xor`, `test` at 32 or 64 bits.
    pub(super) fn alu(
        &mut self,
        instr: &Instruction,
        flags_live: bool,
    ) -> Result<(), TranslateError> {
        let mnemonic = instr.mnemonic();
        let narrow = match instr.op0_kind() {
            OpKind::Register => instr.op0_register().size() < 4,
            _ => instr.memory_size().size() < 4,
        };
        if narrow && matches!(mnemonic, Mnemonic::Cmp | Mnemonic::Test) {
            return self.narrow_compare(instr);
        }
        let discard = matches!(mnemonic, Mnemonic::Cmp | Mnemonic::Test);
        let memory = if instr.op0_kind() == OpKind::Memory {
            let size = access_size(instr)?;
            if !matches!(size, Size::W | Size::X) {
                return Err(unsupported(instr));
            }
            Some((address(instr)?, size))
        } else {
            None
        };
        // Load and store use the guest's own base register, not a copy of the
        // address: `alu` runs 2x slower when they differ from the `[rsp]` loads
        // around them.
        let (dst, wide) = match &memory {
            Some((a, size)) => {
                self.access(a, *size, true, VALUE);
                (VALUE, *size == Size::X)
            }
            None => gpr(instr, instr.op0_register())?,
        };
        // With a memory destination the source is a register or an immediate,
        // so `source` leaves `VALUE` alone.
        let rd = if discard { ZR } else { dst };

        let immediate = !matches!(instr.op1_kind(), OpKind::Register | OpKind::Memory);
        let small = immediate && instr.immediate(1) < 4096;
        let arithmetic = matches!(mnemonic, Mnemonic::Add | Mnemonic::Sub | Mnemonic::Cmp);
        let sub = mnemonic != Mnemonic::Add;
        if arithmetic && small {
            let imm = instr.immediate(1) as u32;
            self.op(asm::add_sub_imm(wide, sub, true, rd, dst, imm));
        } else {
            let src = self.source(instr, 1)?;
            match mnemonic {
                Mnemonic::Add | Mnemonic::Sub | Mnemonic::Cmp => {
                    self.op(asm::add_sub(wide, sub, true, rd, dst, src, 0));
                }
                Mnemonic::And | Mnemonic::Test => {
                    self.op(asm::logic(wide, Logic::Ands, rd, dst, src));
                }
                _ => {
                    let op = if mnemonic == Mnemonic::Or {
                        Logic::Orr
                    } else {
                        Logic::Eor
                    };
                    self.op(asm::logic(wide, op, rd, dst, src));
                    // Neither has a flag-setting form: test the result.
                    if flags_live {
                        self.op(asm::logic(wide, Logic::Ands, ZR, rd, rd));
                    }
                }
            }
        }
        // `subs` already leaves !CF. `adds` leaves CF and `ands` leaves C = 0
        // (x86 CF = 0), so both need the inversion.
        if flags_live && !matches!(mnemonic, Mnemonic::Sub | Mnemonic::Cmp) {
            self.op(asm::CFINV);
        }
        if let Some((a, size)) = &memory
            && !discard
        {
            self.access(a, *size, false, VALUE);
        }
        Ok(())
    }

    pub(super) fn mov(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        match instr.op0_kind() {
            OpKind::Memory => {
                let size = access_size(instr)?;
                let src = match instr.op1_kind() {
                    OpKind::Register => {
                        let reg = instr.op1_register();
                        // AH..BH are bits 8..16: not a plain low-byte store.
                        if is_high_byte(reg) {
                            return Err(unsupported(instr));
                        }
                        reg.full_register().number() as u32
                    }
                    _ => self.source(instr, 1)?,
                };
                self.access(&address(instr)?, size, false, src);
            }
            OpKind::Register => {
                let (rd, wide) = gpr(instr, instr.op0_register())?;
                match instr.op1_kind() {
                    OpKind::Register => {
                        let (rm, _) = gpr(instr, instr.op1_register())?;
                        self.op(asm::mov(wide, rd, rm));
                    }
                    OpKind::Memory => {
                        let size = access_size(instr)?;
                        self.access(&address(instr)?, size, true, rd);
                    }
                    _ => {
                        let value = instr.immediate(1);
                        let value = if wide { value } else { value & 0xffff_ffff };
                        asm::mov_imm(&mut self.code, rd, value);
                    }
                }
            }
            _ => return Err(unsupported(instr)),
        }
        Ok(())
    }

    pub(super) fn movzx(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let (rd, _) = gpr(instr, instr.op0_register())?;
        if instr.op1_kind() == OpKind::Memory {
            let size = access_size(instr)?;
            self.access(&address(instr)?, size, true, rd);
        } else {
            let reg = instr.op1_register();
            if is_high_byte(reg) {
                return Err(unsupported(instr));
            }
            let size = if reg.size() == 1 { Size::B } else { Size::H };
            self.op(asm::zero_extend(
                size,
                rd,
                reg.full_register().number() as u32,
            ));
        }
        Ok(())
    }
}

impl Emitter {
    /// `lea`: the address itself, zero-extended for a 32-bit destination.
    pub(super) fn load_address(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let (rd, wide) = gpr(instr, instr.op0_register())?;
        let a = address(instr)?;
        self.lea(&a, rd);
        if !wide {
            self.op(asm::mov(false, rd, rd));
        }
        Ok(())
    }

    pub(super) fn push(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let src = match instr.op0_kind() {
            OpKind::Register => match gpr(instr, instr.op0_register())? {
                // Writeback with Rt == Rn is unpredictable on AArch64.
                (n, true) if n != RSP => n,
                _ => return Err(unsupported(instr)),
            },
            OpKind::Immediate8to64 | OpKind::Immediate32to64 => self.source(instr, 0)?,
            _ => return Err(unsupported(instr)),
        };
        self.op(asm::mem_pre(Size::X, false, src, RSP, -8));
        Ok(())
    }

    pub(super) fn pop(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        match gpr(instr, instr.op0_register())? {
            (n, true) if n != RSP => self.op(asm::mem_post(Size::X, true, n, RSP, 8)),
            _ => return Err(unsupported(instr)),
        }
        Ok(())
    }

    /// `shl`, `shr`, `sar` of a 32- or 64-bit register by an immediate.
    pub(super) fn shift(
        &mut self,
        instr: &Instruction,
        flags_live: bool,
    ) -> Result<(), TranslateError> {
        if instr.op0_kind() != OpKind::Register || instr.op1_kind() != OpKind::Immediate8 {
            return Err(unsupported(instr));
        }
        let (rd, wide) = gpr(instr, instr.op0_register())?;
        let width = if wide { 64 } else { 32 };
        let n = u32::from(instr.immediate8()) & (width - 1);
        if n == 0 {
            // Only the 32-bit zero-extension happens.
            if !wide {
                self.op(asm::mov(false, rd, rd));
            }
            return Ok(());
        }
        let left = instr.mnemonic() == Mnemonic::Shl;
        if flags_live {
            self.op(asm::mov(true, VALUE, rd));
        }
        let (kind, immr, imms) = match instr.mnemonic() {
            Mnemonic::Shl => (Bitfield::Unsigned, width - n, width - 1 - n),
            Mnemonic::Shr => (Bitfield::Unsigned, n, width - 1),
            _ => (Bitfield::Signed, n, width - 1),
        };
        self.op(asm::bitfield(wide, kind, rd, rd, immr, imms));
        if !flags_live {
            return Ok(());
        }
        // N and Z from the result, C and V cleared.
        self.op(asm::logic(wide, Logic::Ands, ZR, rd, rd));
        // CF is the last bit shifted out. `rmif` takes C from bit 1 of the
        // rotated value; the `cfinv` then stores it inverted.
        let out = if left { width - n } else { n - 1 };
        self.op(asm::rmif(VALUE, (out + 63) % 64, 0b0010));
        self.op(asm::CFINV);
        // OF is defined for a count of one: for `shl` the top bit changed, for
        // `shr` it is the old top bit, and for `sar` it is zero.
        if n == 1 && instr.mnemonic() != Mnemonic::Sar {
            if left {
                self.op(asm::add_sub(true, false, false, IMM, VALUE, VALUE, 0));
                self.op(asm::logic(true, Logic::Eor, VALUE, VALUE, IMM));
            }
            self.op(asm::rmif(VALUE, width - 1, 0b0001));
        }
        Ok(())
    }

    /// `btc r, imm8`. Only CF is defined; ZF is documented as unaffected.
    pub(super) fn bit_complement(
        &mut self,
        instr: &Instruction,
        flags_live: bool,
    ) -> Result<(), TranslateError> {
        if instr.op0_kind() != OpKind::Register || instr.op1_kind() != OpKind::Immediate8 {
            return Err(unsupported(instr));
        }
        let (rd, wide) = gpr(instr, instr.op0_register())?;
        let width = if wide { 64 } else { 32 };
        let bit = u32::from(instr.immediate8()) & (width - 1);
        if flags_live {
            // Stored inverted: C = !old bit.
            self.op(asm::mvn(true, VALUE, rd));
            self.op(asm::rmif(VALUE, (bit + 63) % 64, 0b0010));
        }
        asm::mov_imm(&mut self.code, IMM, 1 << bit);
        self.op(asm::logic(wide, Logic::Eor, rd, rd, IMM));
        Ok(())
    }

    /// `cmovcc` and `setcc`.
    pub(super) fn conditional(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let cond: Cond = condition(instr.condition_code()).ok_or_else(|| unsupported(instr))?;
        if instr.op_count() == 2 {
            let (rd, wide) = gpr(instr, instr.op0_register())?;
            // A memory source is read whether or not the condition holds.
            let src = self.source(instr, 1)?;
            self.op(asm::csel(wide, rd, src, rd, cond));
            return Ok(());
        }
        self.op(asm::cset(IMM, cond));
        if instr.op0_kind() == OpKind::Memory {
            let a = address(instr)?;
            self.access(&a, Size::B, false, IMM);
        } else {
            let reg = instr.op0_register();
            if reg.size() != 1 || is_high_byte(reg) {
                return Err(unsupported(instr));
            }
            let rd = reg.full_register().number() as u32;
            self.op(asm::bitfield(true, Bitfield::Insert, rd, IMM, 0, 7));
        }
        Ok(())
    }

    /// 8- and 16-bit `cmp` and `test`: compare in the top bits of a W register,
    /// which gives the narrow operation's N, Z, C and V.
    pub(super) fn narrow_compare(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let size = match instr.op0_kind() {
            OpKind::Memory => access_size(instr)?,
            OpKind::Register if instr.op0_register().size() == 1 => Size::B,
            _ => Size::H,
        };
        let up = 32 - (8 << size as u32);
        let operand = |e: &mut Self, op: u32, into: u32| -> Result<(), TranslateError> {
            let from = match instr.op_kind(op) {
                OpKind::Register => {
                    let reg = instr.op_register(op);
                    if is_high_byte(reg) {
                        return Err(unsupported(instr));
                    }
                    reg.full_register().number() as u32
                }
                OpKind::Memory => {
                    let a = address(instr)?;
                    e.access(&a, size, true, into);
                    into
                }
                _ => {
                    asm::mov_imm(&mut e.code, into, instr.immediate(op) & 0xffff);
                    into
                }
            };
            // `lsl wd, wn, #up`
            e.op(asm::bitfield(
                false,
                Bitfield::Unsigned,
                into,
                from,
                32 - up,
                31 - up,
            ));
            Ok(())
        };
        operand(self, 0, VALUE)?;
        operand(self, 1, IMM)?;
        if instr.mnemonic() == Mnemonic::Cmp {
            self.op(asm::add_sub(false, true, true, ZR, VALUE, IMM, 0));
        } else {
            self.op(asm::logic(false, Logic::Ands, ZR, VALUE, IMM));
            self.op(asm::CFINV);
        }
        Ok(())
    }
}
