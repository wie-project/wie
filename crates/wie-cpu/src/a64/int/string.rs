//! String instructions and `cmpxchg`: the two multi-step memory sequences.

use iced_x86::{Instruction, Mnemonic, OpKind, Register};

use super::super::asm::{self, Bitfield, Cond, Size, ZR};
use super::super::translate::{
    ADDR, AUX, Emitter, FLAGS, TAIL, TranslateError, VALUE, unsupported,
};
use super::{access_size, address, gpr};

impl Emitter {
    /// `movs`/`stos`, as an inline loop when `rep` is present.
    ///
    /// The fallback runs a whole `rep` inside one iced step, which is fast per
    /// *instruction* but still pays a 2.5 us round trip for it; a `memcpy` in a
    /// loop is the last place in these guests where that showed. This is the
    /// translator's first backward branch, and it keeps `DF` — the direction
    /// flag is bit 2 of the shadow register, and the step is `-size` when set.
    ///
    /// Nothing here writes a flag: the counter is decremented without them and
    /// the loop closes with `cbnz`, so a string op leaves `NZCV` alone without
    /// the save and restore an arithmetic comparison would need.
    pub(in crate::a64) fn string_op(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        const RSI: u32 = 6;
        const RDI: u32 = 7;
        const RCX: u32 = 1;
        const RAX: u32 = 0;
        if instr.segment_prefix() != Register::None
            || !super::super::translate::is_string_form(instr)
        {
            // `[rsi]`/`[rdi]` are fixed, so a prefixed or explicit-operand form
            // is a different instruction and not this one.
            return Err(unsupported(instr));
        }
        let (size, store_only) = match instr.mnemonic() {
            Mnemonic::Movsb => (Size::B, false),
            Mnemonic::Movsw => (Size::H, false),
            Mnemonic::Movsd => (Size::W, false),
            Mnemonic::Movsq => (Size::X, false),
            Mnemonic::Stosb => (Size::B, true),
            Mnemonic::Stosw => (Size::H, true),
            Mnemonic::Stosd => (Size::W, true),
            Mnemonic::Stosq => (Size::X, true),
            _ => return Err(unsupported(instr)),
        };
        // `TAIL` = +size, or -size when `DF` is set: 1 - 2*DF, times the width.
        self.op(asm::bitfield(true, Bitfield::Unsigned, AUX, FLAGS, 2, 2));
        self.op(asm::add_sub(true, false, false, AUX, AUX, AUX, 0));
        self.op(asm::add_sub(true, true, false, AUX, ZR, AUX, 0));
        self.op(asm::add_sub_imm(true, false, false, AUX, AUX, 1));
        asm::mov_imm(&mut self.code, TAIL, 1 << size as u32);
        self.op(asm::mul(true, TAIL, TAIL, AUX));

        // `rep` with a zero count does nothing at all.
        let entry = self.code.len();
        let repeats = instr.has_rep_prefix();
        if repeats {
            // `rep` with a zero count does nothing at all.
            self.op(asm::cbz(RCX));
        }
        let body = self.code.len();
        if store_only {
            self.guard(Some(RDI), 1 << size as u32, false);
            self.op(asm::mem_unscaled(size, false, RAX, RDI, 0));
        } else {
            self.guard(Some(RSI), 1 << size as u32, true);
            self.op(asm::mem_unscaled(size, true, VALUE, RSI, 0));
            self.guard(Some(RDI), 1 << size as u32, false);
            self.op(asm::mem_unscaled(size, false, VALUE, RDI, 0));
            self.op(asm::add_sub(true, false, false, RSI, RSI, TAIL, 0));
        }
        self.op(asm::add_sub(true, false, false, RDI, RDI, TAIL, 0));
        if repeats {
            self.op(asm::add_sub_imm(true, true, false, RCX, RCX, 1));
            let back = self.code.len();
            self.op(asm::cbnz(RCX));
            // The empty count falls out of the loop, the others take the next
            // iteration.
            let out = self.code.len() as i64 - entry as i64;
            let (exit, loop_back) = match (
                asm::patch(self.code[entry], out),
                asm::patch(self.code[back], body as i64 - back as i64),
            ) {
                (Some(exit), Some(loop_back)) => (exit, loop_back),
                // Unreachable for a six-instruction body; refuse rather than
                // emit a branch nobody patched.
                _ => return Err(unsupported(instr)),
            };
            self.code[entry] = exit;
            self.code[back] = loop_back;
        }
        Ok(())
    }

