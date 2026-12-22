//! String instructions and `cmpxchg`: the two multi-step memory sequences.

use iced_x86::{Instruction, Mnemonic, OpKind, Register};

use super::super::asm::{self, Bitfield, Cond, Size, ZR};
use super::super::flags::LiveFlags;
use super::super::translate::{
    ADDR, AUX, Emitter, FLAGS, IMM, TAIL, TranslateError, VALUE, unsupported,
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
        // `[rsi]`/`[rdi]` are fixed, so an explicit-operand form is a different
        // instruction. The prefixed ones go one element at a time, in
        // `string_general`.
        if instr.segment_prefix() != Register::None
            || instr.has_repne_prefix()
            || instr.op0_kind() != OpKind::MemoryESRDI
        {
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
        let repeats = instr.has_rep_prefix();
        if repeats && !crate::a64::translate::guard_enabled() {
            // Fast 16-byte NEON path for `DF == 0` (the common forward case).
            // Never touches `NZCV` and leaves `v0..v15` untouched (`v16` is scratch).
            let elem_shift = size as u32;
            let chunk_shift = 4 - elem_shift; // log2(elements per 16 bytes)
            let df_set = self.code.len();
            self.op(asm::tbnz(FLAGS, 2));
            let mut overlap_skip = None;
            if !store_only {
                // If `0 <= RDI - RSI < 16` (unsigned), forward 16-byte chunks
                // would overwrite unread source bytes; fall back to scalar.
                self.op(asm::add_sub(true, true, false, AUX, RDI, RSI, 0));
                self.op(asm::bitfield(true, Bitfield::Unsigned, TAIL, AUX, 4, 63));
                overlap_skip = Some(self.code.len());
                self.op(asm::cbz(TAIL));
            }
            // `AUX = RCX >> chunk_shift` (number of 16-byte chunks).
            self.op(asm::bitfield(
                true,
                Bitfield::Unsigned,
                AUX,
                RCX,
                chunk_shift,
                63,
            ));
            let no_chunks = self.code.len();
            self.op(asm::cbz(AUX));
            if store_only {
                self.op(asm::dup_general(16, RAX, elem_shift));
            }
            let vec_loop = self.code.len();
            if store_only {
                self.op(asm::vector_mem_post(false, 16, RDI, 16));
            } else {
                // Do not advance `RSI` before the store commits: if the store
                // faults, `RSI`, `RDI` and `RCX` must still hold their pre-step
                // values.
                self.op(asm::vector_mem(true, true, 16, RSI, 0));
                self.op(asm::vector_mem_post(false, 16, RDI, 16));
                self.op(asm::add_sub_imm(true, false, false, RSI, RSI, 16));
            }
            self.op(asm::add_sub_imm(
                true,
                true,
                false,
                RCX,
                RCX,
                1 << chunk_shift,
            ));
            self.op(asm::add_sub_imm(true, true, false, AUX, AUX, 1));
            let vec_back = self.code.len();
            self.op(asm::cbnz(AUX));
            self.code[vec_back] =
                asm::patch(self.code[vec_back], vec_loop as i64 - vec_back as i64)
                    .ok_or_else(|| unsupported(instr))?;
            // Scalar tail with `DF == 0` using post-index addressing.
            let tail_entry = self.code.len();
            self.code[no_chunks] =
                asm::patch(self.code[no_chunks], tail_entry as i64 - no_chunks as i64)
                    .ok_or_else(|| unsupported(instr))?;
            let tail_done = self.code.len();
            self.op(asm::cbz(RCX));
            let step = 1_i32 << elem_shift;
            let tail_body = self.code.len();
            if store_only {
                self.op(asm::mem_post(size, false, RAX, RDI, step));
            } else {
                self.op(asm::mem_unscaled(size, true, VALUE, RSI, 0));
                self.op(asm::mem_post(size, false, VALUE, RDI, step));
                self.op(asm::add_sub_imm(true, false, false, RSI, RSI, step as u32));
            }
            self.op(asm::add_sub_imm(true, true, false, RCX, RCX, 1));
            let tail_back = self.code.len();
            self.op(asm::cbnz(RCX));
            self.code[tail_back] =
                asm::patch(self.code[tail_back], tail_body as i64 - tail_back as i64)
                    .ok_or_else(|| unsupported(instr))?;
            let fast_done = self.code.len();
            self.op(asm::B);

            // Slow scalar path (`DF == 1` or overlapping forward `rep movs`).
            let slow = self.code.len();
            self.code[df_set] = asm::patch(self.code[df_set], slow as i64 - df_set as i64)
                .ok_or_else(|| unsupported(instr))?;
            if let Some(ov) = overlap_skip {
                self.code[ov] = asm::patch(self.code[ov], slow as i64 - ov as i64)
                    .ok_or_else(|| unsupported(instr))?;
            }
            // `TAIL` = +size, or -size when `DF` is set: 1 - 2*DF, times the width.
            self.op(asm::bitfield(true, Bitfield::Unsigned, AUX, FLAGS, 2, 2));
            self.op(asm::add_sub(true, false, false, AUX, AUX, AUX, 0));
            self.op(asm::add_sub(true, true, false, AUX, ZR, AUX, 0));
            self.op(asm::add_sub_imm(true, false, false, AUX, AUX, 1));
            asm::mov_imm(&mut self.code, TAIL, 1 << elem_shift);
            self.op(asm::mul(true, TAIL, TAIL, AUX));
            let slow_entry = self.code.len();
            self.op(asm::cbz(RCX));
            let slow_body = self.code.len();
            if store_only {
                self.op(asm::mem_unscaled(size, false, RAX, RDI, 0));
            } else {
                self.op(asm::mem_unscaled(size, true, VALUE, RSI, 0));
                self.op(asm::mem_unscaled(size, false, VALUE, RDI, 0));
                self.op(asm::add_sub(true, false, false, RSI, RSI, TAIL, 0));
            }
            self.op(asm::add_sub(true, false, false, RDI, RDI, TAIL, 0));
            self.op(asm::add_sub_imm(true, true, false, RCX, RCX, 1));
            let slow_back = self.code.len();
            self.op(asm::cbnz(RCX));
            let end = self.code.len();
            for (site, target) in [
                (tail_done, end),
                (fast_done, end),
                (slow_entry, end),
                (slow_back, slow_body),
            ] {
                self.code[site] = asm::patch(self.code[site], target as i64 - site as i64)
                    .ok_or_else(|| unsupported(instr))?;
            }
            return Ok(());
        }

        // `TAIL` = +size, or -size when `DF` is set: 1 - 2*DF, times the width.
        self.op(asm::bitfield(true, Bitfield::Unsigned, AUX, FLAGS, 2, 2));
        self.op(asm::add_sub(true, false, false, AUX, AUX, AUX, 0));
        self.op(asm::add_sub(true, true, false, AUX, ZR, AUX, 0));
        self.op(asm::add_sub_imm(true, false, false, AUX, AUX, 1));
        asm::mov_imm(&mut self.code, TAIL, 1 << size as u32);
        self.op(asm::mul(true, TAIL, TAIL, AUX));

        // `rep` with a zero count does nothing at all.
        let entry = self.code.len();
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
        flags_live: LiveFlags,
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
        let shadow_live = flags_live.any() && self.shadow_live();
        if shadow_live {
            self.op(asm::mov(wide, TAIL, dst));
        }
        // Flags come from `rax - dst`, at the operand width: a 32-bit
        // `cmpxchg` compares only `eax`. `subs` already leaves C inverted, and
        // the difference lands in `AUX` because `PF`/`AF` are functions of it —
        // discarding it into `ZR` and passing `rax` to `shadow_flags` gave the
        // minuend's parity and a nibble carry that belonged to `dst` alone.
        let diff_rd = if shadow_live { AUX } else { ZR };
        self.op(asm::add_sub(wide, true, true, diff_rd, RAX, dst, 0));
        if shadow_live {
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

    /// `cmpxchg16b m128`: one `caspal`, locked or not (atomic is a valid
    /// refinement of the unlocked form).
    ///
    /// `caspal` wants each pair in an even and the following register, which
    /// `rdx:rax` (x2:x0) and `rcx:rbx` (x1:x3) are not, so both go through
    /// scratch pairs: the expected value in `ADDR:VALUE` (x16:x17), the new
    /// one in `TAIL:IMM` (x18:x19), with the address moved to `AUX`. The pair
    /// comes back holding the old operand, which is what `rdx:rax` ends with
    /// either way: on a match it equals what they already held.
    ///
    /// Only `ZF` changes. `cmp`/`ccmp` set all four NZCV flags, so when any
    /// other one is live the saved N, C and V are put back with `rmif` — C
    /// verbatim, so its inverted storage is kept as it was.
    pub(in crate::a64) fn cmpxchg16b(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        const RAX: u32 = 0;
        const RCX: u32 = 1;
        const RDX: u32 = 2;
        const RBX: u32 = 3;
        if instr.op0_kind() != OpKind::Memory {
            return Err(unsupported(instr));
        }
        let a = address(instr)?;
        self.pointer(&a, Size::X);
        self.op(asm::mov(true, AUX, ADDR));
        self.op(asm::mov(true, ADDR, RAX));
        self.op(asm::mov(true, VALUE, RDX));
        self.op(asm::mov(true, TAIL, RBX));
        self.op(asm::mov(true, IMM, RCX));
        self.op(asm::compare_swap_pair(ADDR, TAIL, AUX));
        let keep_others = !flags_live.zf_only();
        if flags_live.zf() {
            if keep_others {
                self.op(asm::mrs_nzcv(AUX));
            }
            // Z = (lo == rax) && (hi == rdx); `ccmp` clears it when the low
            // halves already differ.
            self.op(asm::add_sub(true, true, true, ZR, ADDR, RAX, 0));
            self.op(asm::ccmp(VALUE, RDX, 0, Cond::Eq));
            if keep_others {
                // N, C, V back from the saved word; Z stays as computed.
                self.op(asm::rmif(AUX, 28, 0b1011));
            }
        }
        self.op(asm::mov(true, RAX, ADDR));
        self.op(asm::mov(true, RDX, VALUE));
        Ok(())
    }

    /// `cmpxchg8b m64`: `edx:eax` against the operand, `ecx:ebx` into it. One
    /// `casal`, locked or not, as [`Self::cmpxchg16b`].
    ///
    /// On a match `rax` and `rdx` keep all 64 bits; on a mismatch each takes
    /// its half of the operand, zero-extended. Only `ZF` changes.
    pub(in crate::a64) fn cmpxchg8b(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        const RAX: u32 = 0;
        const RCX: u32 = 1;
        const RDX: u32 = 2;
        const RBX: u32 = 3;
        if instr.op0_kind() != OpKind::Memory {
            return Err(unsupported(instr));
        }
        self.pointer(&address(instr)?, Size::X);
        for (pair, low, high) in [(IMM, RAX, RDX), (TAIL, RBX, RCX)] {
            self.op(asm::mov(false, pair, low));
            self.op(asm::bitfield(true, Bitfield::Insert, pair, high, 32, 31));
        }
        self.op(asm::mov(true, VALUE, IMM));
        self.op(asm::compare_swap(Size::X, VALUE, TAIL, ADDR));
        let keep_others = flags_live.any() && !flags_live.zf_only();
        if keep_others {
            self.op(asm::mrs_nzcv(ADDR));
        }
        self.op(asm::add_sub(true, true, true, ZR, VALUE, IMM, 0));
        self.op(asm::mov(false, TAIL, VALUE));
        self.op(asm::bitfield(true, Bitfield::Unsigned, AUX, VALUE, 32, 63));
        self.op(asm::csel(true, RAX, RAX, TAIL, Cond::Eq));
        self.op(asm::csel(true, RDX, RDX, AUX, Cond::Eq));
        if keep_others {
            self.op(asm::rmif(ADDR, 28, 0b1011));
        }
        Ok(())
    }
}
