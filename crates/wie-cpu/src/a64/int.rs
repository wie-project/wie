//! Integer instructions: operands, addressing, moves and arithmetic.

use iced_x86::{Instruction, Mnemonic, OpKind, Register};

use super::asm::{self, Bitfield, Cond, Logic, Size, ZR};
use super::flags::condition;
use super::translate::{
    ADDR, AUX, Emitter, FLAGS, IMM, RSP, SEG, TAIL, TranslateError, VALUE, unsupported,
};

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
    /// An `fs:`/`gs:` prefix: the effective address is relative to the guest's
    /// segment base, which only the engine knows.
    pub(super) segment: bool,
}

pub(super) fn address(instr: &Instruction) -> Result<Address, TranslateError> {
    // The interpreter folds FS and GS onto the same base, because Windows x64
    // keeps the TEB at GS and nothing in these guests uses FS for anything
    // else.
    let segment = matches!(instr.segment_prefix(), Register::FS | Register::GS);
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
        segment,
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
        if a.segment {
            // The base is a runtime value, so it goes through `ADDR` — which the
            // exit paths only use between instructions.
            let mut parts = Vec::with_capacity(2);
            if let Some(base) = a.base {
                parts.push((base, 0));
            }
            if let Some(index) = a.index {
                parts.push(index);
            }
            asm::mov_imm(&mut self.code, ADDR, a.disp as u64);
            for (reg, shift) in parts {
                self.op(asm::add_sub(true, false, false, ADDR, ADDR, reg, shift));
            }
            self.op(asm::add_sub(true, false, false, ADDR, ADDR, SEG, 0));
            self.op(asm::mem_unscaled(size, load, rt, ADDR, 0));
            return;
        }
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
            | OpKind::Immediate16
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
            return self.narrow_compare(instr, flags_live);
        }
        if narrow && matches!(mnemonic, Mnemonic::And | Mnemonic::Or | Mnemonic::Xor) {
            return self.narrow_logic(instr, flags_live);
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
        // so `source` leaves `VALUE` alone. A discarded result still has to
        // exist for `PF`, so it lands in `AUX` rather than in the zero register.
        let rd = match (discard, flags_live) {
            (true, true) => AUX,
            (true, false) => ZR,
            (false, _) => dst,
        };
        // `PF` and `AF` are computed from the destination *before* the
        // operation, and `rd` is usually that same register.
        if flags_live {
            self.op(asm::mov(wide, TAIL, dst));
        }

        let immediate = !matches!(instr.op1_kind(), OpKind::Register | OpKind::Memory);
        let small = immediate && instr.immediate(1) < 4096;
        let arithmetic = matches!(mnemonic, Mnemonic::Add | Mnemonic::Sub | Mnemonic::Cmp);
        let sub = mnemonic != Mnemonic::Add;
        // The source operand's register, for the `AF` nibble XOR.
        let mut source = ZR;
        if arithmetic && small {
            let imm = instr.immediate(1) as u32;
            self.op(asm::add_sub_imm(wide, sub, true, rd, dst, imm));
            if flags_live {
                asm::mov_imm(&mut self.code, IMM, u64::from(imm));
                source = IMM;
            }
        } else {
            let src = self.source(instr, 1)?;
            source = src;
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
        // After the inversion: none of these touch `NZCV`.
        if flags_live {
            self.shadow_flags(rd, TAIL, source, arithmetic, 0);
        }
        if let Some((a, size)) = &memory
            && !discard
        {
            self.access(a, *size, false, VALUE);
        }
        Ok(())
    }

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
    pub(super) fn string_op(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        const RSI: u32 = 6;
        const RDI: u32 = 7;
        const RCX: u32 = 1;
        const RAX: u32 = 0;
        if instr.segment_prefix() != Register::None || !super::translate::is_string_form(instr) {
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
            self.op(asm::mem_unscaled(size, false, RAX, RDI, 0));
        } else {
            self.op(asm::mem_unscaled(size, true, VALUE, RSI, 0));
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
    pub(super) fn cmpxchg(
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
        let (dst, wide) = match &memory {
            Some((a, size)) => {
                self.access(a, *size, true, VALUE);
                (VALUE, *size == Size::X)
            }
            None => gpr(instr, instr.op0_register())?,
        };
        let src = self.source(instr, 1)?;
        if flags_live {
            self.op(asm::mov(wide, TAIL, dst));
        }
        // Flags come from `rax - dst`, at the operand width: a 32-bit
        // `cmpxchg` compares only `eax`. `subs` already leaves C inverted.
        self.op(asm::add_sub(wide, true, true, ZR, RAX, dst, 0));
        if flags_live {
            self.shadow_flags(RAX, TAIL, dst, true, 0);
        }
        let mismatch = self.code.len();
        self.op(asm::b_cond(Cond::Ne));
        // Match: store the source, leave `rax` alone.
        if let Some((a, size)) = &memory {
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

    /// `imul rd, r/m` and `imul rd, r/m, imm`.
    ///
    /// `CF`/`OF` say the product did not fit the destination width, which is a
    /// comparison of the sign-extended low half against the full product; the
    /// other four flags are architecturally undefined and left alone. The
    /// one-operand form writes `rdx:rax` and is still refused.
    pub(super) fn imul(
        &mut self,
        instr: &Instruction,
        flags_live: bool,
    ) -> Result<(), TranslateError> {
        if instr.op_count() < 2 || instr.op0_kind() != OpKind::Register {
            return Err(unsupported(instr));
        }
        let (rd, wide) = gpr(instr, instr.op0_register())?;
        // Three-operand form: `rd = op1 * imm`, and `op1` may be memory. Two
        // operand: `rd = rd * op1`.
        let (a, b) = if instr.op_count() == 2 {
            let src = self.source(instr, 1)?;
            (rd, src)
        } else {
            let src = self.source(instr, 1)?;
            asm::mov_imm(&mut self.code, IMM, instr.immediate(2));
            (src, IMM)
        };
        // The overflow test needs both operands *after* the low half has landed
        // in `rd`, and either of them can be `rd` itself.
        let (pa, pb) = if flags_live {
            let pa = if a == rd {
                self.op(asm::mov(wide, TAIL, a));
                TAIL
            } else {
                a
            };
            let pb = if b == rd {
                self.op(asm::mov(wide, AUX, b));
                AUX
            } else {
                b
            };
            (pa, pb)
        } else {
            (a, b)
        };
        self.op(asm::mul(wide, rd, pa, pb));
        if !flags_live {
            return Ok(());
        }
        if wide {
            self.op(asm::smulh(IMM, pa, pb));
            self.op(asm::bitfield(true, Bitfield::Signed, AUX, rd, 63, 63));
        } else {
            self.op(asm::smull(IMM, pa, pb));
            self.op(asm::bitfield(true, Bitfield::Signed, AUX, rd, 0, 31));
        }
        // Z is set when the sign-extended low half *is* the product.
        self.op(asm::add_sub(true, true, true, ZR, IMM, AUX, 0));
        self.op(asm::cset(AUX, Cond::Ne));
        self.op(asm::cset(IMM, Cond::Eq));
        self.op(asm::bitfield(true, Bitfield::Insert, AUX, IMM, 63, 1));
        // V from bit 0 (the overflow), C from bit 1 (its inverse, as stored).
        self.op(asm::rmif(AUX, 0, 0b0011));
        Ok(())
    }

    /// `adc`/`sbb`: the carry is part of the operand.
    ///
    /// `C` is stored inverted, so `sbc` needs nothing either side (`sbcs` takes
    /// `1 - C` as its borrow, which is x86's `CF`), while `adc` has to flip the
    /// flag in, add with carry, and flip the carry out back.
    pub(super) fn add_carry(
        &mut self,
        instr: &Instruction,
        flags_live: bool,
    ) -> Result<(), TranslateError> {
        let mnemonic = instr.mnemonic();
        let sub = mnemonic == Mnemonic::Sbb;
        let memory = if instr.op0_kind() == OpKind::Memory {
            let size = access_size(instr)?;
            if !matches!(size, Size::W | Size::X) {
                return Err(unsupported(instr));
            }
            Some((address(instr)?, size))
        } else {
            None
        };
        let (dst, wide) = match &memory {
            Some((a, size)) => {
                self.access(a, *size, true, VALUE);
                (VALUE, *size == Size::X)
            }
            None => gpr(instr, instr.op0_register())?,
        };
        let src = self.source(instr, 1)?;
        if flags_live {
            self.op(asm::mov(wide, TAIL, dst));
        }
        if !sub {
            // `adcs` wants `CF` in C, not `!CF`.
            self.op(asm::CFINV);
        }
        self.op(asm::adc(wide, sub, true, dst, dst, src));
        if !sub && flags_live {
            self.op(asm::CFINV);
        }
        if flags_live {
            self.shadow_flags(dst, TAIL, src, true, 0);
        }
        if let Some((a, size)) = &memory {
            self.access(a, *size, false, VALUE);
        }
        Ok(())
    }

    /// `inc`/`dec`/`neg`/`not`, whose flag rules differ from `add`/`sub`:
    /// `inc` and `dec` leave `CF` alone (which `adds`/`subs` clobber), `neg` is
    /// a `sub` from zero, and `not` touches no flag at all.
    pub(super) fn unary(
        &mut self,
        instr: &Instruction,
        flags_live: bool,
    ) -> Result<(), TranslateError> {
        let mnemonic = instr.mnemonic();
        let narrow = match instr.op0_kind() {
            OpKind::Memory => instr.memory_size().size() < 4,
            OpKind::Register => instr.op0_register().size() < 4,
            _ => return Err(unsupported(instr)),
        };
        if narrow {
            return self.narrow_unary(instr, flags_live);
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
        let (dst, wide) = match &memory {
            Some((a, size)) => {
                self.access(a, *size, true, VALUE);
                (VALUE, *size == Size::X)
            }
            None => gpr(instr, instr.op0_register())?,
        };
        let shadow = flags_live && mnemonic != Mnemonic::Not;
        if shadow {
            self.op(asm::mov(wide, TAIL, dst));
        }
        match mnemonic {
            Mnemonic::Not => self.op(asm::mvn(wide, dst, dst)),
            Mnemonic::Neg => {
                // x86 CF after `neg` is `src != 0`. `subs` from zero leaves
                // C = (src == 0), and C is stored inverted, so that is already
                // `!CF` — no `cfinv`, unlike `sub`.
                self.op(asm::add_sub(wide, true, true, dst, ZR, dst, 0));
            }
            _ => {
                let decrement = mnemonic == Mnemonic::Dec;
                if flags_live {
                    self.op(asm::mrs_nzcv(IMM));
                }
                self.op(asm::add_sub_imm(wide, decrement, true, dst, dst, 1));
                if flags_live {
                    // C is the one flag x86 keeps, and it is the inverted one.
                    // `rmif` rotates right by 28 so saved bit 29 lands on the
                    // mask's C bit; N, Z and V stay as the sum left them.
                    self.op(asm::rmif(IMM, 28, 0b0010));
                }
            }
        }
        if shadow {
            // `neg` is a subtraction from zero, `inc`/`dec` from one.
            let src = if mnemonic == Mnemonic::Neg {
                ZR
            } else {
                asm::mov_imm(&mut self.code, IMM, 1);
                IMM
            };
            self.shadow_flags(dst, TAIL, src, true, 0);
        }
        if let Some((a, size)) = &memory {
            self.access(a, *size, false, VALUE);
        }
        Ok(())
    }

    /// 8- and 16-bit `inc`/`dec`/`neg`/`not`.
    ///
    /// The operand is zero-extended into [`VALUE`], the operation happens in a
    /// 64-bit register, and only the low `width` bits are merged back — writing
    /// the whole register would clear the guest bits x86 keeps. The flags need
    /// their own work: `N` and `Z` come from the narrow top bit, and `OF` from
    /// the result reaching `1 << (width - 1)`, which no wide `adds` reports.
    fn narrow_unary(
        &mut self,
        instr: &Instruction,
        flags_live: bool,
    ) -> Result<(), TranslateError> {
        let mnemonic = instr.mnemonic();
        let size = match instr.op0_kind() {
            OpKind::Memory => access_size(instr)?,
            OpKind::Register if instr.op0_register().size() == 1 => Size::B,
            _ => Size::H,
        };
        let width = 8 << size as u32;
        let top = width - 1;
        let memory = instr.op0_kind() == OpKind::Memory;
        let address = memory.then(|| address(instr)).transpose()?;
        let target = match &address {
            Some(a) => {
                self.access(a, size, true, VALUE);
                VALUE
            }
            None => {
                let reg = instr.op0_register();
                if is_high_byte(reg) {
                    return Err(unsupported(instr));
                }
                let reg = reg.full_register().number() as u32;
                self.op(asm::bitfield(false, Bitfield::Unsigned, VALUE, reg, 0, top));
                reg
            }
        };
        if mnemonic == Mnemonic::Not {
            self.op(asm::mvn(false, VALUE, VALUE));
            self.op(asm::bitfield(false, Bitfield::Unsigned, VALUE, VALUE, 0, top));
            match address {
                Some(a) => self.access(&a, size, false, VALUE),
                None => self.op(asm::bitfield(true, Bitfield::Insert, target, VALUE, 0, top)),
            }
            return Ok(());
        }
        if flags_live {
            // `PF` and `AF` are read from the operand and the result, so the
            // operand is kept before the operation overwrites its copy.
            self.op(asm::bitfield(false, Bitfield::Unsigned, TAIL, VALUE, 0, top));
            // `inc`/`dec` keep `CF`; `neg` writes it, so its own subtraction has
            // to be the one saved.
            if mnemonic != Mnemonic::Neg {
                self.op(asm::mrs_nzcv(IMM));
            }
        }
        match mnemonic {
            Mnemonic::Neg => self.op(asm::add_sub(false, true, flags_live, AUX, ZR, VALUE, 0)),
            _ => {
                let decrement = mnemonic == Mnemonic::Dec;
                self.op(asm::add_sub_imm(false, decrement, flags_live, AUX, VALUE, 1));
            }
        }
        self.op(asm::bitfield(false, Bitfield::Unsigned, AUX, AUX, 0, top));
        if flags_live {
            if mnemonic == Mnemonic::Neg {
                self.op(asm::mrs_nzcv(IMM));
            }
            // `OF`: the result is the narrow minimum (`neg`, `inc`) or the
            // narrow maximum (`dec`). `cset` turns the comparison into the bit
            // `rmif` copies into `V`.
            let trigger = if mnemonic == Mnemonic::Dec {
                (1_u64 << top) - 1
            } else {
                1_u64 << top
            };
            asm::mov_imm(&mut self.code, VALUE, trigger);
            self.op(asm::add_sub(false, true, true, ZR, AUX, VALUE, 0));
            self.op(asm::cset(ADDR, Cond::Eq));
            // `N` and `Z` from the narrow result: shift its top bit to bit 31
            // and let `ands` set them.
            self.op(asm::bitfield(false, Bitfield::Unsigned, VALUE, AUX, width, top));
            self.op(asm::logic(false, Logic::Ands, ZR, VALUE, VALUE));
            self.op(asm::rmif(IMM, 28, 0b0010));
            self.op(asm::rmif(ADDR, 0, 0b0001));
            let src = if mnemonic == Mnemonic::Neg {
                ZR
            } else {
                asm::mov_imm(&mut self.code, IMM, 1);
                IMM
            };
            self.shadow_flags(AUX, TAIL, src, true, 0);
        }
        match address {
            Some(a) => self.access(&a, size, false, AUX),
            None => self.op(asm::bitfield(true, Bitfield::Insert, target, AUX, 0, top)),
        }
        Ok(())
    }

    /// `PF` and `AF` into [`FLAGS`].
    ///
    /// Bit 0 is the *odd* parity of the result's low byte — the bridge inverts
    /// it — and bit 1 is `AF`, bit 4 of `dst ^ src ^ result`, which is the x86
    /// carry (or borrow) out of the low nibble for every arithmetic form. Logic
    /// ops leave `AF` clear: x86 does not define it there and the JIT models the
    /// same thing.
    /// `base` is where the byte-sized result starts: 0 everywhere but
    /// `narrow_compare`, which shifts its operands to the top of the word.
    fn shadow_flags(&mut self, result: u32, dst: u32, src: u32, arithmetic: bool, base: u32) {
        let af = if arithmetic {
            self.op(asm::logic(true, Logic::Eor, dst, dst, src));
            self.op(asm::logic(true, Logic::Eor, dst, dst, result));
            self.op(asm::bitfield(
                true,
                Bitfield::Unsigned,
                dst,
                dst,
                base + 4,
                base + 4,
            ));
            dst
        } else {
            ZR
        };
        self.op(asm::bitfield(true, Bitfield::Insert, FLAGS, af, 63, 1));
        // Parity of the low byte: mask, then fold the bits three times. `cnt`
        // would do it in one, but scalar `cnt` is FEAT_CSSC and these cores do
        // not have it.
        self.op(asm::bitfield(
            true,
            Bitfield::Unsigned,
            dst,
            result,
            base,
            base + 7,
        ));
        self.op(asm::eor_shifted_right(dst, dst, 4));
        self.op(asm::eor_shifted_right(dst, dst, 2));
        self.op(asm::eor_shifted_right(dst, dst, 1));
        self.op(asm::bitfield(true, Bitfield::Unsigned, dst, dst, 0, 0));
        self.op(asm::bitfield(true, Bitfield::Insert, FLAGS, dst, 0, 0));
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
                        self.op(asm::bitfield(false, Bitfield::Unsigned, VALUE, rm, 0, width - 1));
                    }
                    _ => asm::mov_imm(&mut self.code, VALUE, instr.immediate(1) & ((1 << width) - 1)),
                }
                let dst = reg.full_register().number() as u32;
                self.op(asm::bitfield(true, Bitfield::Insert, dst, VALUE, 0, width - 1));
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
    pub(super) fn movsx(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let (rd, wide) = gpr(instr, instr.op0_register())?;
        let size = match instr.op1_kind() {
            OpKind::Memory => access_size(instr)?,
            _ => {
                let reg = instr.op1_register();
                if is_high_byte(reg) {
                    return Err(unsupported(instr));
                }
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
    pub(super) fn movsxd(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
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
    pub(super) fn cdqe(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        const RAX: u32 = 0;
        // The source is half the destination: 32 of 64 for `cdqe`, 16 of 32 for
        // `cwde`, and the second zero-extends the top half on the way.
        let wide = instr.mnemonic() == Mnemonic::Cdqe;
        let bits = if wide { 32 } else { 16 };
        self.op(asm::bitfield(wide, Bitfield::Signed, RAX, RAX, 0, bits - 1));
        Ok(())
    }

    /// `cld`/`std`: the direction flag, which the translator carries in the
    /// shadow flag register because `NZCV` has no room for it. Translated
    /// because a `memcpy` loop runs it once per call and each fallback is a
    /// 2.5 us round trip.
    pub(super) fn direction_flag(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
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
    pub(super) fn xchg(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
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
                let reg = match instr.op0_kind() {
                    OpKind::Register => instr.op0_register(),
                    _ => instr.op1_register(),
                };
                let (rn, _) = gpr(instr, reg)?;
                let a = address(instr)?;
                self.access(&a, size, true, VALUE);
                self.access(&a, size, false, rn);
                self.op(asm::mov(size == Size::X, rn, VALUE));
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
    /// `rol`/`ror` by an immediate, which is what compiled code uses for hash
    /// mixing and bit tricks.
    ///
    /// `CF` is the last bit rotated out — the low bit after a left rotate, the
    /// top bit after a right one — and `OF` is only defined for a count of one.
    /// Nothing else moves: x86 rotates are the only integer ops that leave
    /// `SF`, `ZF` and `PF` as they were, which the Rosetta comparison caught.
    pub(super) fn rotate(
        &mut self,
        instr: &Instruction,
        flags_live: bool,
    ) -> Result<(), TranslateError> {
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
                self.access(a, *size, true, VALUE);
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
        if !flags_live {
            return Ok(());
        }
        // x86 rotates are the one family that leaves N, Z, S and P alone: only
        // C changes, and V too for a count of one. `rmif`'s mask does exactly
        // that, so there is no `ands` here and no shadow flag update.
        let out = if left { 0 } else { width - 1 };
        self.op(asm::rmif(rd, (out + 63) % 64, 0b0010));
        self.op(asm::CFINV);
        if n == 1 {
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

    pub(super) fn shift(
        &mut self,
        instr: &Instruction,
        flags_live: bool,
    ) -> Result<(), TranslateError> {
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
        // `PF` comes from the result, and x86 leaves `AF` undefined after a
        // shift, so it is stored clear.
        self.shadow_flags(rd, TAIL, ZR, false, 0);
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
        flags_live: bool,
    ) -> Result<(), TranslateError> {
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
        let target = if memory {
            let a = address(instr)?;
            self.access(&a, size, true, VALUE);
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
        if flags_live {
            // The bit shifted out and the old top bit both come from the
            // operand before the shift.
            self.op(asm::mov(true, TAIL, VALUE));
        }
        let left = instr.mnemonic() == Mnemonic::Shl;
        match instr.mnemonic() {
            // A left shift needs the width mask back; the right shifts keep it.
            Mnemonic::Shl => {
                self.op(asm::bitfield(true, Bitfield::Unsigned, VALUE, VALUE, 64 - n, 63 - n));
                self.op(asm::bitfield(true, Bitfield::Unsigned, VALUE, VALUE, 0, width - 1));
            }
            Mnemonic::Shr => self.op(asm::bitfield(true, Bitfield::Unsigned, VALUE, VALUE, n, 63)),
            // `sar` has to see the operand's sign, which the zero-extended copy
            // does not carry.
            _ => {
                self.op(asm::bitfield(true, Bitfield::Signed, VALUE, VALUE, 0, width - 1));
                self.op(asm::bitfield(true, Bitfield::Signed, VALUE, VALUE, n, 63));
            }
        }
        if flags_live {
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
            // CF is the last bit shifted out, stored inverted as usual.
            let out = if left { width - n } else { n - 1 };
            self.op(asm::rmif(TAIL, (out + 63) % 64, 0b0010));
            self.op(asm::CFINV);
            // OF is defined for a count of one: the top bit changed for `shl`,
            // the old top bit for `shr`, and zero for `sar`.
            if n == 1 {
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
        if memory {
            let a = address(instr)?;
            self.access(&a, size, false, VALUE);
        } else {
            self.op(asm::bitfield(true, Bitfield::Insert, target, VALUE, 0, width - 1));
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

    /// 8- and 16-bit `and`, `or` and `xor`.
    ///
    /// The guest's register holds the full 64 bits, so a narrow write has to
    /// merge: the operand is zero-extended with `ubfx`, the result goes back
    /// with `bfi`. Flags come from the zero-extended result, which is the narrow
    /// operation's answer — `ands` then clears Z, N, C and V exactly as x86
    /// wants, apart from the carry, which is stored inverted.
    fn narrow_logic(
        &mut self,
        instr: &Instruction,
        flags_live: bool,
    ) -> Result<(), TranslateError> {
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
        let target = if memory {
            let a = address(instr)?;
            self.access(&a, size, true, VALUE);
            0
        } else {
            let reg = instr.op0_register();
            if is_high_byte(reg) {
                return Err(unsupported(instr));
            }
            let reg = reg.full_register().number() as u32;
            self.op(asm::bitfield(false, Bitfield::Unsigned, VALUE, reg, 0, width - 1));
            reg
        };
        if flags_live {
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
                self.op(asm::bitfield(false, Bitfield::Unsigned, IMM, reg, 0, width - 1));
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
        if flags_live {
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
            self.op(asm::CFINV);
            self.shadow_flags(VALUE, TAIL, ZR, false, 0);
        }
        if memory {
            let a = address(instr)?;
            self.access(&a, size, false, VALUE);
        } else {
            self.op(asm::bitfield(true, Bitfield::Insert, target, VALUE, 0, width - 1));
        }
        Ok(())
    }

    /// 8- and 16-bit `cmp` and `test`: compare in the top bits of a W register,
    /// which gives the narrow operation's N, Z, C and V.
    pub(super) fn narrow_compare(
        &mut self,
        instr: &Instruction,
        flags_live: bool,
    ) -> Result<(), TranslateError> {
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
        // The operands sit at the top of the word, so the result has to live
        // somewhere `PF` can read it from.
        let rd = if flags_live { AUX } else { ZR };
        let arithmetic = instr.mnemonic() == Mnemonic::Cmp;
        if arithmetic {
            self.op(asm::add_sub(false, true, true, rd, VALUE, IMM, 0));
        } else {
            self.op(asm::logic(false, Logic::Ands, rd, VALUE, IMM));
            self.op(asm::CFINV);
        }
        if flags_live {
            // `AF` needs the minuend before the subtraction overwrites nothing:
            // `VALUE` still holds it, so this is the copy, not a move of the
            // result.
            self.op(asm::mov(false, TAIL, VALUE));
            self.shadow_flags(rd, TAIL, IMM, arithmetic, up);
        }
        Ok(())
    }
}