    /// `cmpxchg`: compare `rax` with the destination, store the source if they
    /// match and load the destination into `rax` if they do not.
    ///
    /// Two paths and a branch. Folding it into one path needs the store to
    /// happen either way, which writes the upper half of a 32-bit register
    /// destination that x86 only clears when the comparison *succeeds*.
    pub(in crate::a64) fn cmpxchg(
        &mut self,
        instr: &Instruction,
        flags_live: bool,
    ) -> Result<(), TranslateError> {
        const RAX: u32 = 0;
        let memory = if instr.op0_kind() == OpKind::Memory {
            let size = access_size(instr)?;
            if !matches!(size, Size::W | Size::X) {
                return Err(unsupported(instr));
            }
            Some((address(instr)?, size))
        } else {
            None
        };
        let locked = memory.is_some() && instr.has_lock_prefix();
        let (dst, wide) = match &memory {
            Some((a, size)) => {
                if locked {
                    // The compare and the store are one `casal`; what follows
                    // only reports it, from the old value it hands back.
                    let (src, _) = gpr(instr, instr.op1_register())?;
                    self.pointer(a, *size);
                    self.op(asm::mov(*size == Size::X, VALUE, RAX));
                    self.op(asm::compare_swap(*size, VALUE, src, ADDR));
                } else {
                    // x86 writes the destination whether or not it matches.
                    self.access(a, *size, true, VALUE);
                    self.access(a, *size, false, VALUE);
                }
                (VALUE, *size == Size::X)
            }
            None => gpr(instr, instr.op0_register())?,
        };
        let src = self.source(instr, 1)?;
        if flags_live {
            self.op(asm::mov(wide, TAIL, dst));
        }
        // Flags come from `rax - dst`, at the operand width: a 32-bit
        // `cmpxchg` compares only `eax`. `subs` already leaves C inverted, and
        // the difference lands in `AUX` because `PF`/`AF` are functions of it —
        // discarding it into `ZR` and passing `rax` to `shadow_flags` gave the
        // minuend's parity and a nibble carry that belonged to `dst` alone.
        self.op(asm::add_sub(wide, true, true, AUX, RAX, dst, 0));
        if flags_live {
            // `AF` is `bit4(acc ^ dst ^ difference)`: `TAIL` holds the
            // destination (it is `shadow_flags`' scratch), and the accumulator
            // is the one operand that is neither.
            self.shadow_flags(AUX, TAIL, RAX, true, 0);
        }
        let mismatch = self.code.len();
        self.op(asm::b_cond(Cond::Ne));
        // Match: store the source, leave `rax` alone.
        if locked {
            // `casal` has stored it.
        } else if let Some((a, size)) = &memory {
            self.access(a, *size, false, src);
        } else {
            self.op(asm::mov(wide, dst, src));
        }
        let skip = self.code.len();
        self.op(asm::B);
        // Mismatch: `rax` takes the destination, and the destination stays.
        self.op(asm::mov(wide, RAX, dst));
        // The conditional branch jumps *to* the mismatch block; the `b` at the
        // end of the match path jumps past it.
        let to_mismatch = (skip + 1 - mismatch) as i64;
        let to_end = (self.code.len() - skip) as i64;
        self.code[mismatch] = asm::patch(self.code[mismatch], to_mismatch).unwrap_or_default();
        self.code[skip] = asm::patch(self.code[skip], to_end).unwrap_or_default();
        Ok(())
    }
}
