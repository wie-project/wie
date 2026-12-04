//! Shifts and rotates, including the `cl`-counted and narrow variants.

use iced_x86::{Instruction, Mnemonic, OpKind};

use super::super::asm::{self, Bitfield, Logic, Size, ZR};
use super::super::flags::LiveFlags;
use super::super::translate::{ADDR, AUX, Emitter, IMM, TAIL, TranslateError, VALUE, unsupported};
use super::{access_size, address, gpr, is_high_byte};

impl Emitter {
    /// `shl`, `shr`, `sar` of a 32- or 64-bit register by an immediate.
    /// `rol`/`ror` by an immediate, which is what compiled code uses for hash
    /// mixing and bit tricks.
    ///
    /// `CF` is the last bit rotated out — the low bit after a left rotate, the
    /// top bit after a right one — and `OF` is only defined for a count of one.
    /// Nothing else moves: x86 rotates are the only integer ops that leave
    /// `SF`, `ZF` and `PF` as they were, which the Rosetta comparison caught.
    pub(in crate::a64) fn rotate(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        let need_flags = flags_live.cf_or_of();
        if instr.op1_kind() != OpKind::Immediate8 {
            return Err(unsupported(instr));
        }
        let memory = if instr.op0_kind() == OpKind::Memory {
            let size = access_size(instr)?;
            if !matches!(size, Size::W | Size::X) {
                return Err(unsupported(instr));
            }
            Some((address(instr)?, size))
        } else {
            None
        };
        let (rd, wide) = match &memory {
            Some((a, size)) => {
                self.load_for_update(instr, a, *size, need_flags)?;
                (VALUE, *size == Size::X)
            }
            None => gpr(instr, instr.op0_register())?,
        };
        let width = if wide { 64 } else { 32 };
        let n = u32::from(instr.immediate8()) & (width - 1);
        if n == 0 {
            // Neither the register nor any flag changes.
            return Ok(());
        }
        let left = instr.mnemonic() == Mnemonic::Rol;
        let amount = if left { width - n } else { n };
        self.op(asm::ror(wide, rd, rd, amount));
        if !need_flags {
            // The rotate happened, but a memory destination still has to be
            // written back: `rolq $3, (%rsp)` in a loop whose flags nobody
            // reads is exactly the shape this used to drop on the floor.
            if let Some((a, size)) = &memory {
                self.access(a, *size, false, VALUE);
            }
            return Ok(());
        }
        // x86 rotates are the one family that leaves N, Z, S and P alone: only
        // C changes, and V too for a count of one. `rmif`'s mask does exactly
        // that, so there is no `ands` here and no shadow flag update.
        if flags_live.cf() {
            let out = if left { 0 } else { width - 1 };
            self.op(asm::rmif(rd, (out + 63) % 64, 0b0010));
            self.op(asm::CFINV);
        }
        if flags_live.of() && n == 1 {
            if left {
                // MSB ^ CF, and CF is bit 0 of the result.
                self.op(asm::eor_shifted_right(IMM, rd, width - 1));
                self.op(asm::rmif(IMM, 0, 0b0001));
            } else {
                // The top two bits.
                self.op(asm::eor_shifted_left(IMM, rd, 1));
                self.op(asm::rmif(IMM, width - 1, 0b0001));
            }
        }
        if let Some((a, size)) = &memory {
            self.access(a, *size, false, VALUE);
        }
        Ok(())
    }

