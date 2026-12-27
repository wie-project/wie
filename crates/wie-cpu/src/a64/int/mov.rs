//! Moves, exchanges and the stack: `mov`/`movzx`/`movsx`, `xchg`, `bswap`,
//! sign extension into `rdx` and `push`/`pop`.

use iced_x86::{Instruction, Mnemonic, OpKind};

use super::super::asm::{self, Bitfield, Pair, Size, ZR};
use super::super::translate::{Emitter, FLAGS, IMM, RSP, TranslateError, VALUE, unsupported};
use super::{access_size, address, gpr, is_high_byte, operand};

impl Emitter {
    pub(in crate::a64) fn mov(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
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
                    _ => {
                        // The value goes to `VALUE`, not `IMM`: `access`
                        // computes an address it cannot do inline through
                        // `IMM`, so an immediate kept there is overwritten by
                        // the displacement and the store writes that instead
                        // (`movl $1,0xf5b0(%rdi)` wrote `0xf5b0`).
                        asm::mov_imm(&mut self.code, VALUE, instr.immediate(1));
                        VALUE
                    }
                };
                self.access(&address(instr)?, size, false, src);
            }
            // `mov al,[mem]` and `mov dl,cl`: the destination is a byte or a
            // word of a host register that holds the whole guest register, so
            // the value has to be merged in. Writing the register would clear
            // the bits x86 keeps.
            OpKind::Register if instr.op0_register().size() < 4 => {
                let reg = instr.op0_register();
                if is_high_byte(reg) {
                    return Err(unsupported(instr));
                }
                let width = if reg.size() == 1 { 8 } else { 16 };
                match instr.op1_kind() {
                    OpKind::Memory => {
                        let size = access_size(instr)?;
                        self.access(&address(instr)?, size, true, VALUE);
                    }
                    OpKind::Register => {
                        let rm = instr.op1_register();
                        if is_high_byte(rm) {
                            return Err(unsupported(instr));
                        }
                        let rm = rm.full_register().number() as u32;
                        self.op(asm::bitfield(
                            false,
                            Bitfield::Unsigned,
                            VALUE,
                            rm,
                            0,
                            width - 1,
                        ));
                    }
                    _ => asm::mov_imm(
                        &mut self.code,
                        VALUE,
                        instr.immediate(1) & ((1 << width) - 1),
                    ),
                }
                let dst = reg.full_register().number() as u32;
                self.op(asm::bitfield(
                    true,
                    Bitfield::Insert,
                    dst,
                    VALUE,
                    0,
                    width - 1,
                ));
                return Ok(());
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

    /// `movsx`/`movsxd`: sign-extend a narrow source into the destination.
    ///
    /// The destination width is the destination register's, so `movsx eax, cl`
    /// sign-extends into 32 bits and zeroes the top half, which is what
    /// `sbfm` with a 32-bit `sf` does.
    pub(in crate::a64) fn movsx(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let (rd, wide) = gpr(instr, instr.op0_register())?;
        // `ah`..`bh` are bits 8..15 of their host register, which is a field a
        // bitfield move takes as happily as the low byte.
        if instr.op1_kind() == OpKind::Register && is_high_byte(instr.op1_register()) {
            let rn = instr.op1_register().full_register().number() as u32;
            self.op(asm::bitfield(wide, Bitfield::Signed, rd, rn, 8, 15));
            return Ok(());
        }
        let size = match instr.op1_kind() {
            OpKind::Memory => access_size(instr)?,
            _ => {
                let reg = instr.op1_register();
                if reg.size() == 1 { Size::B } else { Size::H }
            }
        };
        let bits = 8 << size as u32;
        let rn = match instr.op1_kind() {
            OpKind::Memory => {
                self.access(&address(instr)?, size, true, VALUE);
                VALUE
            }
            _ => instr.op1_register().full_register().number() as u32,
        };
        self.op(asm::bitfield(wide, Bitfield::Signed, rd, rn, 0, bits - 1));
        Ok(())
    }

    /// `movsxd r64, r/m32`, the x86-64 spelling that iced reports on its own.
    pub(in crate::a64) fn movsxd(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let (rd, _) = gpr(instr, instr.op0_register())?;
        let rn = match instr.op1_kind() {
            OpKind::Memory => {
                self.access(&address(instr)?, Size::W, true, VALUE);
                VALUE
            }
            _ => instr.op1_register().full_register().number() as u32,
        };
        self.op(asm::bitfield(true, Bitfield::Signed, rd, rn, 0, 31));
        Ok(())
    }

    /// `cdqe`/`cwde`: sign-extend the accumulator in place.
    ///
    /// The operand is implicit, so there is no register to read from the
    /// instruction: guest `rax` is host `x0`.
    pub(in crate::a64) fn cdqe(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        const RAX: u32 = 0;
        // The source is half the destination: 32 of 64 for `cdqe`, 16 of 32 for
        // `cwde`, and the second zero-extends the top half on the way.
        let wide = instr.mnemonic() == Mnemonic::Cdqe;
        let bits = if wide { 32 } else { 16 };
        self.op(asm::bitfield(wide, Bitfield::Signed, RAX, RAX, 0, bits - 1));
        Ok(())
    }

    /// `bswap r32`/`bswap r64`: reverse the bytes in place, one `rev`.
    ///
    /// Every SHA-2 block and every CRC loop runs it once per word, so this is
    /// the hottest instruction a real guest leaves to the fallback: the
    /// SHA-256 test of a 32 MiB file spent 8.4 million round trips here.
    pub(in crate::a64) fn bswap(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let (rd, wide) = gpr(instr, instr.op_register(0))?;
        self.op(asm::rev(wide, rd, rd));
        Ok(())
    }

    /// `cdq`/`cqo`: the sign of the accumulator into the half that `div` and
    /// `idiv` read as the high half.
    ///
    /// These open every signed divide, so they belong on the same path as the
    /// `div` work in §11. Both *write* the whole of `rdx`, and the W form of the
    /// shift zero-extends, which is what writing `edx` does — one word, no
    /// scratch and no flag. The operand is implicit: guest `rax` is host `x0`
    /// and guest `rdx` is host `x2`.
    ///
    /// `cwd` is not here. It writes `dx` alone, so the sign has to be inserted
    /// into `rdx` rather than written over it, and the only guest sequence that
    /// contains it is a 16-bit `idiv`, which is a deliberate fallback: a
    /// lowering nothing can reach is not worth a scratch register.
    pub(in crate::a64) fn cdq(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        const RAX: u32 = 0;
        const RDX: u32 = 2;
        let (wide, shift) = match instr.mnemonic() {
            Mnemonic::Cqo => (true, 63),
            _ => (false, 31),
        };
        self.op(asm::bitfield(
            wide,
            Bitfield::Signed,
            RDX,
            RAX,
            shift,
            shift,
        ));
        Ok(())
    }

    /// `cld`/`std`: the direction flag, which the translator carries in the
    /// shadow flag register because `NZCV` has no room for it. Translated
    /// because a `memcpy` loop runs it once per call and each fallback is a
    /// 2.5 us round trip.
    pub(in crate::a64) fn direction_flag(
        &mut self,
        instr: &Instruction,
    ) -> Result<(), TranslateError> {
        let src = if instr.mnemonic() == Mnemonic::Std {
            asm::mov_imm(&mut self.code, IMM, 1);
            IMM
        } else {
            ZR
        };
        self.op(asm::bitfield(true, Bitfield::Insert, FLAGS, src, 62, 2));
        Ok(())
    }

    /// `xchg`, which swaps two registers or a register and memory and touches
    /// no flag. A guest spinlock does this with a `lock` prefix.
    pub(in crate::a64) fn xchg(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        match (instr.op0_kind(), instr.op1_kind()) {
            (OpKind::Register, OpKind::Register) => {
                let (a, wide) = gpr(instr, instr.op0_register())?;
                let (b, _) = gpr(instr, instr.op1_register())?;
                // A 32-bit swap must zero both upper halves, so the moves take
                // the operand width rather than 64 bits.
                self.op(asm::mov(wide, IMM, a));
                self.op(asm::mov(wide, a, b));
                self.op(asm::mov(wide, b, IMM));
            }
            (OpKind::Memory, OpKind::Register) | (OpKind::Register, OpKind::Memory) => {
                let size = access_size(instr)?;
                let a = address(instr)?;
                self.exchange_memory(instr, &a, size)?;
            }
            _ => return Err(unsupported(instr)),
        }
        Ok(())
    }

    pub(in crate::a64) fn movzx(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let (rd, _) = gpr(instr, instr.op0_register())?;
        if instr.op1_kind() == OpKind::Memory {
            let size = access_size(instr)?;
            self.access(&address(instr)?, size, true, rd);
        } else {
            let reg = instr.op1_register();
            if is_high_byte(reg) {
                // `movzx r32, ah`: bits 8..15, zero-extended.
                let rn = reg.full_register().number() as u32;
                self.op(asm::bitfield(false, Bitfield::Unsigned, rd, rn, 8, 15));
                return Ok(());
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

/// Whether `instr` pushes (`true`) or pops a whole register other than `rsp`,
/// and which: what [`Emitter::stack_run`] takes.
pub(crate) fn stack_move(instr: &Instruction) -> Option<(bool, u32)> {
    let push = match instr.mnemonic() {
        Mnemonic::Push => true,
        Mnemonic::Pop => false,
        _ => return None,
    };
    if instr.op0_kind() != OpKind::Register {
        return None;
    }
    match gpr(instr, instr.op0_register()) {
        Ok((reg, true)) if reg != RSP => Some((push, reg)),
        _ => None,
    }
}

impl Emitter {
    /// `lea`: the address itself, zero-extended for a 32-bit destination.
    pub(in crate::a64) fn load_address(
        &mut self,
        instr: &Instruction,
    ) -> Result<(), TranslateError> {
        let (rd, wide) = gpr(instr, instr.op0_register())?;
        // `lea` alone takes the `67h` forms: it only needs the low half of the
        // sum, where a memory access would need it before the access.
        let short = instr.memory_base().is_gpr32() || instr.memory_index().is_gpr32();
        let mut a = operand(instr, short)?;
        if short {
            // iced reports the 32-bit displacement zero-extended.
            a.disp = i64::from(a.disp as i32);
        }
        self.sum(wide && !short, &a, rd);
        Ok(())
    }

    /// The registers `regs` pushed, or popped, by that many instructions in a
    /// row: in pairs, and with one update of `rsp` in place of one each, which
    /// every instruction would otherwise wait for.
    ///
    /// `rsp` moves last, or with the only access. So wherever the run is cut,
    /// the guest is where it was before the first instruction, but for stores
    /// that are made again and registers that are loaded again: the engine may
    /// start over from there, and does for a fault (`VmCpu::run_guest`).
    pub(in crate::a64) fn stack_run(&mut self, push: bool, regs: &[u32]) {
        let len = regs.len() as i32 * 8;
        if let &[first, second] = regs {
            self.op(if push {
                asm::x_pair(Pair::Pre, false, second, first, RSP, -16)
            } else {
                asm::x_pair(Pair::Post, true, first, second, RSP, 16)
            });
            return;
        }
        // The odd one is the last pushed and the first popped, so that a pair is
        // loaded as it was stored: in TSO mode a load that a store only partly
        // covers is slow.
        let odd = regs.len() % 2;
        let (single, pairs) = if push {
            let (pairs, single) = regs.split_at(regs.len() - odd);
            (single, pairs)
        } else {
            regs.split_at(odd)
        };
        for &reg in single {
            let at = if push { -len } else { 0 };
            self.op(asm::mem_unscaled(Size::X, !push, reg, RSP, at));
        }
        for (i, pair) in pairs.as_chunks::<2>().0.iter().enumerate() {
            let [first, second] = *pair;
            let i = i as i32;
            self.op(if push {
                asm::x_pair(Pair::Offset, false, second, first, RSP, -16 * (i + 1))
            } else {
                let at = 8 * odd as i32 + 16 * i;
                asm::x_pair(Pair::Offset, true, first, second, RSP, at)
            });
        }
        let len = len.unsigned_abs();
        self.op(asm::add_sub_imm(true, push, false, RSP, RSP, len));
    }

    pub(in crate::a64) fn push(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let src = match instr.op0_kind() {
            OpKind::Register => match gpr(instr, instr.op0_register())? {
                // Writeback with Rt == Rn is unpredictable on AArch64.
                (n, true) if n != RSP => n,
                _ => return Err(unsupported(instr)),
            },
            OpKind::Immediate8to64 | OpKind::Immediate32to64 => self.source(instr, 0)?,
            _ => return Err(unsupported(instr)),
        };
        self.guard(Some(RSP), 8, false);
        self.op(asm::mem_pre(Size::X, false, src, RSP, -8));
        Ok(())
    }

    pub(in crate::a64) fn pop(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        match instr.op0_kind() {
            OpKind::Register => match gpr(instr, instr.op0_register())? {
                (n, true) if n != RSP => {
                    self.guard(Some(RSP), 8, true);
                    self.op(asm::mem_post(Size::X, true, n, RSP, 8));
                }
                _ => return Err(unsupported(instr)),
            },
            // `pop qword [mem]` (`8f /0`). x86 computes a destination addressed
            // off `rsp` *after* the pop, so `pop [rsp+0xa0]` writes to
            // `old_rsp + 8 + 0xa0`. `rsp` itself moves only once the store has
            // committed: a store that faults (a code page, a demand fault) is
            // replayed from the start of the instruction, and an `rsp` already
            // advanced would pop twice.
            OpKind::Memory if access_size(instr)? == Size::X => {
                let mut a = address(instr)?;
                if a.base == Some(RSP) {
                    a.disp += 8;
                }
                self.guard(Some(RSP), 8, true);
                self.op(asm::mem_unscaled(Size::X, true, VALUE, RSP, 0));
                self.access(&a, Size::X, false, VALUE);
                self.op(asm::add_sub_imm(true, false, false, RSP, RSP, 8));
            }
            _ => return Err(unsupported(instr)),
        }
        Ok(())
    }
}
