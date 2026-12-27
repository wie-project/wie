//! The arithmetic core: ALU forms, `imul`/`mul`/`div`, unary groups and the
//! flag shadowing they produce.

use iced_x86::{Instruction, Mnemonic, OpKind};

use super::super::asm::{self, Bitfield, Cond, Logic, Size, ZR};
use super::super::flags::LiveFlags;
use super::super::translate::{
    ADDR, AUX, Emitter, IMM, PRES, PTMP, TAIL, TranslateError, VALUE, unsupported,
};
use super::{access_size, address, gpr, is_high_byte};
use crate::a64::divide_error;

impl Emitter {
    /// `add`, `sub`, `cmp`, `and`, `or`, `xor`, `test` at 32 or 64 bits.
    pub(in crate::a64) fn alu(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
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
        if narrow && matches!(mnemonic, Mnemonic::Add | Mnemonic::Sub) {
            return self.narrow_alu(instr, flags_live);
        }
        let discard = matches!(mnemonic, Mnemonic::Cmp | Mnemonic::Test);
        let set_flags = flags_live.any();
        let shadow_live = set_flags && self.shadow_live();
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
        let mut stored = false;
        let (dst, wide) = match &memory {
            Some((a, size)) => {
                if discard {
                    self.access(a, *size, true, VALUE);
                } else {
                    stored = self.load_for_update(instr, a, *size, set_flags)?;
                }
                (VALUE, *size == Size::X)
            }
            None => gpr(instr, instr.op0_register())?,
        };
        let immediate = !matches!(instr.op1_kind(), OpKind::Register | OpKind::Memory);
        let imm_val = if immediate { instr.immediate(1) } else { 0 };
        let small = immediate && imm_val < 4096;
        let neg_imm = if immediate {
            0_u64.wrapping_sub(imm_val) & if wide { u64::MAX } else { 0xffff_ffff }
        } else {
            0
        };
        let small_neg = immediate
            && !small
            && (1..4096).contains(&neg_imm)
            && !shadow_live
            && (mnemonic == Mnemonic::Cmp || !flags_live.cf());
        let arithmetic = matches!(mnemonic, Mnemonic::Add | Mnemonic::Sub | Mnemonic::Cmp);
        // With a memory destination the source is a register or an immediate,
        // so `source` leaves `VALUE` alone. A discarded result only needs to
        // exist when `PF`/`AF` are live, so otherwise it goes to `ZR`. Not when
        // the immediate folds into an `add`/`sub`: register 31 is `SP` in those
        // forms, not `ZR`, and `sp` is the shadow return stack — a discarded
        // `cmp` against a constant would overwrite it and every later `ret`
        // would return through garbage.
        let rd = match (discard, shadow_live || (arithmetic && (small || small_neg))) {
            (true, true) => AUX,
            (true, false) => ZR,
            (false, _) => dst,
        };
        // `PF` and `AF` are computed from the destination *before* the
        // operation, and `rd` is usually that same register.
        if shadow_live {
            self.op(asm::mov(wide, TAIL, dst));
        }

        let sub = mnemonic != Mnemonic::Add;
        // The source operand's register, for the `AF` nibble XOR.
        let mut source = ZR;
        if arithmetic && small {
            let imm = imm_val as u32;
            self.op(asm::add_sub_imm(wide, sub, set_flags, rd, dst, imm));
            if shadow_live {
                asm::mov_imm(&mut self.code, IMM, u64::from(imm));
                source = IMM;
            }
        } else if arithmetic && small_neg {
            // `cmp r, -k` == `cmn r, #k` (exact N, Z, !C, V for k in 1..4096);
            // `add/sub r, -k` flips add/sub when CF and shadow flags are dead.
            let imm = neg_imm as u32;
            self.op(asm::add_sub_imm(wide, !sub, set_flags, rd, dst, imm));
        } else if !arithmetic
            && immediate
            && let Some(encoded) = match mnemonic {
                Mnemonic::And | Mnemonic::Test => {
                    let op = if set_flags { Logic::Ands } else { Logic::And };
                    asm::logic_imm(wide, op, rd, dst, imm_val)
                }
                Mnemonic::Or => asm::logic_imm(wide, Logic::Orr, rd, dst, imm_val),
                _ => asm::logic_imm(wide, Logic::Eor, rd, dst, imm_val),
            }
        {
            self.op(encoded);
            if matches!(mnemonic, Mnemonic::Or | Mnemonic::Xor) && set_flags {
                self.op(asm::logic(wide, Logic::Ands, ZR, rd, rd));
            }
        } else {
            let src = self.source(instr, 1)?;
            source = src;
            match mnemonic {
                Mnemonic::Add | Mnemonic::Sub | Mnemonic::Cmp => {
                    self.op(asm::add_sub(wide, sub, set_flags, rd, dst, src, 0));
                }
                Mnemonic::And | Mnemonic::Test => {
                    let op = if set_flags { Logic::Ands } else { Logic::And };
                    self.op(asm::logic(wide, op, rd, dst, src));
                }
                _ => {
                    let op = if mnemonic == Mnemonic::Or {
                        Logic::Orr
                    } else {
                        Logic::Eor
                    };
                    self.op(asm::logic(wide, op, rd, dst, src));
                    // Neither has a flag-setting form: test the result.
                    if set_flags {
                        self.op(asm::logic(wide, Logic::Ands, ZR, rd, rd));
                    }
                }
            }
        }
        // `subs` already leaves !CF. `adds` leaves CF and `ands` leaves C = 0
        // (x86 CF = 0), so both need the inversion — only when CF is live.
        if flags_live.cf() && !matches!(mnemonic, Mnemonic::Sub | Mnemonic::Cmp) {
            self.op(asm::CFINV);
        }
        // After the inversion: none of these touch `NZCV`.
        if shadow_live {
            self.shadow_flags(rd, TAIL, source, arithmetic, 0);
        }
        if let Some((a, size)) = &memory
            && !discard
            && !stored
        {
            self.access(a, *size, false, VALUE);
        }
        Ok(())
    }