    pub(in crate::a64) fn shift(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        if instr.op1_kind() == OpKind::Register {
            // Only `cl` counts, and a count of zero changes nothing at all.
            if instr.op0_kind() != OpKind::Register {
                return Err(unsupported(instr));
            }
            return self.shift_by_cl(instr, flags_live);
        }
        if instr.op1_kind() != OpKind::Immediate8 {
            return Err(unsupported(instr));
        }
        let narrow = match instr.op0_kind() {
            OpKind::Memory => access_size(instr)? != Size::W && access_size(instr)? != Size::X,
            OpKind::Register => instr.op0_register().size() < 4,
            _ => return Err(unsupported(instr)),
        };
        if narrow {
            return self.narrow_shift(instr, flags_live);
        }
        if instr.op0_kind() != OpKind::Register {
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
        let need_old =
            flags_live.cf() || (flags_live.of() && n == 1 && instr.mnemonic() != Mnemonic::Sar);
        if need_old {
            self.op(asm::mov(true, VALUE, rd));
        }
        let (kind, immr, imms) = match instr.mnemonic() {
            Mnemonic::Shl => (Bitfield::Unsigned, width - n, width - 1 - n),
            Mnemonic::Shr => (Bitfield::Unsigned, n, width - 1),
            _ => (Bitfield::Signed, n, width - 1),
        };
        self.op(asm::bitfield(wide, kind, rd, rd, immr, imms));
        if !flags_live.any() {
            return Ok(());
        }
        // N and Z from the result, C and V cleared.
        self.op(asm::logic(wide, Logic::Ands, ZR, rd, rd));
        // CF is the last bit shifted out. `rmif` takes C from bit 1 of the
        // rotated value; the `cfinv` then stores it inverted.
        if flags_live.cf() {
            let out = if left { width - n } else { n - 1 };
            self.op(asm::rmif(VALUE, (out + 63) % 64, 0b0010));
            self.op(asm::CFINV);
        }
        // OF is defined for a count of one: for `shl` the top bit changed, for
        // `shr` it is the old top bit, and for `sar` it is zero.
        if flags_live.of() && n == 1 && instr.mnemonic() != Mnemonic::Sar {
            if left {
                self.op(asm::add_sub(true, false, false, IMM, VALUE, VALUE, 0));
                self.op(asm::logic(true, Logic::Eor, VALUE, VALUE, IMM));
            }
            self.op(asm::rmif(VALUE, width - 1, 0b0001));
        }
        // `PF` comes from the result, and x86 leaves `AF` undefined after a
        // shift, so it is stored clear.
        self.shadow_flags(rd, TAIL, ZR, false, 0);
        Ok(())
    }

    fn shift_by_cl(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        let set_flags = flags_live.any();
        let (rd, wide) = gpr(instr, instr.op0_register())?;
        // The count is `cl`, an 8-bit register `gpr` does not take.
        let count = instr.op1_register();
        if is_high_byte(count) {
            return Err(unsupported(instr));
        }
        let count = count.full_register().number() as u32;
        let width = if wide { 64 } else { 32 };
        let left = instr.mnemonic() == Mnemonic::Shl;
        // A 32-bit operand masks the count to 5 bits, a 64-bit one to 6; the
        // destination is zero-extended by the W form of the shift.
        self.op(asm::bitfield(
            false,
            Bitfield::Unsigned,
            ADDR,
            count,
            0,
            if wide { 5 } else { 4 },
        ));
        let skip = self.code.len();
        self.op(asm::cbz(ADDR));
        if flags_live.cf_or_of() {
            self.op(asm::mov(true, VALUE, rd));
        }
        let shift = match instr.mnemonic() {
            Mnemonic::Shl => asm::lslv,
            Mnemonic::Shr => asm::lsrv,
            _ => asm::asrv,
        };
        self.op(shift(wide, rd, rd, ADDR));
        if set_flags {
            // N and Z from the result, C and V cleared for now.
            self.op(asm::logic(wide, Logic::Ands, ZR, rd, rd));
            if flags_live.cf() {
                // `CF` is the bit that left the operand: bit `width - count` of it
                // for `shl`, bit `count - 1` for the right shifts. One variable
                // shift of the saved operand puts it at bit 0, `rmif` rotates it
                // into C, and `cfinv` stores it inverted like every carry here.
                if left {
                    asm::mov_imm(&mut self.code, TAIL, u64::from(width));
                    self.op(asm::add_sub(false, true, false, TAIL, TAIL, ADDR, 0));
                } else {
                    self.op(asm::add_sub_imm(false, true, false, TAIL, ADDR, 1));
                }
                self.op(asm::lsrv(true, AUX, VALUE, TAIL));
                // `rmif` reads the flag bits from the *rotated* register, so a value
                // at bit 0 reaches C (bit 1 of the mask) with a rotate of 63.
                self.op(asm::rmif(AUX, 63, 0b0010));
                self.op(asm::CFINV);
            }
            if flags_live.of() {
                // `OF` for a count of one: the old top bit for the right shifts,
                // the top bit that changed for `shl`.
                match instr.mnemonic() {
                    Mnemonic::Shr => self.op(asm::rmif(VALUE, width - 1, 0b0001)),
                    Mnemonic::Sar => {}
                    _ => {
                        self.op(asm::add_sub(true, false, false, IMM, VALUE, VALUE, 0));
                        self.op(asm::logic(true, Logic::Eor, VALUE, VALUE, IMM));
                        self.op(asm::rmif(VALUE, width - 1, 0b0001));
                    }
                }
            }
            // `PF` from the result; `AF` is undefined after a shift.
            self.shadow_flags(rd, TAIL, ZR, false, 0);
        }
        // Both paths land here. A 32-bit destination is zero-extended even by a
        // shift of zero: the write happens, only the value and the flags do not
        // change.
        let end = self.code.len();
        if !wide {
            self.op(asm::mov(false, rd, rd));
        }
        self.code[skip] =
            asm::patch(self.code[skip], (end - skip) as i64).ok_or_else(|| unsupported(instr))?;
        Ok(())
    }

    /// 8- and 16-bit `shl`, `shr` and `sar` by an immediate, register or memory.
    ///
    /// The work happens in a 64-bit register holding the zero-extended operand,
    /// so the count is not masked the way the wide path masks it (`shr byte`
    /// with a count of 3 is a shift of 3, not of 3 & 7). A count of at least the
    /// width leaves `CF` undefined in x86, so those forms are refused rather
    /// than guessed.
    fn narrow_shift(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        let set_flags = flags_live.any();
        let size = match instr.op0_kind() {
            OpKind::Memory => access_size(instr)?,
            OpKind::Register if instr.op0_register().size() == 1 => Size::B,
            _ => Size::H,
        };
        let width = 8 << size as u32;
        let n = u32::from(instr.immediate8()) & 0x1f;
        if n == 0 {
            return Ok(());
        }
        if n >= width {
            return Err(unsupported(instr));
        }
        let memory = instr.op0_kind() == OpKind::Memory;
        let mut stored = false;
        let target = if memory {
            let a = address(instr)?;
            stored = self.load_for_update(instr, &a, size, set_flags)?;
            0
        } else {
            let reg = instr.op0_register();
            if is_high_byte(reg) {
                return Err(unsupported(instr));
            }
            let reg = reg.full_register().number() as u32;
            self.op(asm::bitfield(
                false,
                Bitfield::Unsigned,
                VALUE,
                reg,
                0,
                width - 1,
            ));
            reg
        };
        let need_old =
            flags_live.cf() || (flags_live.of() && n == 1 && instr.mnemonic() != Mnemonic::Sar);
        if need_old {
            // The bit shifted out and the old top bit both come from the
            // operand before the shift.
            self.op(asm::mov(true, TAIL, VALUE));
        }
        let left = instr.mnemonic() == Mnemonic::Shl;
        match instr.mnemonic() {
            // A left shift needs the width mask back; the right shifts keep it.
            Mnemonic::Shl => {
                self.op(asm::bitfield(
                    true,
                    Bitfield::Unsigned,
                    VALUE,
                    VALUE,
                    64 - n,
                    63 - n,
                ));
                self.op(asm::bitfield(
                    true,
                    Bitfield::Unsigned,
                    VALUE,
                    VALUE,
                    0,
                    width - 1,
                ));
            }
            Mnemonic::Shr => self.op(asm::bitfield(true, Bitfield::Unsigned, VALUE, VALUE, n, 63)),
            // `sar` has to see the operand's sign, which the zero-extended copy
            // does not carry.
            _ => {
                self.op(asm::bitfield(
                    true,
                    Bitfield::Signed,
                    VALUE,
                    VALUE,
                    0,
                    width - 1,
                ));
                self.op(asm::bitfield(true, Bitfield::Signed, VALUE, VALUE, n, 63));
            }
        }
        if set_flags {
            // N and Z from the narrow result, C and V cleared for now.
            self.op(asm::bitfield(
                false,
                Bitfield::Unsigned,
                IMM,
                VALUE,
                width,
                width - 1,
            ));
            self.op(asm::logic(false, Logic::Ands, ZR, IMM, IMM));
            if flags_live.cf() {
                // CF is the last bit shifted out, stored inverted as usual.
                let out = if left { width - n } else { n - 1 };
                self.op(asm::rmif(TAIL, (out + 63) % 64, 0b0010));
                self.op(asm::CFINV);
            }
            // OF is defined for a count of one: the top bit changed for `shl`,
            // the old top bit for `shr`, and zero for `sar`.
            if flags_live.of() && n == 1 {
                match instr.mnemonic() {
                    Mnemonic::Shl => {
                        // `(2 * operand) ^ operand`, top bit: the result's top
                        // bit against the operand's, as the wide path does.
                        self.op(asm::add_sub(true, false, false, IMM, TAIL, TAIL, 0));
                        self.op(asm::logic(true, Logic::Eor, IMM, IMM, TAIL));
                        self.op(asm::rmif(IMM, width - 1, 0b0001));
                    }
                    Mnemonic::Shr => self.op(asm::rmif(TAIL, width - 1, 0b0001)),
                    _ => {}
                }
            }
            self.shadow_flags(VALUE, TAIL, ZR, false, 0);
        }
        if memory && !stored {
            let a = address(instr)?;
            self.access(&a, size, false, VALUE);
        } else if !memory {
            self.op(asm::bitfield(
                true,
                Bitfield::Insert,
                target,
                VALUE,
                0,
                width - 1,
            ));
        }
        Ok(())
    }
}
