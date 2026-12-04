//! Instructions that read memory and write it back.
//!
//! Two things have to hold that a plain load, compute, store does not give.
//!
//! - **A refused store faults with the state untouched.** The flags are written
//!   between the load and the store, and a handler that makes the page writable
//!   runs the instruction again: `adc` would then add a different carry. So the
//!   loaded value is stored straight back *before* anything is computed, and the
//!   fault lands there.
//! - **A `lock` prefix is atomic**, as is `xchg` with memory without one. One
//!   LSE instruction does the whole read-modify-write and hands back the old
//!   value, from which the flags are computed as for the plain form. It faults,
//!   if at all, before anything changes. A misaligned operand faults too, and
//!   the engine hands that instruction to the interpreter.

use iced_x86::{Instruction, Mnemonic, OpKind};

use super::asm::{self, Atomic, Cond, Size, ZR};
use super::flags::LiveFlags;
use super::int::{Address, address, gpr, is_high_byte};
use super::invalid_access;
use super::translate::{ADDR, AUX, Emitter, SEG, TAIL, TranslateError, VALUE, unsupported};

impl Emitter {
    /// Bring the memory destination of a read-modify-write into [`VALUE`].
    ///
    /// `true` when the new value is already in memory (the locked forms), so
    /// the caller computes the flags and stores nothing. When `touch_flags` is
    /// false for a non-locked op, no flags change before the real store, so the
    /// pre-store fault probe is skipped.
    pub(super) fn load_for_update(
        &mut self,
        instr: &Instruction,
        a: &Address,
        size: Size,
        touch_flags: bool,
    ) -> Result<bool, TranslateError> {
        if !instr.has_lock_prefix() {
            self.access(a, size, true, VALUE);
            if touch_flags {
                self.access(a, size, false, VALUE);
            }
            return Ok(false);
        }
        let mnemonic = instr.mnemonic();
        let operation = match mnemonic {
            Mnemonic::Add
            | Mnemonic::Sub
            | Mnemonic::Adc
            | Mnemonic::Sbb
            | Mnemonic::Inc
            | Mnemonic::Dec => Atomic::Add,
            Mnemonic::Or => Atomic::Set,
            Mnemonic::And => Atomic::Clear,
            Mnemonic::Xor => Atomic::Eor,
            // `neg`, `not` and the bit tests have no one-instruction form.
            _ => return Err(unsupported(instr)),
        };
        // The address first: forming it may use `IMM`.
        self.pointer(a, size);
        // The operand, in `AUX`.
        match mnemonic {
            Mnemonic::Inc => asm::mov_imm(&mut self.code, AUX, 1),
            Mnemonic::Dec => asm::mov_imm(&mut self.code, AUX, u64::MAX),
            _ if instr.op1_kind() == OpKind::Register => {
                let reg = instr.op1_register();
                if is_high_byte(reg) {
                    return Err(unsupported(instr));
                }
                let reg = reg.full_register().number() as u32;
                self.op(asm::mov(true, AUX, reg));
            }
            _ => asm::mov_imm(&mut self.code, AUX, instr.immediate(1)),
        }
        // `CF` is stored inverted, so "C set" means no carry to add. Neither
        // word touches the flags: the instruction may still fault.
        if matches!(mnemonic, Mnemonic::Adc | Mnemonic::Sbb) {
            self.op(asm::csinc(true, AUX, AUX, AUX, Cond::Hs));
        }
        match mnemonic {
            Mnemonic::Sub | Mnemonic::Sbb => {
                self.op(asm::add_sub(true, true, false, AUX, ZR, AUX, 0));
            }
            // `ldclr` clears the bits it is given.
            Mnemonic::And => self.op(asm::mvn(true, AUX, AUX)),
            _ => {}
        }
        self.op(asm::atomic(operation, size, AUX, VALUE, ADDR));
        Ok(true)
    }

    /// The effective address in [`ADDR`], for the instructions that take a base
    /// register and nothing else.
    pub(super) fn pointer(&mut self, a: &Address, size: Size) {
        if a.segment {
            asm::mov_imm(&mut self.code, ADDR, a.disp as u64);
            if let Some(base) = a.base {
                self.op(asm::add_sub(true, false, false, ADDR, ADDR, base, 0));
            }
            if let Some((index, shift)) = a.index {
                self.op(asm::add_sub(true, false, false, ADDR, ADDR, index, shift));
            }
            self.op(asm::add_sub(true, false, false, ADDR, ADDR, SEG, 0));
        } else if a.base.is_none() && a.index.is_none() {
            asm::mov_imm(&mut self.code, ADDR, a.disp as u64);
            if a.disp as u64 >> 63 == 1 {
                self.op(super::trap(invalid_access(size as u32, true)));
                return;
            }
        } else {
            self.lea(a, ADDR);
        }
        self.guard(None, 1 << size as u32, false);
    }

    /// `xchg` between a register and memory, atomic with or without `lock`.
    pub(super) fn exchange_memory(
        &mut self,
        instr: &Instruction,
        a: &Address,
        size: Size,
    ) -> Result<(), TranslateError> {
        let reg = match instr.op0_kind() {
            OpKind::Register => instr.op0_register(),
            _ => instr.op1_register(),
        };
        let (rn, wide) = gpr(instr, reg)?;
        self.pointer(a, size);
        self.op(asm::atomic(Atomic::Swap, size, rn, VALUE, ADDR));
        self.op(asm::mov(wide, rn, VALUE));
        Ok(())
    }

    /// `xadd`: the destination takes the sum and the source register the old
    /// destination. Locked, the sum is `ldaddal`'s own store.
    ///
    /// Every `InterlockedIncrement` whose result is used compiles to this, so
    /// it is what a reference count costs.
    pub(super) fn exchange_add(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        let (rs, wide) = gpr(instr, instr.op1_register())?;
        let memory = match instr.op0_kind() {
            OpKind::Memory => Some((address(instr)?, if wide { Size::X } else { Size::W })),
            _ => None,
        };
        let locked = memory.is_some() && instr.has_lock_prefix();
        // The old destination, in `VALUE`.
        let destination = match &memory {
            Some((a, size)) => {
                if locked {
                    self.pointer(a, *size);
                    self.op(asm::atomic(Atomic::Add, *size, rs, VALUE, ADDR));
                } else {
                    self.access(a, *size, true, VALUE);
                    if flags_live.any() {
                        self.access(a, *size, false, VALUE);
                    }
                }
                None
            }
            None => {
                let (rd, _) = gpr(instr, instr.op0_register())?;
                self.op(asm::mov(wide, VALUE, rd));
                Some(rd)
            }
        };
        self.op(asm::add_sub(
            wide,
            false,
            flags_live.any(),
            AUX,
            VALUE,
            rs,
            0,
        ));
        if flags_live.cf() {
            self.op(asm::CFINV);
        }
        if flags_live.any() && self.shadow_live() {
            self.op(asm::mov(wide, TAIL, VALUE));
            self.shadow_flags(AUX, TAIL, rs, true, 0);
        }
        if let Some((a, size)) = &memory
            && !locked
        {
            self.access(a, *size, false, AUX);
        }
        self.op(asm::mov(wide, rs, VALUE));
        // Last, so that `xadd r, r` keeps the sum.
        if let Some(rd) = destination {
            self.op(asm::mov(wide, rd, AUX));
        }
        Ok(())
    }
}
