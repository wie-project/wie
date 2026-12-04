//! Bit tests and the conditional forms: `bt*`, `setcc`, and the narrow
//! logic/compare helpers they share.

use iced_x86::{Instruction, Mnemonic, OpKind};

use super::super::asm::{self, Bitfield, Cond, Logic, Size, ZR};
use super::super::flags::{LiveFlags, condition};
use super::super::translate::{AUX, Emitter, IMM, TAIL, TranslateError, VALUE, unsupported};
use super::{access_size, address, gpr, is_high_byte};

impl Emitter {
    /// `btc r, imm8`. Only CF is defined; ZF is documented as unaffected.
    /// `bt`, `bts`, `btr` and `btc` with a register destination and a bit
    /// number, which is the form compilers emit. `CF` is the bit as it was and
    /// `ZF` is documented as unaffected, so only `C` is written.
    pub(in crate::a64) fn bit_test(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        if instr.op0_kind() != OpKind::Register || instr.op1_kind() != OpKind::Immediate8 {
            return Err(unsupported(instr));
        }
        let (rd, wide) = gpr(instr, instr.op0_register())?;
        let width = if wide { 64 } else { 32 };
        let bit = u32::from(instr.immediate8()) & (width - 1);
        if flags_live.cf() {
            // Stored inverted: C = !old bit. `rmif` reads the rotated register,
            // so the selected bit is rotated to the mask's `C` position.
            self.op(asm::mvn(true, VALUE, rd));
            self.op(asm::rmif(VALUE, (bit + 63) % 64, 0b0010));
        }
        let one = 1_u64 << bit;
        match instr.mnemonic() {
            Mnemonic::Bt => {}
            Mnemonic::Btc => {
                asm::mov_imm(&mut self.code, IMM, one);
                self.op(asm::logic(wide, Logic::Eor, rd, rd, IMM));
            }
            Mnemonic::Bts => {
                asm::mov_imm(&mut self.code, IMM, one);
                self.op(asm::logic(wide, Logic::Orr, rd, rd, IMM));
            }
            Mnemonic::Btr => {
                asm::mov_imm(&mut self.code, IMM, !one);
                self.op(asm::logic(wide, Logic::And, rd, rd, IMM));
            }
            _ => return Err(unsupported(instr)),
        }
        Ok(())
    }

    /// `cmovcc` and `setcc`.
    pub(in crate::a64) fn conditional(
        &mut self,
        instr: &Instruction,
    ) -> Result<(), TranslateError> {
        let cond: Cond = condition(instr.condition_code()).ok_or_else(|| unsupported(instr))?;
        if instr.op_count() == 2 {
            let (rd, wide) = gpr(instr, instr.op0_register())?;
            // A memory source is read whether or not the condition holds.
            let src = self.source(instr, 1)?;
            self.op(asm::csel(wide, rd, src, rd, cond));
            return Ok(());
        }
        // `VALUE`, not `IMM`: the address of a memory destination can need
        // `IMM`, and it would store the displacement rather than the bit.
        self.op(asm::cset(VALUE, cond));
        if instr.op0_kind() == OpKind::Memory {
            let a = address(instr)?;
            self.access(&a, Size::B, false, VALUE);
        } else {
            let reg = instr.op0_register();
            if reg.size() != 1 || is_high_byte(reg) {
                return Err(unsupported(instr));
            }
            let rd = reg.full_register().number() as u32;
            self.op(asm::bitfield(true, Bitfield::Insert, rd, VALUE, 0, 7));
        }
        Ok(())
    }