    /// `imul rd, r/m` and `imul rd, r/m, imm`.
    ///
    /// `CF`/`OF` say the product did not fit the destination width, which is a
    /// comparison of the sign-extended low half against the full product; the
    /// other four flags are architecturally undefined and left alone. The
    /// one-operand form writes `rdx:rax` and is still refused.
    pub(in crate::a64) fn imul(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        let need_flags = flags_live.cf_or_of();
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
        let (pa, pb) = if need_flags {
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
        if !need_flags {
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

    /// `imul r/m`: the signed product into `rdx:rax`. The one-operand form the
    /// two- and three-operand [`Self::imul`] does not take.
    pub(in crate::a64) fn imul_wide(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        const RAX: u32 = 0;
        const RDX: u32 = 2;
        if instr.op_count() != 1 {
            return Err(unsupported(instr));
        }
        let size = match instr.op0_kind() {
            // The narrow memory forms are `a64::general`'s.
            OpKind::Memory => match access_size(instr)? {
                size @ (Size::W | Size::X) => size,
                _ => return Err(unsupported(instr)),
            },
            _ => match instr.op0_register().size() {
                4 => Size::W,
                8 => Size::X,
                _ => return Err(unsupported(instr)),
            },
        };
        let src = match instr.op0_kind() {
            OpKind::Memory => {
                self.access(&address(instr)?, size, true, VALUE);
                VALUE
            }
            _ => instr.op0_register().full_register().number() as u32,
        };
        // The full product stays in `IMM` for the flag test: `CF`/`OF` say the
        // sign extension of the low half is *not* the whole product.
        if size == Size::X {
            self.op(asm::smulh(IMM, RAX, src));
            self.op(asm::mul(true, RAX, RAX, src));
            self.op(asm::mov(true, RDX, IMM));
        } else {
            self.op(asm::smull(IMM, RAX, src));
            self.op(asm::mov(false, RAX, IMM));
            self.op(asm::bitfield(true, Bitfield::Unsigned, RDX, IMM, 32, 63));
        }
        if !flags_live.cf_or_of() {
            return Ok(());
        }
        if size == Size::X {
            // The high half against the sign of the low one.
            self.op(asm::bitfield(true, Bitfield::Signed, AUX, RAX, 63, 63));
            self.op(asm::add_sub(true, true, true, ZR, RDX, AUX, 0));
        } else {
            // The 64-bit product against `sxtw` of its own low 32 bits.
            self.op(asm::bitfield(true, Bitfield::Signed, AUX, RAX, 0, 31));
            self.op(asm::add_sub(true, true, true, ZR, IMM, AUX, 0));
        }
        self.op(asm::cset(AUX, Cond::Ne));
        self.op(asm::cset(IMM, Cond::Eq));
        self.op(asm::bitfield(true, Bitfield::Insert, AUX, IMM, 63, 1));
        self.op(asm::rmif(AUX, 0, 0b0011));
        Ok(())
    }

    /// `mul r/m`: the unsigned product into `rdx:rax`.
    ///
    /// `rdx` is the high half, so `CF`/`OF` are "the product did not fit" —
    /// `rdx != 0` after the write. The other four flags are architecturally
    /// undefined and left alone, as in [`Self::imul`]. The one source register
    /// can be `rax` or `rdx`, so both products are formed before either
    /// destination is written.
    pub(in crate::a64) fn mul_wide(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        const RAX: u32 = 0;
        const RDX: u32 = 2;
        if instr.op_count() != 1 {
            return Err(unsupported(instr));
        }
        let size = match instr.op0_kind() {
            // The narrow memory forms are `a64::general`'s.
            OpKind::Memory => match access_size(instr)? {
                size @ (Size::W | Size::X) => size,
                _ => return Err(unsupported(instr)),
            },
            _ => match instr.op0_register().size() {
                4 => Size::W,
                8 => Size::X,
                _ => return Err(unsupported(instr)),
            },
        };
        let src = match instr.op0_kind() {
            OpKind::Memory => {
                self.access(&address(instr)?, size, true, VALUE);
                VALUE
            }
            _ => instr.op0_register().full_register().number() as u32,
        };
        if size == Size::X {
            self.op(asm::umulh(AUX, RAX, src));
            self.op(asm::mul(true, RAX, RAX, src));
            self.op(asm::mov(true, RDX, AUX));
        } else {
            // One 64-bit product of the two 32-bit operands: the low half is
            // `rax` (zero-extended, as a 32-bit destination writes it) and the
            // high half is `rdx`.
            self.op(asm::umull(AUX, RAX, src));
            self.op(asm::mov(false, RAX, AUX));
            self.op(asm::bitfield(true, Bitfield::Unsigned, RDX, AUX, 32, 63));
        }
        if !flags_live.cf_or_of() {
            return Ok(());
        }
        // `CF`/`OF` are "the high half is not zero", and `C` is stored inverted.
        self.op(asm::add_sub(true, true, true, ZR, RDX, ZR, 0));
        self.op(asm::cset(AUX, Cond::Ne));
        self.op(asm::cset(IMM, Cond::Eq));
        self.op(asm::bitfield(true, Bitfield::Insert, AUX, IMM, 63, 1));
        self.op(asm::rmif(AUX, 0, 0b0011));
        Ok(())
    }

    /// `div`/`idiv` at 32 bits.
    ///
    /// The dividend is `rdx:rax` and x86 raises `#DE` twice where AArch64
    /// divides quietly: a zero divisor, and a quotient that does not fit the
    /// destination. Both are checked here and leave through an exit stub, so
    /// the guest sees what iced reports (`DivideByZero`, or the overflow
    /// message). The 8- and 16-bit forms are rare enough to stay on the
    /// fallback, and the 64-bit form would need a 128-by-64 division the CPU
    /// does not have.
    ///
    /// Flags: x86 leaves them undefined, and nothing here writes `NZCV`.
    pub(in crate::a64) fn divide(
        &mut self,
        instr: &Instruction,
        signed: bool,
    ) -> Result<(), TranslateError> {
        const RAX: u32 = 0;
        const RDX: u32 = 2;
        // The 32-bit forms; the others are `a64::general`'s.
        let operand = match instr.op0_kind() {
            OpKind::Memory => instr.memory_size().size(),
            OpKind::Register => instr.op0_register().size(),
            _ => 0,
        };
        if instr.op_count() != 1 || operand != 4 {
            return Err(unsupported(instr));
        }
        let size = Size::W;
        // The divisor, on its own: a guest register operand must not be
        // clobbered, and the 32-bit value is what the division uses.
        let divisor = match instr.op0_kind() {
            OpKind::Memory => {
                self.access(&address(instr)?, size, true, VALUE);
                VALUE
            }
            _ => instr.op0_register().full_register().number() as u32,
        };
        if signed {
            // `sxtw` into `IMM`, so the division sees a signed 64-bit divisor.
            self.op(asm::bitfield(true, Bitfield::Signed, IMM, divisor, 0, 31));
        } else {
            self.op(asm::mov(false, IMM, divisor));
        }
        let zero = self.code.len();
        self.op(asm::cbz(IMM));
        if !signed {
            // The unsigned 32-bit form never needs the dividend assembled: x86
            // faults exactly when `edx >= divisor`, which is one compare on the
            // 32-bit halves, and a 32-bit `udiv`/`msub` then work on `eax` and
            // write `rdx` directly. Signed has to use the wide path, because
            // its overflow condition is not a compare on the halves.
            self.op(asm::add_sub(false, true, true, ZR, RDX, IMM, 0));
            let overflow = self.code.len();
            self.op(asm::b_cond(Cond::Hs));
            self.op(asm::udiv(false, AUX, RAX, IMM));
            // The 32-bit form: `div r32` reads `eax` alone, so rax's upper half
            // must not reach the remainder.
            self.op(asm::msub(false, RDX, AUX, IMM, RAX));
            self.op(asm::mov(false, RAX, AUX));
            self.exits.push((overflow, (divide_error(2), self.ip)));
            self.exits.push((zero, (divide_error(1), self.ip)));
            return Ok(());
        }
        // `TAIL` = `rdx:rax` as the 64-bit dividend (`bfi` drops the high half of
        // `rdx`, which is what x86 reads), `AUX` = the quotient.
        self.op(asm::mov(false, TAIL, RAX));
        self.op(asm::bitfield(true, Bitfield::Insert, TAIL, RDX, 32, 31));
        self.op(asm::sdiv(true, AUX, TAIL, IMM));
        // The quotient has to fit 32 bits: sign-extending its low half must give
        // it back, which also rejects `INT64_MIN / -1`. One `cmp` with an
        // extended register does both halves of that test.
        self.op(asm::add_sub_extended(
            true,
            true,
            true,
            ZR,
            AUX,
            AUX,
            asm::Extend::Sxtw,
        ));
        let overflow = self.code.len();
        self.op(asm::b_cond(Cond::Ne));
        // The remainder goes straight to `rdx`: `TAIL` still holds the dividend
        // the `msub` reads.
        self.op(asm::msub(true, RDX, AUX, IMM, TAIL));
        self.exits.push((overflow, (divide_error(3), self.ip)));
        self.op(asm::mov(false, RAX, AUX));
        self.exits.push((zero, (divide_error(1), self.ip)));
        Ok(())
    }

    /// `adc`/`sbb`: the carry is part of the operand.
    ///
    /// `C` is stored inverted, so `sbc` needs nothing either side (`sbcs` takes
    /// `1 - C` as its borrow, which is x86's `CF`), while `adc` has to flip the
    /// flag in, add with carry, and flip the carry out back.
    pub(in crate::a64) fn add_carry(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        let mnemonic = instr.mnemonic();
        let sub = mnemonic == Mnemonic::Sbb;
        let set_flags = flags_live.any();
        let shadow_live = set_flags && self.shadow_live();
        let memory = if instr.op0_kind() == OpKind::Memory {
            let size = access_size(instr)?;
            if !matches!(size, Size::W | Size::X) {
                return Err(unsupported(instr));
            }
            Some((address(instr)?, size))
        } else {
            None
        };
        let mut stored = false;
        let (dst, wide) = match &memory {
            Some((a, size)) => {
                stored = self.load_for_update(instr, a, *size, !sub || set_flags)?;
                (VALUE, *size == Size::X)
            }
            None => gpr(instr, instr.op0_register())?,
        };
        let src = self.source(instr, 1)?;
        if shadow_live {
            self.op(asm::mov(wide, TAIL, dst));
        }
        if !sub {
            // `adcs` wants `CF` in C, not `!CF`.
            self.op(asm::CFINV);
        }
        self.op(asm::adc(wide, sub, set_flags, dst, dst, src));
        if !sub && flags_live.cf() {
            self.op(asm::CFINV);
        }
        if shadow_live {
            self.shadow_flags(dst, TAIL, src, true, 0);
        }
        if let Some((a, size)) = &memory
            && !stored
        {
            self.access(a, *size, false, VALUE);
        }
        Ok(())
    }

    /// `inc`/`dec`/`neg`/`not`, whose flag rules differ from `add`/`sub`:
    /// `inc` and `dec` leave `CF` alone (which `adds`/`subs` clobber), `neg` is
    /// a `sub` from zero, and `not` touches no flag at all.
    pub(in crate::a64) fn unary(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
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
        let set_flags = flags_live.any() && mnemonic != Mnemonic::Not;
        let shadow = set_flags && self.shadow_live();
        let memory = if instr.op0_kind() == OpKind::Memory {
            let size = access_size(instr)?;
            if !matches!(size, Size::W | Size::X) {
                return Err(unsupported(instr));
            }
            Some((address(instr)?, size))
        } else {
            None
        };
        let mut stored = false;
        let (dst, wide) = match &memory {
            Some((a, size)) => {
                stored = self.load_for_update(instr, a, *size, set_flags)?;
                (VALUE, *size == Size::X)
            }
            None => gpr(instr, instr.op0_register())?,
        };
        if shadow {
            self.op(asm::mov(wide, TAIL, dst));
        }
        match mnemonic {
            Mnemonic::Not => self.op(asm::mvn(wide, dst, dst)),
            Mnemonic::Neg => {
                // x86 CF after `neg` is `src != 0`. `subs` from zero leaves
                // C = (src == 0), and C is stored inverted, so that is already
                // `!CF` — no `cfinv`, unlike `sub`.
                self.op(asm::add_sub(wide, true, set_flags, dst, ZR, dst, 0));
            }
            _ => {
                let decrement = mnemonic == Mnemonic::Dec;
                if flags_live.cf() {
                    self.op(asm::mrs_nzcv(IMM));
                }
                self.op(asm::add_sub_imm(wide, decrement, set_flags, dst, dst, 1));
                if flags_live.cf() {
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
        if let Some((a, size)) = &memory
            && !stored
        {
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
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        let mnemonic = instr.mnemonic();
        let set_flags = flags_live.any() && mnemonic != Mnemonic::Not;
        let shadow_live = set_flags && self.shadow_live();
        let size = match instr.op0_kind() {
            OpKind::Memory => access_size(instr)?,
            OpKind::Register if instr.op0_register().size() == 1 => Size::B,
            _ => Size::H,
        };
        let width = 8 << size as u32;
        let top = width - 1;
        let memory = instr.op0_kind() == OpKind::Memory;
        let address = memory.then(|| address(instr)).transpose()?;
        let mut stored = false;
        let target = match &address {
            Some(a) => {
                stored = self.load_for_update(instr, a, size, set_flags)?;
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
            self.op(asm::bitfield(
                false,
                Bitfield::Unsigned,
                VALUE,
                VALUE,
                0,
                top,
            ));
            match address {
                Some(_) if stored => {}
                Some(a) => self.access(&a, size, false, VALUE),
                None => self.op(asm::bitfield(true, Bitfield::Insert, target, VALUE, 0, top)),
            }
            return Ok(());
        }
        if shadow_live {
            // `PF` and `AF` are read from the operand and the result, so the
            // operand is kept before the operation overwrites its copy.
            self.op(asm::bitfield(
                false,
                Bitfield::Unsigned,
                TAIL,
                VALUE,
                0,
                top,
            ));
        }
        // `inc`/`dec` keep `CF`; `neg` writes it, so its own subtraction has
        // to be the one saved.
        if flags_live.cf() && mnemonic != Mnemonic::Neg {
            self.op(asm::mrs_nzcv(IMM));
        }
        match mnemonic {
            Mnemonic::Neg => self.op(asm::add_sub(false, true, set_flags, AUX, ZR, VALUE, 0)),
            _ => {
                let decrement = mnemonic == Mnemonic::Dec;
                self.op(asm::add_sub_imm(false, decrement, set_flags, AUX, VALUE, 1));
            }
        }
        self.op(asm::bitfield(false, Bitfield::Unsigned, AUX, AUX, 0, top));
        if set_flags {
            if flags_live.cf() && mnemonic == Mnemonic::Neg {
                self.op(asm::mrs_nzcv(IMM));
            }
            if flags_live.of() {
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
            }
            // `N` and `Z` from the narrow result: shift its top bit to bit 31
            // and let `ands` set them.
            self.op(asm::bitfield(
                false,
                Bitfield::Unsigned,
                VALUE,
                AUX,
                width,
                top,
            ));
            self.op(asm::logic(false, Logic::Ands, ZR, VALUE, VALUE));
            if flags_live.cf() {
                self.op(asm::rmif(IMM, 28, 0b0010));
            }
            if flags_live.of() {
                self.op(asm::rmif(ADDR, 0, 0b0001));
            }
            if shadow_live {
                let src = if mnemonic == Mnemonic::Neg {
                    ZR
                } else {
                    asm::mov_imm(&mut self.code, IMM, 1);
                    IMM
                };
                self.shadow_flags(AUX, TAIL, src, true, 0);
            }
        }
        match address {
            Some(_) if stored => {}
            Some(a) => self.access(&a, size, false, AUX),
            None => self.op(asm::bitfield(true, Bitfield::Insert, target, AUX, 0, top)),
        }
        Ok(())
    }

    /// 8- and 16-bit `add`/`sub`.
    ///
    /// Both operands are shifted to the top of a 32-bit register, so the 32-bit
    /// `adds`/`subs` reports exactly the narrow flags: `N` from the narrow sign
    /// bit, `C` from the carry out of it, `V` from the narrow overflow, and `Z`
    /// stays right because the shifted-out bits are zero. The result is shifted
    /// back down and only the low `width` bits of the destination are written —
    /// the same shape as [`Self::narrow_compare`], which has no result to keep.
    fn narrow_alu(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        let mnemonic = instr.mnemonic();
        let set_flags = flags_live.any();
        let shadow_live = set_flags && self.shadow_live();
        let size = match instr.op0_kind() {
            OpKind::Memory => access_size(instr)?,
            OpKind::Register if instr.op0_register().size() == 1 => Size::B,
            _ => Size::H,
        };
        let width = 8 << size as u32;
        let up = 32 - width;
        let memory = instr.op0_kind() == OpKind::Memory;
        let at = memory.then(|| address(instr)).transpose()?;
        let mut stored = false;
        let target = match &at {
            Some(a) => {
                stored = self.load_for_update(instr, a, size, set_flags)?;
                VALUE
            }
            None => {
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
            }
        };
        let src = match instr.op1_kind() {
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
                IMM
            }
            OpKind::Memory => {
                let a = address(instr)?;
                self.access(&a, size, true, IMM);
                IMM
            }
            _ => {
                let value = instr.immediate(1) & ((1_u64 << width) - 1);
                asm::mov_imm(&mut self.code, IMM, value);
                IMM
            }
        };
        if set_flags {
            if shadow_live {
                // `AF` comes from the destination and the source before the
                // operation, so the destination is kept.
                self.op(asm::bitfield(
                    false,
                    Bitfield::Unsigned,
                    TAIL,
                    VALUE,
                    0,
                    width - 1,
                ));
            }
            self.op(asm::bitfield(
                false,
                Bitfield::Unsigned,
                VALUE,
                VALUE,
                width,
                width - 1,
            ));
            self.op(asm::bitfield(
                false,
                Bitfield::Unsigned,
                IMM,
                IMM,
                width,
                width - 1,
            ));
        }
        let subtract = mnemonic == Mnemonic::Sub;
        self.op(asm::add_sub(false, subtract, set_flags, AUX, VALUE, IMM, 0));
        if flags_live.cf() && !subtract {
            // `subs` leaves `!CF` already; `adds` leaves `CF` and needs the
            // inversion every other carry in this emitter is stored with.
            self.op(asm::CFINV);
        }
        // Down again, but only when the operands went up: with live flags both
        // sit at the top, so a zero-filling shift back gives the narrow result
        // with the bits above it clear. Without them the addition ran on the
        // zero-extended operands and the result is already in place — shifting
        // it down here would leave the low byte zero, which is what `add
        // %cl,%cl` with dead flags did to `rcx` in 7za.
        if set_flags {
            self.op(asm::bitfield(false, Bitfield::Unsigned, AUX, AUX, up, 31));
            if shadow_live {
                // The source went up with the destination so `adds`/`subs` would
                // report the narrow flags; `AF` is `bit4(dst ^ src ^ result)`, so it
                // has to come back down first or its bit 4 contributes nothing —
                // `sub %cl,%al` with `al=1, cl=0xff` then reported no borrow out of
                // the low nibble.
                self.op(asm::bitfield(false, Bitfield::Unsigned, IMM, IMM, up, 31));
                self.shadow_flags(AUX, TAIL, src, true, 0);
            }
        }
        match at {
            Some(_) if stored => {}
            Some(a) => self.access(&a, size, false, AUX),
            None => self.op(asm::bitfield(
                true,
                Bitfield::Insert,
                target,
                AUX,
                0,
                width - 1,
            )),
        }
        Ok(())
    }

    /// Record what the host needs to materialise `PF` and `AF`: the result, and
    /// the one value the flags cannot be derived from it alone.
    ///
    /// `PF` is the parity of the result's low byte, and `AF` is bit 4 of
    /// `dst ^ src ^ result` — the carry out of the low nibble for every
    /// arithmetic form — so `PRES` and `dst ^ src` are enough, and the host
    /// computes both bits from them in a few integer ops when it stops the
    /// guest. That is two words per flag write instead of the nine this used to
    /// cost, and it is sound wherever the analysis says the bits may be read:
    /// see [`super::flags::live_shadow_flags`] for what counts as a reader.
    /// Logic ops leave `AF` clear: x86 does not define it there, and the JIT
    /// models the same thing, which is why `PTMP` is the result itself there —
    /// `PRES ^ PTMP` then has bit 4 clear.
    /// `base` is where the byte-sized result starts: 0 everywhere but
    /// `narrow_compare`, which shifts its operands to the top of the word.
    pub(in crate::a64) fn shadow_flags(
        &mut self,
        result: u32,
        dst: u32,
        src: u32,
        arithmetic: bool,
        base: u32,
    ) {
        if !self.shadow_live() {
            // Nothing in this unit reads `PF` or `AF` before they are written
            // again.
            return;
        }
        if base == 0 {
            self.op(asm::mov(true, PRES, result));
        } else {
            self.op(asm::bitfield(
                true,
                Bitfield::Unsigned,
                PRES,
                result,
                base,
                63,
            ));
        }
        if arithmetic {
            self.op(asm::logic(true, Logic::Eor, PTMP, dst, src));
            if base != 0 {
                // `narrow_compare` keeps its operands at the top of the word, and
                // `PRES` was just brought down, so the two have to agree.
                self.op(asm::bitfield(
                    true,
                    Bitfield::Unsigned,
                    PTMP,
                    PTMP,
                    base,
                    63,
                ));
            }
        } else {
            self.op(asm::mov(true, PTMP, PRES));
        }
    }
}