    /// 8- and 16-bit `and`, `or` and `xor`.
    ///
    /// The guest's register holds the full 64 bits, so a narrow write has to
    /// merge: the operand is zero-extended with `ubfx`, the result goes back
    /// with `bfi`. Flags come from the zero-extended result, which is the narrow
    /// operation's answer — `ands` then clears Z, N, C and V exactly as x86
    /// wants, apart from the carry, which is stored inverted.
    pub(super) fn narrow_logic(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        let set_flags = flags_live.any();
        let shadow_live = set_flags && self.shadow_live();
        let size = match instr.op0_kind() {
            OpKind::Memory => access_size(instr)?,
            OpKind::Register if instr.op0_register().size() == 1 => Size::B,
            _ => Size::H,
        };
        let width = 8 << size as u32;
        let mask = (1_u64 << width) - 1;
        // The destination, before the operation: `VALUE` holds it, `TAIL` keeps
        // a copy for the `AF` nibble.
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
        if shadow_live {
            self.op(asm::mov(true, TAIL, VALUE));
        }
        // The source, in `IMM`.
        match instr.op1_kind() {
            OpKind::Register => {
                let reg = instr.op1_register();
                if is_high_byte(reg) {
                    return Err(unsupported(instr));
                }
                let reg = reg.full_register().number() as u32;
                self.op(asm::bitfield(
                    false,
                    Bitfield::Unsigned,
                    IMM,
                    reg,
                    0,
                    width - 1,
                ));
            }
            OpKind::Memory => {
                let a = address(instr)?;
                self.access(&a, size, true, IMM);
            }
            _ => asm::mov_imm(&mut self.code, IMM, instr.immediate(1) & mask),
        }
        let op = match instr.mnemonic() {
            Mnemonic::And => Logic::And,
            Mnemonic::Or => Logic::Orr,
            _ => Logic::Eor,
        };
        self.op(asm::logic(true, op, VALUE, VALUE, IMM));
        if set_flags {
            // `SF` is the narrow result's top bit, so test the result at the
            // top of a word; `ands` then gives Z, N, and clears C and V.
            self.op(asm::bitfield(
                false,
                Bitfield::Unsigned,
                IMM,
                VALUE,
                width,
                width - 1,
            ));
            self.op(asm::logic(false, Logic::Ands, ZR, IMM, IMM));
            // Stored carry is inverted, and x86 clears `CF` here.
            if flags_live.cf() {
                self.op(asm::CFINV);
            }
            if shadow_live {
                self.shadow_flags(VALUE, TAIL, ZR, false, 0);
            }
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

    /// 8- and 16-bit `cmp` and `test`: compare in the top bits of a W register,
    /// which gives the narrow operation's N, Z, C and V.
    pub(in crate::a64) fn narrow_compare(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        let set_flags = flags_live.any();
        let shadow_live = set_flags && self.shadow_live();
        let size = match instr.op0_kind() {
            OpKind::Memory => access_size(instr)?,
            OpKind::Register if instr.op0_register().size() == 1 => Size::B,
            _ => Size::H,
        };
        let width = 8 << size as u32;
        let mask = (1_u64 << width) - 1;
        let up = 32 - width;
        let arithmetic = instr.mnemonic() == Mnemonic::Cmp;
        let op1_imm = !matches!(instr.op1_kind(), OpKind::Register | OpKind::Memory);

        // Fast paths when `PF`/`AF` are dead and op1 is an immediate:
        // 1. `test r/m, imm` with `SF` dead: `ands wzr, src, #(imm & mask)`
        //    sets Z/V/C directly without shifting either operand.
        // 2. `cmp r/m, 0` with only `ZF` live: `ldrb`/`ldrh` already zero-
        //    extends, and `ands wzr, reg, #mask` tests a register in one word.
        if !shadow_live && op1_imm && set_flags {
            let imm_masked = instr.immediate(1) & mask;
            if !arithmetic && !flags_live.sf() {
                let src = match instr.op0_kind() {
                    OpKind::Register => {
                        let reg = instr.op0_register();
                        if is_high_byte(reg) {
                            return Err(unsupported(instr));
                        }
                        reg.full_register().number() as u32
                    }
                    OpKind::Memory => {
                        let a = address(instr)?;
                        self.access(&a, size, true, VALUE);
                        VALUE
                    }
                    _ => return Err(unsupported(instr)),
                };
                if imm_masked == 0 {
                    self.op(asm::logic(false, Logic::Ands, ZR, ZR, ZR));
                    if flags_live.cf() {
                        self.op(asm::CFINV);
                    }
                    return Ok(());
                }
                if let Some(encoded) = asm::logic_imm(false, Logic::Ands, ZR, src, imm_masked) {
                    self.op(encoded);
                    if flags_live.cf() {
                        self.op(asm::CFINV);
                    }
                    return Ok(());
                }
                // Non-bitmask immediate (rare): materialize without shifting.
                asm::mov_imm(&mut self.code, IMM, imm_masked);
                self.op(asm::logic(false, Logic::Ands, ZR, src, IMM));
                if flags_live.cf() {
                    self.op(asm::CFINV);
                }
                return Ok(());
            }
            if arithmetic && imm_masked == 0 && flags_live.zf_only() {
                match instr.op0_kind() {
                    OpKind::Register => {
                        let reg = instr.op0_register();
                        if is_high_byte(reg) {
                            return Err(unsupported(instr));
                        }
                        let reg = reg.full_register().number() as u32;
                        if let Some(encoded) = asm::logic_imm(false, Logic::Ands, ZR, reg, mask) {
                            self.op(encoded);
                            return Ok(());
                        }
                    }
                    OpKind::Memory => {
                        let a = address(instr)?;
                        self.access(&a, size, true, VALUE);
                        self.op(asm::add_sub_imm(false, true, true, ZR, VALUE, 0));
                        return Ok(());
                    }
                    _ => return Err(unsupported(instr)),
                }
            }
        }

        let operand = |e: &mut Self, op: u32, into: u32| -> Result<u32, TranslateError> {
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
                    // Pre-shift immediate at compile time; zero needs no mov.
                    let shifted = (instr.immediate(op) & mask) << up;
                    if shifted == 0 {
                        return Ok(ZR);
                    }
                    asm::mov_imm(&mut e.code, into, shifted);
                    return Ok(into);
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
            Ok(into)
        };
        let lhs = operand(self, 0, VALUE)?;
        let rhs = operand(self, 1, IMM)?;
        // The operands sit at the top of the word, so the result only needs to
        // live in `AUX` when `PF`/`AF` are live.
        let rd = if shadow_live { AUX } else { ZR };
        if arithmetic {
            self.op(asm::add_sub(false, true, set_flags, rd, lhs, rhs, 0));
        } else {
            let op = if set_flags { Logic::Ands } else { Logic::And };
            self.op(asm::logic(false, op, rd, lhs, rhs));
            if flags_live.cf() {
                self.op(asm::CFINV);
            }
        }
        if shadow_live {
            // `AF` needs the minuend before the subtraction overwrites nothing:
            // `lhs` still holds it, so this is the copy, not a move of the
            // result.
            self.op(asm::mov(false, TAIL, lhs));
            self.shadow_flags(rd, TAIL, rhs, arithmetic, up);
        }
        Ok(())
    }
}
