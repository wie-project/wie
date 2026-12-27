//! The integer forms the specialised lowerings in [`super::int`] do not take:
//! any width, any operand — high-byte registers, memory destinations, counts in
//! `cl` — at the price of a few more words than a form worth specialising.
//!
//! Operands are read zero-extended into scratch registers, computed on, and
//! written back last, so a refused store faults with nothing changed.

use iced_x86::{Code, ConditionCode, FlowControl, Instruction, Mnemonic, OpKind, Register};

use super::asm::{self, Atomic, Bitfield, Cond, Logic, Size, ZR};
use super::divide_error;
use super::flags::condition;
use super::int::{Address, is_high_byte};
use super::translate::{AUX, Emitter, FLAGS, PRES, PTMP, RSP, SEG, TranslateError, unsupported};

/// Scratch registers of this module: no lowering in [`super::int`] holds
/// anything in them, and [`Emitter::access`] does not clobber them.
const A: u32 = 26;
const B: u32 = 27;
const C: u32 = 28;
/// The effective address of a memory operand.
const PTR: u32 = 29;
/// Shorter-lived scratch: also what `access` and the flag record use, so
/// nothing lives here across either.
const T: u32 = 17;
const U: u32 = 19;

const RAX: u32 = 0;
const RCX: u32 = 1;
const RDX: u32 = 2;
const RBX: u32 = 3;
const RBP: u32 = 5;
const RSI: u32 = 6;
const RDI: u32 = 7;

const AL: Operand = Operand {
    place: Place::Register(RAX, false),
    width: 8,
};
const AH: Operand = Operand {
    place: Place::Register(RAX, true),
    width: 8,
};

const C_BIT: u32 = 0b0010;
const V_BIT: u32 = 0b0001;

/// Where an operand lives.
#[derive(Clone, Copy)]
enum Place {
    /// A guest register, and whether it is the second byte of one.
    Register(u32, bool),
    /// Memory at the address in [`PTR`].
    Memory,
    Immediate(u64),
}

#[derive(Clone, Copy)]
struct Operand {
    place: Place,
    /// In bits: 8, 16, 32 or 64.
    width: u32,
}

fn size_of(width: u32) -> Size {
    match width {
        8 => Size::B,
        16 => Size::H,
        32 => Size::W,
        _ => Size::X,
    }
}

/// `[PTR]`, as the access helper wants it.
fn at_pointer() -> Address {
    Address {
        base: Some(PTR),
        index: None,
        disp: 0,
        segment: false,
    }
}

impl Emitter {
    // ── words ────────────────────────────────────────────────────────────

    pub(super) fn lsl_imm(&mut self, rd: u32, rn: u32, n: u32) {
        self.op(asm::bitfield(
            true,
            Bitfield::Unsigned,
            rd,
            rn,
            (64 - n) % 64,
            63 - n,
        ));
    }

    pub(super) fn lsr_imm(&mut self, rd: u32, rn: u32, n: u32) {
        self.op(asm::bitfield(true, Bitfield::Unsigned, rd, rn, n, 63));
    }

    /// `rd` = `rn` zero-extended from `width` bits.
    pub(super) fn zero_extend(&mut self, rd: u32, rn: u32, width: u32) {
        self.op(asm::bitfield(
            true,
            Bitfield::Unsigned,
            rd,
            rn,
            0,
            width - 1,
        ));
    }

    fn sign_extend(&mut self, rd: u32, rn: u32, width: u32) {
        self.op(asm::bitfield(true, Bitfield::Signed, rd, rn, 0, width - 1));
    }

    pub(super) fn imm(&mut self, rd: u32, value: u64) {
        asm::mov_imm(&mut self.code, rd, value);
    }

    pub(super) fn alu_reg(&mut self, op: Logic, rd: u32, rn: u32, rm: u32) {
        self.op(asm::logic(true, op, rd, rn, rm));
    }

    pub(super) fn add(&mut self, rd: u32, rn: u32, rm: u32) {
        self.op(asm::add_sub(true, false, false, rd, rn, rm, 0));
    }

    pub(super) fn sub(&mut self, rd: u32, rn: u32, rm: u32) {
        self.op(asm::add_sub(true, true, false, rd, rn, rm, 0));
    }

    pub(super) fn add_imm(&mut self, rd: u32, rn: u32, value: u32) {
        self.op(asm::add_sub_imm(true, false, false, rd, rn, value));
    }

    pub(super) fn sub_imm(&mut self, rd: u32, rn: u32, value: u32) {
        self.op(asm::add_sub_imm(true, true, false, rd, rn, value));
    }

    /// A branch to be pointed somewhere by [`Emitter::land`].
    pub(super) fn forward(&mut self, word: u32) -> usize {
        self.op(word);
        self.code.len() - 1
    }

    /// Point the branch at `site` to the next word emitted.
    pub(super) fn land(&mut self, instr: &Instruction, site: usize) -> Result<(), TranslateError> {
        let offset = self.code.len() as i64 - site as i64;
        self.code[site] = asm::patch(self.code[site], offset).ok_or_else(|| unsupported(instr))?;
        Ok(())
    }

    pub(super) fn back(
        &mut self,
        instr: &Instruction,
        word: u32,
        target: usize,
    ) -> Result<(), TranslateError> {
        let offset = target as i64 - self.code.len() as i64;
        let patched = asm::patch(word, offset).ok_or_else(|| unsupported(instr))?;
        self.op(patched);
        Ok(())
    }

    // ── operands ─────────────────────────────────────────────────────────

    /// The address of the instruction's memory operand into [`PTR`].
    pub(super) fn point(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let number = |reg: Register| -> Result<Option<u32>, TranslateError> {
            match reg {
                Register::None | Register::RIP | Register::EIP => Ok(None),
                r if r.is_gpr64() || r.is_gpr32() => Ok(Some(r.full_register().number() as u32)),
                _ => Err(unsupported(instr)),
            }
        };
        // A `67h` address: 32-bit registers, and the sum wraps.
        let short = instr.memory_base().is_gpr32() || instr.memory_index().is_gpr32();
        let mut disp = instr.memory_displacement64() as i64;
        if short {
            disp = i64::from(disp as i32);
        }
        let a = Address {
            base: number(instr.memory_base())?,
            index: number(instr.memory_index())?
                .map(|n| (n, instr.memory_index_scale().trailing_zeros())),
            disp,
            segment: false,
        };
        self.lea(&a, PTR);
        if short {
            self.op(asm::mov(false, PTR, PTR));
        }
        if matches!(instr.segment_prefix(), Register::FS | Register::GS)
            && instr.mnemonic() != Mnemonic::Lea
        {
            self.add(PTR, PTR, SEG);
        }
        Ok(())
    }

    /// Operand `index`, with its address in [`PTR`] if it is memory.
    fn operand(&mut self, instr: &Instruction, index: u32) -> Result<Operand, TranslateError> {
        match instr.op_kind(index) {
            OpKind::Register => {
                let reg = instr.op_register(index);
                if !reg.is_gpr() {
                    return Err(unsupported(instr));
                }
                Ok(Operand {
                    place: Place::Register(reg.full_register().number() as u32, is_high_byte(reg)),
                    width: reg.size() as u32 * 8,
                })
            }
            OpKind::Memory => {
                let width = instr.memory_size().size() as u32 * 8;
                if !matches!(width, 8 | 16 | 32 | 64) {
                    return Err(unsupported(instr));
                }
                self.point(instr)?;
                Ok(Operand {
                    place: Place::Memory,
                    width,
                })
            }
            OpKind::Immediate8
            | OpKind::Immediate16
            | OpKind::Immediate32
            | OpKind::Immediate64
            | OpKind::Immediate8to16
            | OpKind::Immediate8to32
            | OpKind::Immediate8to64
            | OpKind::Immediate32to64 => Ok(Operand {
                place: Place::Immediate(instr.immediate(index)),
                // Used at the other operand's width.
                width: 0,
            }),
            _ => Err(unsupported(instr)),
        }
    }

    /// `into` = the operand, zero-extended to `width` bits.
    fn read(&mut self, operand: Operand, width: u32, into: u32) {
        match operand.place {
            Place::Register(n, false) => self.zero_extend(into, n, width),
            Place::Register(n, true) => {
                self.op(asm::bitfield(true, Bitfield::Unsigned, into, n, 8, 15));
            }
            Place::Memory => self.access(&at_pointer(), size_of(width), true, into),
            Place::Immediate(value) => {
                let mask = u64::MAX >> (64 - width);
                self.imm(into, value & mask);
            }
        }
    }

    /// Write the low `operand.width` bits of `from` to the operand.
    fn write(&mut self, operand: Operand, from: u32) {
        let width = operand.width;
        match operand.place {
            Place::Register(n, high) => match width {
                8 | 16 => {
                    let at = if high { 56 } else { 0 };
                    self.op(asm::bitfield(
                        true,
                        Bitfield::Insert,
                        n,
                        from,
                        at,
                        width - 1,
                    ));
                }
                32 => self.op(asm::mov(false, n, from)),
                _ => self.op(asm::mov(true, n, from)),
            },
            Place::Memory => self.access(&at_pointer(), size_of(width), false, from),
            Place::Immediate(_) => {}
        }
    }

    /// For a memory destination, store back what was read before computing, so
    /// that a refused write faults here.
    fn probe(&mut self, operand: Operand, value: u32) {
        if matches!(operand.place, Place::Memory) {
            self.write(operand, value);
        }
    }

    // ── flags ────────────────────────────────────────────────────────────

    /// `N` and `Z` from the low `width` bits of `value`, `C` and `V` clear (so
    /// x86 `CF` reads as set until it is written).
    fn flags_from(&mut self, value: u32, width: u32) {
        self.lsl_imm(U, value, 64 - width);
        self.op(asm::logic(true, Logic::Ands, ZR, U, U));
    }

    /// Stored `C` = the inverse of bit `bit` of `value`, nothing else touched.
    fn set_carry(&mut self, value: u32, bit: u32) {
        // `rmif` rotates right, then takes `C` from bit 1.
        self.op(asm::rmif(value, (bit + 63) % 64, C_BIT));
        self.op(asm::CFINV);
    }

    /// `V` = bit `bit` of `value`.
    fn set_overflow(&mut self, value: u32, bit: u32) {
        self.op(asm::rmif(value, bit % 64, V_BIT));
    }

    /// x86 `CF` as 0 or 1 into `into`. Reads the flags only.
    fn carry(&mut self, into: u32) {
        self.op(asm::cset(into, Cond::Lo));
    }

    /// `loop`, `loope`, `loopne`, `jrcxz` and `jecxz` on a 64-bit address
    /// size. The count moves without the flags, which `loope`/`loopne` read.
    pub(super) fn counted_branch(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let target = instr.near_branch_target();
        match instr.code() {
            Code::Jrcxz_rel8_64 => self.branch(asm::cbz(RCX), target),
            Code::Jecxz_rel8_64 => self.branch(asm::cbz_sized(false, RCX), target),
            Code::Loop_rel8_64_RCX => {
                self.sub_imm(RCX, RCX, 1);
                self.branch(asm::cbnz(RCX), target);
            }
            code @ (Code::Loope_rel8_64_RCX | Code::Loopne_rel8_64_RCX) => {
                self.sub_imm(RCX, RCX, 1);
                // Out of the loop when `ZF` says so, whatever the count.
                let out = if code == Code::Loope_rel8_64_RCX {
                    Cond::Ne
                } else {
                    Cond::Eq
                };
                let skip = self.forward(asm::b_cond(out));
                self.branch(asm::cbnz(RCX), target);
                self.land(instr, skip)?;
            }
            _ => return Err(unsupported(instr)),
        }
        Ok(())
    }

    // ── the dispatch ─────────────────────────────────────────────────────

    /// `Err` when the instruction is not one of these.
    pub(super) fn general(
        &mut self,
        instr: &Instruction,
        flags_live: bool,
    ) -> Result<(), TranslateError> {
        use Mnemonic as M;
        let locked = instr.has_lock_prefix();
        match instr.mnemonic() {
            M::Add | M::Sub | M::Cmp | M::And | M::Or | M::Xor | M::Test | M::Adc | M::Sbb => {
                self.general_alu(instr, flags_live)
            }
            M::Inc | M::Dec | M::Neg | M::Not => self.general_unary(instr, flags_live),
            // `mov r/m, sreg`: x64 Windows runs with fixed selectors, and no
            // guest has a reason to load its own.
            M::Mov
                if instr.op1_kind() == OpKind::Register
                    && instr.op1_register().is_segment_register() =>
            {
                let selector = match instr.op1_register() {
                    Register::CS => 0x33,
                    Register::FS => 0x53,
                    _ => 0x2b,
                };
                let to = self.operand(instr, 0)?;
                self.imm(A, selector);
                self.write(to, A);
                Ok(())
            }
            M::Mov | M::Movnti => {
                let to = self.operand(instr, 0)?;
                // The source before the address of a memory destination: both
                // cannot be memory.
                let from = self.operand(instr, 1)?;
                self.read(from, to.width.max(from.width), A);
                self.write(to, A);
                Ok(())
            }
            M::Movsx | M::Movzx => {
                let (rd, wide) = (self.operand(instr, 0)?, instr.op0_register().size() == 8);
                let from = self.operand(instr, 1)?;
                self.read(from, from.width, A);
                if instr.mnemonic() == M::Movsx {
                    self.sign_extend(A, A, from.width);
                    if !wide && rd.width == 32 {
                        self.op(asm::mov(false, A, A));
                    }
                }
                self.write(rd, A);
                Ok(())
            }
            M::Xchg => {
                let (x, y) = (self.operand(instr, 0)?, self.operand(instr, 1)?);
                let width = x.width.max(y.width);
                let (memory, register) = match (x.place, y.place) {
                    (Place::Memory, _) => (Some(x), y),
                    (_, Place::Memory) => (Some(y), x),
                    _ => (None, y),
                };
                self.read(register, width, B);
                match memory {
                    // Locked with or without the prefix.
                    Some(_) => {
                        self.guard(Some(PTR), width / 8, false);
                        self.op(asm::atomic(Atomic::Swap, size_of(width), B, A, PTR));
                        self.write(register, A);
                    }
                    None => {
                        self.read(x, width, A);
                        self.write(x, B);
                        self.write(y, A);
                    }
                }
                Ok(())
            }
            M::Cmpxchg => self.general_cmpxchg(instr, flags_live),
            M::Xadd if locked => {
                let to = self.operand(instr, 0)?;
                let from = self.operand(instr, 1)?;
                let width = from.width;
                self.read(from, width, B);
                self.guard(Some(PTR), width / 8, false);
                self.op(asm::atomic(Atomic::Add, size_of(width), B, A, PTR));
                debug_assert!(matches!(to.place, Place::Memory));
                self.add_flags(A, B, C, width, flags_live);
                self.write(from, A);
                Ok(())
            }
            M::Xadd => {
                let to = self.operand(instr, 0)?;
                let from = self.operand(instr, 1)?;
                let width = from.width;
                self.read(to, width, A);
                self.probe(to, A);
                self.read(from, width, B);
                self.add_flags(A, B, C, width, flags_live);
                if matches!(to.place, Place::Memory) {
                    self.write(to, C);
                    self.write(from, A);
                } else {
                    // The destination last: `xadd r, r` keeps the sum.
                    self.write(from, A);
                    self.write(to, C);
                }
                Ok(())
            }
            M::Shl | M::Sal | M::Shr | M::Sar | M::Rol | M::Ror | M::Rcl | M::Rcr => {
                self.general_shift(instr, flags_live)
            }
            M::Shld | M::Shrd => self.double_shift(instr, flags_live),
            M::Bt | M::Bts | M::Btr | M::Btc => self.general_bit(instr),
            M::Bsf | M::Bsr | M::Lzcnt | M::Tzcnt => self.bit_scan(instr, flags_live),
            M::Popcnt => self.popcnt(instr, flags_live),
            M::Andn
            | M::Bextr
            | M::Blsi
            | M::Blsmsk
            | M::Blsr
            | M::Bzhi
            | M::Mulx
            | M::Pdep
            | M::Pext
            | M::Rorx
            | M::Sarx
            | M::Shlx
            | M::Shrx => self.bmi(instr, flags_live),
            M::Push => self.general_push(instr),
            M::Pop => self.general_pop(instr),
            M::Pushfq => {
                self.rflags(A);
                self.sub_imm(T, RSP, 8);
                self.access(&memory_at(T), Size::X, false, A);
                self.sub_imm(RSP, RSP, 8);
                Ok(())
            }
            M::Pushf => {
                self.rflags(A);
                self.sub_imm(T, RSP, 2);
                self.access(&memory_at(T), Size::H, false, A);
                self.sub_imm(RSP, RSP, 2);
                Ok(())
            }
            M::Popf => {
                self.access(&memory_at(RSP), Size::H, true, A);
                self.add_imm(RSP, RSP, 2);
                self.rflags(B);
                self.op(asm::bitfield(true, Bitfield::Insert, B, A, 0, 15));
                self.set_rflags(B);
                Ok(())
            }
            M::Popfq => {
                self.access(&memory_at(RSP), Size::X, true, A);
                self.add_imm(RSP, RSP, 8);
                self.set_rflags(A);
                Ok(())
            }
            M::Lahf => {
                self.rflags(A);
                self.write(AH, A);
                Ok(())
            }
            M::Sahf => {
                // `SF ZF AF PF CF` from `ah`; `OF` and `DF` stay.
                self.rflags(A);
                self.op(asm::bitfield(true, Bitfield::Unsigned, B, RAX, 8, 15));
                self.op(asm::bitfield(true, Bitfield::Insert, A, B, 0, 7));
                self.set_rflags(A);
                Ok(())
            }
            M::Xlatb => {
                self.zero_extend(PTR, RAX, 8);
                self.add(PTR, PTR, RBX);
                if instr.memory_base().is_gpr32() {
                    self.op(asm::mov(false, PTR, PTR));
                }
                if matches!(instr.segment_prefix(), Register::FS | Register::GS) {
                    self.add(PTR, PTR, SEG);
                }
                self.access(&at_pointer(), Size::B, true, A);
                self.write(AL, A);
                Ok(())
            }
            M::Movbe => {
                let to = self.operand(instr, 0)?;
                let from = self.operand(instr, 1)?;
                let width = to.width;
                self.read(from, width, A);
                self.op(asm::rev(true, A, A));
                if width < 64 {
                    self.lsr_imm(A, A, 64 - width);
                }
                self.write(to, A);
                Ok(())
            }
            // The 16-bit form; the specialised one takes the others.
            M::Lea => {
                self.point(instr)?;
                let to = self.operand(instr, 0)?;
                self.write(to, PTR);
                Ok(())
            }
            M::Enter => self.enter(instr),
            M::Leave => {
                // The load first: a fault leaves `rsp` alone.
                self.access(&memory_at(RBP), Size::X, true, A);
                self.add_imm(RSP, RBP, 8);
                self.op(asm::mov(true, RBP, A));
                Ok(())
            }
            M::Clc => {
                // Stored `C` is the inverse.
                self.imm(A, 0b10);
                self.op(asm::rmif(A, 0, C_BIT));
                Ok(())
            }
            M::Stc => {
                self.op(asm::rmif(ZR, 0, C_BIT));
                Ok(())
            }
            M::Cmc => {
                self.op(asm::CFINV);
                Ok(())
            }
            M::Cbw => {
                self.sign_extend(A, RAX, 8);
                self.op(asm::bitfield(true, Bitfield::Insert, RAX, A, 0, 15));
                Ok(())
            }
            M::Cwd => {
                self.op(asm::bitfield(true, Bitfield::Signed, A, RAX, 15, 15));
                self.op(asm::bitfield(true, Bitfield::Insert, RDX, A, 0, 15));
                Ok(())
            }
            // CET shadow-stack reads/bumps sit in the hint-NOP space: without
            // CET they leave their register as is (vcruntime zeroes it first
            // and reads 0 as "no shadow stack").
            M::Endbr64
            | M::Endbr32
            | M::Rdsspd
            | M::Rdsspq
            | M::Incsspd
            | M::Incsspq
            | M::Prefetchnta
            | M::Prefetcht0
            | M::Prefetcht1
            | M::Prefetcht2
            | M::Prefetchw
            | M::Prefetchwt1
            | M::Prefetch
            // Cache maintenance: nothing to see from inside the process.
            | M::Clflush
            | M::Clflushopt
            | M::Clwb => Ok(()),
            M::Mul | M::Imul | M::Div | M::Idiv => self.general_multiply_divide(instr, flags_live),
            M::Movsb
            | M::Movsw
            | M::Movsd
            | M::Movsq
            | M::Stosb
            | M::Stosw
            | M::Stosd
            | M::Stosq
            | M::Lodsb
            | M::Lodsw
            | M::Lodsd
            | M::Lodsq
            | M::Scasb
            | M::Scasw
            | M::Scasd
            | M::Scasq
            | M::Cmpsb
            | M::Cmpsw
            | M::Cmpsd
            | M::Cmpsq => self.string_general(instr),
            _ => self.by_condition(instr),
        }
    }

    // ── arithmetic ───────────────────────────────────────────────────────

    /// `out = a + b` at `width`, with its flags.
    fn add_flags(&mut self, a: u32, b: u32, out: u32, width: u32, flags_live: bool) {
        self.arithmetic(Mnemonic::Add, a, b, out, width, flags_live);
    }

    /// `out = a <op> b` at `width` bits, both zero-extended, with the flags
    /// the x86 instruction sets.
    fn arithmetic(
        &mut self,
        mnemonic: Mnemonic,
        a: u32,
        b: u32,
        out: u32,
        width: u32,
        flags_live: bool,
    ) {
        use Mnemonic as M;
        let shift = 64 - width;
        match mnemonic {
            // At the top of a 64-bit register the machine's own flags are
            // exactly the narrow ones.
            M::Add | M::Sub | M::Cmp => {
                let sub = mnemonic != M::Add;
                self.lsl_imm(T, a, shift);
                self.op(asm::add_sub(true, sub, true, T, T, b, shift));
                if flags_live && !sub {
                    self.op(asm::CFINV);
                }
                self.lsr_imm(out, T, shift);
            }
            M::And | M::Test | M::Or | M::Xor => {
                let op = match mnemonic {
                    M::And | M::Test => Logic::And,
                    M::Or => Logic::Orr,
                    _ => Logic::Eor,
                };
                self.alu_reg(op, out, a, b);
                if flags_live {
                    self.flags_from(out, width);
                    self.op(asm::CFINV);
                }
            }
            // `adc`/`sbb`, narrower than 64 bits: the carry out is bit
            // `width` of the full sum, so work it out in the open.
            _ => {
                let sub = mnemonic == M::Sbb;
                self.carry(T);
                if sub {
                    self.sub(out, a, b);
                    self.sub(out, out, T);
                } else {
                    self.add(out, a, b);
                    self.add(out, out, T);
                }
                if flags_live {
                    // Overflow: the operands agreed in sign (for `sbb`,
                    // disagreed) and the result differs from the first.
                    self.alu_reg(Logic::Eor, T, a, b);
                    if !sub {
                        self.op(asm::mvn(true, T, T));
                    }
                    self.alu_reg(Logic::Eor, U, a, out);
                    // Into `T`: `out` may be `C`, and `flags_from` takes `U`.
                    self.alu_reg(Logic::And, T, T, U);
                    self.flags_from(out, width);
                    self.set_carry(out, width);
                    self.set_overflow(T, width - 1);
                }
                self.zero_extend(out, out, width);
            }
        }
        if flags_live {
            let arithmetic = !matches!(mnemonic, M::And | M::Test | M::Or | M::Xor);
            let source = if arithmetic { b } else { ZR };
            self.op(asm::mov(true, T, a));
            self.shadow_flags(out, T, source, arithmetic, 0);
        }
    }

    fn general_alu(&mut self, instr: &Instruction, flags_live: bool) -> Result<(), TranslateError> {
        use Mnemonic as M;
        let mnemonic = instr.mnemonic();
        let to = self.operand(instr, 0)?;
        let from = self.operand(instr, 1)?;
        let width = to.width;
        // The 64-bit `adc`/`sbb` has no bit above its sum to look at; the
        // specialised path takes it.
        if width == 64 && matches!(mnemonic, M::Adc | M::Sbb) {
            return Err(unsupported(instr));
        }
        let writes = !matches!(mnemonic, M::Cmp | M::Test);
        if instr.has_lock_prefix() && writes {
            let (operation, negate) = match mnemonic {
                M::Add | M::Adc => (Atomic::Add, false),
                M::Sub | M::Sbb => (Atomic::Add, true),
                M::Or => (Atomic::Set, false),
                M::Xor => (Atomic::Eor, false),
                _ => (Atomic::Clear, false),
            };
            self.read(from, width, B);
            self.op(asm::mov(true, C, B));
            if matches!(mnemonic, M::Adc | M::Sbb) {
                self.carry(T);
                self.add(C, C, T);
            }
            if negate {
                self.sub(C, ZR, C);
            }
            if mnemonic == M::And {
                self.op(asm::mvn(true, C, C));
            }
            self.guard(Some(PTR), width / 8, false);
            self.op(asm::atomic(operation, size_of(width), C, A, PTR));
            self.arithmetic(mnemonic, A, B, C, width, flags_live);
            return Ok(());
        }
        self.read(to, width, A);
        if writes {
            self.probe(to, A);
        }
        // `operand` of a memory source used `PTR`; a memory destination did
        // too, and only one of the two is memory.
        self.read(from, width, B);
        self.arithmetic(mnemonic, A, B, C, width, flags_live);
        if writes {
            self.write(to, C);
        }
        Ok(())
    }

    fn general_unary(
        &mut self,
        instr: &Instruction,
        flags_live: bool,
    ) -> Result<(), TranslateError> {
        use Mnemonic as M;
        let mnemonic = instr.mnemonic();
        let to = self.operand(instr, 0)?;
        let width = to.width;
        let locked = instr.has_lock_prefix();
        if locked && matches!(mnemonic, M::Inc | M::Dec) {
            self.imm(C, if mnemonic == M::Inc { 1 } else { u64::MAX });
            self.guard(Some(PTR), width / 8, false);
            self.op(asm::atomic(Atomic::Add, size_of(width), C, A, PTR));
        } else if locked {
            // `neg`/`not`: compare and swap until nobody else got in between.
            self.access(&at_pointer(), size_of(width), true, A);
            let again = self.code.len();
            if mnemonic == M::Neg {
                self.sub(C, ZR, A);
            } else {
                self.op(asm::mvn(true, C, A));
            }
            self.op(asm::mov(true, B, A));
            self.guard(Some(PTR), width / 8, false);
            self.op(asm::compare_swap(size_of(width), B, C, PTR));
            self.zero_extend(B, B, width);
            self.alu_reg(Logic::Eor, T, A, B);
            self.op(asm::mov(true, A, B));
            let site = asm::cbnz(T);
            self.back(instr, site, again)?;
            // The old value the successful swap saw is `A`.
        } else {
            self.read(to, width, A);
            self.probe(to, A);
        }
        match mnemonic {
            M::Not => self.op(asm::mvn(true, C, A)),
            M::Neg => {
                self.arithmetic(M::Sub, ZR, A, C, width, flags_live);
            }
            _ => {
                // `CF` survives `inc`/`dec`.
                if flags_live {
                    self.carry(B);
                }
                self.imm(U, 1);
                self.op(asm::mov(true, PTMP, U));
                let op = if mnemonic == M::Inc { M::Add } else { M::Sub };
                self.imm(AUX, 1);
                self.arithmetic(op, A, AUX, C, width, flags_live);
                if flags_live {
                    // Back: `B` is x86 `CF`.
                    self.add(T, B, B);
                    self.op(asm::rmif(T, 0, C_BIT));
                    self.op(asm::CFINV);
                }
            }
        }
        if !locked {
            self.write(to, C);
        }
        Ok(())
    }

    fn general_cmpxchg(
        &mut self,
        instr: &Instruction,
        flags_live: bool,
    ) -> Result<(), TranslateError> {
        let to = self.operand(instr, 0)?;
        let from = self.operand(instr, 1)?;
        let width = from.width;
        let locked = instr.has_lock_prefix() && matches!(to.place, Place::Memory);
        self.read(from, width, B);
        self.zero_extend(C, RAX, width);
        if locked {
            self.op(asm::mov(true, A, C));
            self.guard(Some(PTR), width / 8, false);
            self.op(asm::compare_swap(size_of(width), A, B, PTR));
            self.zero_extend(A, A, width);
        } else {
            self.read(to, width, A);
            // x86 writes the destination whether or not it matches.
            self.probe(to, A);
        }
        // Flags of `acc - destination`.
        self.arithmetic(Mnemonic::Cmp, C, A, AUX, width, flags_live);
        self.alu_reg(Logic::Eor, T, C, A);
        let mismatch = self.forward(asm::cbnz(T));
        if !locked {
            self.write(to, B);
        }
        let done = self.forward(asm::B);
        self.land(instr, mismatch)?;
        self.write(
            Operand {
                place: Place::Register(RAX, false),
                width,
            },
            A,
        );
        self.land(instr, done)?;
        Ok(())
    }

    // ── shifts and rotates ───────────────────────────────────────────────

    fn general_shift(
        &mut self,
        instr: &Instruction,
        flags_live: bool,
    ) -> Result<(), TranslateError> {
        use Mnemonic as M;
        let mnemonic = instr.mnemonic();
        let to = self.operand(instr, 0)?;
        let width = to.width;
        // The count, masked as x86 masks it, in `B`.
        let mask: u32 = if width == 64 { 63 } else { 31 };
        match instr.op_kind(1) {
            OpKind::Register if instr.op1_register() == Register::CL => {
                self.imm(T, u64::from(mask));
                self.alu_reg(Logic::And, B, RCX, T);
            }
            OpKind::Immediate8 => {
                self.imm(B, u64::from(u32::from(instr.immediate8()) & mask));
            }
            _ => return Err(unsupported(instr)),
        }
        self.read(to, width, A);
        self.probe(to, A);
        let rotate = matches!(mnemonic, M::Rol | M::Ror);
        let through_carry = matches!(mnemonic, M::Rcl | M::Rcr);
        if through_carry {
            self.rotate_through_carry(instr, to, flags_live)?;
            return Ok(());
        }
        // The result in `C`.
        match mnemonic {
            M::Shl | M::Sal => {
                self.op(asm::lslv(true, C, A, B));
                self.zero_extend(C, C, width);
            }
            M::Shr => self.op(asm::lsrv(true, C, A, B)),
            M::Sar => {
                self.sign_extend(T, A, width);
                self.op(asm::asrv(true, C, T, B));
                self.zero_extend(C, C, width);
            }
            _ => {
                // `m = count mod width`; the two shifts meet in the middle,
                // and for `m` zero both leave the value as it is.
                self.imm(T, u64::from(width - 1));
                self.alu_reg(Logic::And, U, B, T);
                self.imm(T, u64::from(width));
                self.sub(T, T, U);
                if mnemonic == M::Rol {
                    self.op(asm::lslv(true, C, A, U));
                    self.op(asm::lsrv(true, T, A, T));
                } else {
                    self.op(asm::lsrv(true, C, A, U));
                    self.op(asm::lslv(true, T, A, T));
                }
                self.alu_reg(Logic::Orr, C, C, T);
                self.zero_extend(C, C, width);
            }
        }
        if !flags_live {
            self.write(to, C);
            return Ok(());
        }
        self.write(to, C);
        // A count of zero leaves every flag alone.
        let unchanged = self.forward(asm::cbz(B));
        if rotate {
            // Only `CF`, and `OF` for a count of one.
            if mnemonic == M::Rol {
                self.set_carry(C, 0);
                self.lsr_imm(T, C, width - 1);
                self.alu_reg(Logic::Eor, T, T, C);
            } else {
                self.set_carry(C, width - 1);
                self.lsr_imm(T, C, width - 2);
                self.lsr_imm(U, C, width - 1);
                self.alu_reg(Logic::Eor, T, T, U);
            }
            self.set_overflow(T, 0);
        } else {
            // The last bit shifted out is bit 0 or the top bit of the operand
            // shifted by one less.
            self.sub_imm(T, B, 1);
            let carry_bit = match mnemonic {
                M::Shl | M::Sal => {
                    self.op(asm::lslv(true, AUX, A, T));
                    width - 1
                }
                M::Shr => {
                    self.op(asm::lsrv(true, AUX, A, T));
                    0
                }
                _ => {
                    self.sign_extend(AUX, A, width);
                    self.op(asm::asrv(true, AUX, AUX, T));
                    0
                }
            };
            self.flags_from(C, width);
            self.set_carry(AUX, carry_bit);
            match mnemonic {
                // The new sign against the carry.
                M::Shl | M::Sal => {
                    self.lsr_imm(T, C, width - 1);
                    self.lsr_imm(U, AUX, width - 1);
                    self.alu_reg(Logic::Eor, T, T, U);
                    self.set_overflow(T, 0);
                }
                M::Shr => self.set_overflow(A, width - 1),
                _ => {}
            }
            self.shadow_flags(C, T, ZR, false, 0);
        }
        self.land(instr, unchanged)?;
        Ok(())
    }

    /// `shld`/`shrd` at 32 or 64 bits: the destination shifted, its vacated
    /// bits filled from the source register. Flags as `shl`/`shr` of the
    /// destination, `OF` as the sign change; a count of zero leaves them alone.
    fn double_shift(
        &mut self,
        instr: &Instruction,
        flags_live: bool,
    ) -> Result<(), TranslateError> {
        let left = instr.mnemonic() == Mnemonic::Shld;
        let to = self.operand(instr, 0)?;
        let from = self.operand(instr, 1)?;
        let width = to.width;
        if !matches!(width, 16 | 32 | 64) || !matches!(from.place, Place::Register(_, false)) {
            return Err(unsupported(instr));
        }
        let mask: u32 = if width == 64 { 63 } else { 31 };
        match instr.op_kind(2) {
            OpKind::Register if instr.op2_register() == Register::CL => {
                self.imm(T, u64::from(mask));
                self.alu_reg(Logic::And, B, RCX, T);
            }
            OpKind::Immediate8 => {
                self.imm(B, u64::from(u32::from(instr.immediate8()) & mask));
            }
            _ => return Err(unsupported(instr)),
        }
        self.read(to, width, A);
        self.probe(to, A);
        // The source after the destination: a memory read may use `T`/`U`.
        self.read(from, width, AUX);
        if width == 16 {
            // As for 32 bits, but the pair stays for the flags: a count above
            // 16, which x86 leaves undefined, shifts bits of both out.
            let (high, low) = if left { (A, AUX) } else { (AUX, A) };
            self.lsl_imm(T, high, 16);
            self.alu_reg(Logic::Orr, AUX, T, low);
            if left {
                self.op(asm::lslv(true, C, AUX, B));
                self.lsr_imm(C, C, 16);
            } else {
                self.op(asm::lsrv(true, C, AUX, B));
            }
            self.zero_extend(C, C, 16);
        } else if width == 32 {
            // One shift of the 64-bit pair, which a count of 0..=31 cannot
            // overrun: `dst:src` left keeps the high half, `src:dst` right
            // the low.
            if left {
                self.lsl_imm(T, A, 32);
                self.alu_reg(Logic::Orr, T, T, AUX);
                self.op(asm::lslv(true, C, T, B));
                self.lsr_imm(C, C, 32);
            } else {
                self.lsl_imm(T, AUX, 32);
                self.alu_reg(Logic::Orr, T, T, A);
                self.op(asm::lsrv(true, C, T, B));
                self.zero_extend(C, C, 32);
            }
        } else {
            // The fill is the source shifted by `64 - count`, done as one
            // fixed bit and then `63 - count` so a zero count fills nothing
            // (an AArch64 register shift takes its amount mod 64).
            self.imm(U, 63);
            self.sub(U, U, B);
            if left {
                self.op(asm::lslv(true, C, A, B));
                self.lsr_imm(T, AUX, 1);
                self.op(asm::lsrv(true, T, T, U));
            } else {
                self.op(asm::lsrv(true, C, A, B));
                self.lsl_imm(T, AUX, 1);
                self.op(asm::lslv(true, T, T, U));
            }
            self.alu_reg(Logic::Orr, C, C, T);
        }
        self.write(to, C);
        if !flags_live {
            return Ok(());
        }
        let unchanged = self.forward(asm::cbz(B));
        // The last bit out: the top of `dst << (count - 1)` or the bottom of
        // `dst >> (count - 1)`.
        self.sub_imm(T, B, 1);
        let from = if width == 16 { AUX } else { A };
        let carry_bit = if left && width == 16 {
            self.op(asm::lslv(true, AUX, from, T));
            31
        } else if left {
            self.op(asm::lslv(true, AUX, from, T));
            width - 1
        } else {
            self.op(asm::lsrv(true, AUX, from, T));
            0
        };
        self.flags_from(C, width);
        self.set_carry(AUX, carry_bit);
        self.alu_reg(Logic::Eor, T, C, A);
        self.set_overflow(T, width - 1);
        self.shadow_flags(C, T, ZR, false, 0);
        self.land(instr, unchanged)?;
        Ok(())
    }

    /// `rcl`/`rcr`: a rotate of the operand with `CF` as an extra bit. The
    /// operand is in `A`, the masked count in `B`.
    fn rotate_through_carry(
        &mut self,
        instr: &Instruction,
        to: Operand,
        flags_live: bool,
    ) -> Result<(), TranslateError> {
        let left = instr.mnemonic() == Mnemonic::Rcl;
        let width = to.width;
        // 8- and 16-bit rotates go round every `width + 1`.
        if width < 32 {
            self.imm(T, u64::from(width + 1));
            self.op(asm::udiv(true, U, B, T));
            self.op(asm::msub(true, B, U, T, B));
        }
        self.write(to, A);
        let unchanged = self.forward(asm::cbz(B));
        self.carry(AUX);
        if width < 64 {
            // The `width + 1` bit value in one register.
            self.lsl_imm(T, AUX, width);
            self.alu_reg(Logic::Orr, A, A, T);
            self.imm(T, u64::from(width + 1));
            self.sub(T, T, B);
            if left {
                self.op(asm::lslv(true, C, A, B));
                self.op(asm::lsrv(true, T, A, T));
            } else {
                self.op(asm::lsrv(true, C, A, B));
                self.op(asm::lslv(true, T, A, T));
            }
            self.alu_reg(Logic::Orr, C, C, T);
            // Bit `width` is the new carry.
            self.lsr_imm(AUX, C, width);
            self.imm(T, 1);
            self.alu_reg(Logic::And, AUX, AUX, T);
            self.zero_extend(C, C, width);
        } else {
            // 65 bits: shift in two steps so that no shift is by 64.
            self.sub_imm(U, B, 1);
            self.imm(T, 64);
            self.sub(T, T, B);
            if left {
                self.op(asm::lslv(true, C, A, B));
                self.op(asm::lslv(true, AUX, AUX, U));
                self.alu_reg(Logic::Orr, C, C, AUX);
                self.op(asm::lsrv(true, AUX, A, T));
                self.lsr_imm(PTMP, AUX, 1);
                self.alu_reg(Logic::Orr, C, C, PTMP);
                self.imm(T, 1);
                self.alu_reg(Logic::And, AUX, AUX, T);
            } else {
                self.op(asm::lsrv(true, C, A, B));
                self.op(asm::lslv(true, AUX, AUX, T));
                self.alu_reg(Logic::Orr, C, C, AUX);
                self.op(asm::lslv(true, AUX, A, T));
                self.lsl_imm(PTMP, AUX, 1);
                self.alu_reg(Logic::Orr, C, C, PTMP);
                self.op(asm::lsrv(true, AUX, A, U));
                self.imm(T, 1);
                self.alu_reg(Logic::And, AUX, AUX, T);
            }
        }
        self.write(to, C);
        if flags_live {
            self.set_carry(AUX, 0);
            // `OF`, defined for a count of one.
            if left {
                self.lsr_imm(T, C, width - 1);
                self.alu_reg(Logic::Eor, T, T, AUX);
            } else {
                self.lsr_imm(T, C, width - 2);
                self.lsr_imm(U, C, width - 1);
                self.alu_reg(Logic::Eor, T, T, U);
            }
            self.set_overflow(T, 0);
        }
        // `PTMP` was borrowed: put the record's `AF` back to "same as `PF`".
        if width == 64 {
            self.op(asm::mov(true, PTMP, PRES));
        }
        self.land(instr, unchanged)?;
        Ok(())
    }

    // ── bits ─────────────────────────────────────────────────────────────

    fn general_bit(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        use Mnemonic as M;
        let mnemonic = instr.mnemonic();
        let to = self.operand(instr, 0)?;
        let width = to.width;
        let memory = matches!(to.place, Place::Memory);
        // The bit number in `B`.
        match instr.op_kind(1) {
            OpKind::Register => {
                let n = instr.op1_register().full_register().number() as u32;
                self.op(asm::mov(true, B, n));
                // Against memory the number reaches past the operand, either
                // way: move the address by whole operands.
                if memory {
                    self.sign_extend(T, B, width);
                    self.op(asm::bitfield(
                        true,
                        Bitfield::Signed,
                        T,
                        T,
                        width.trailing_zeros(),
                        63,
                    ));
                    self.op(asm::add_sub(
                        true,
                        false,
                        false,
                        PTR,
                        PTR,
                        T,
                        (width / 8).trailing_zeros(),
                    ));
                }
            }
            OpKind::Immediate8 => self.imm(B, u64::from(instr.immediate8())),
            _ => return Err(unsupported(instr)),
        }
        self.imm(T, u64::from(width - 1));
        self.alu_reg(Logic::And, B, B, T);
        self.imm(T, 1);
        self.op(asm::lslv(true, C, T, B));
        if instr.has_lock_prefix() && mnemonic != M::Bt {
            let operation = match mnemonic {
                M::Bts => Atomic::Set,
                M::Btr => Atomic::Clear,
                _ => Atomic::Eor,
            };
            self.guard(Some(PTR), width / 8, false);
            self.op(asm::atomic(operation, size_of(width), C, A, PTR));
        } else {
            self.read(to, width, A);
            if mnemonic != M::Bt {
                self.probe(to, A);
                match mnemonic {
                    M::Bts => self.alu_reg(Logic::Orr, AUX, A, C),
                    M::Btc => self.alu_reg(Logic::Eor, AUX, A, C),
                    _ => {
                        self.op(asm::mvn(true, T, C));
                        self.alu_reg(Logic::And, AUX, A, T);
                    }
                }
                self.write(to, AUX);
            }
        }
        // `CF` is the bit as it was.
        self.op(asm::lsrv(true, T, A, B));
        self.set_carry(T, 0);
        Ok(())
    }

    fn bit_scan(&mut self, instr: &Instruction, flags_live: bool) -> Result<(), TranslateError> {
        use Mnemonic as M;
        let mnemonic = instr.mnemonic();
        let to = self.operand(instr, 0)?;
        let from = self.operand(instr, 1)?;
        let width = from.width;
        self.read(from, width, A);
        match mnemonic {
            M::Bsf => {
                self.op(asm::rbit(C, A));
                self.op(asm::clz(C, C));
            }
            // A bit set just above the operand stops the count at the width.
            M::Tzcnt => {
                if width < 64 {
                    self.imm(T, 1 << width);
                    self.alu_reg(Logic::Orr, C, A, T);
                } else {
                    self.op(asm::mov(true, C, A));
                }
                self.op(asm::rbit(C, C));
                self.op(asm::clz(C, C));
            }
            // 63 less the leading zeros, whatever the width.
            M::Bsr => {
                self.op(asm::clz(C, A));
                self.imm(T, 63);
                self.sub(C, T, C);
            }
            _ => {
                self.op(asm::clz(C, A));
                self.sub_imm(C, C, 64 - width);
            }
        }
        // A zero source gives zero (`bsf`/`bsr`), as the interpreter has it.
        if matches!(mnemonic, M::Bsf | M::Bsr) {
            let some = self.forward(asm::cbnz(A));
            self.op(asm::mov(true, C, ZR));
            self.land(instr, some)?;
        }
        self.write(to, C);
        if flags_live {
            if matches!(mnemonic, M::Lzcnt | M::Tzcnt) {
                // `CF` says the source was zero, `ZF` that the result is.
                self.flags_from(C, 64);
                let some = self.forward(asm::cbnz(A));
                self.imm(T, 1);
                self.set_carry(T, 0);
                let done = self.forward(asm::B);
                self.land(instr, some)?;
                self.set_carry(ZR, 0);
                self.land(instr, done)?;
            } else {
                // Only `ZF`, from the source.
                self.op(asm::logic(true, Logic::Ands, ZR, A, A));
            }
        }
        Ok(())
    }

    fn popcnt(&mut self, instr: &Instruction, flags_live: bool) -> Result<(), TranslateError> {
        let to = self.operand(instr, 0)?;
        let from = self.operand(instr, 1)?;
        self.read(from, from.width, A);
        const VTEMP: u32 = 16;
        self.op(asm::fmov_from_gpr64(VTEMP, A));
        self.op(asm::vector_cnt8b(VTEMP, VTEMP));
        self.op(asm::vector_addv8b(VTEMP, VTEMP));
        self.op(asm::umov_b0(C, VTEMP));
        self.write(to, C);
        if flags_live {
            self.flags_from(C, 64);
            self.op(asm::CFINV);
            if self.shadow_live() {
                // POPCNT clears PF (PRES=1 => odd parity => PF=0) and AF (bit 4 = 0).
                self.imm(PRES, 1);
                self.op(asm::mov(true, PTMP, ZR));
            }
        }
        Ok(())
    }

    fn bmi(&mut self, instr: &Instruction, flags_live: bool) -> Result<(), TranslateError> {
        use Mnemonic as M;
        let mnemonic = instr.mnemonic();
        let to = self.operand(instr, 0)?;
        let width = to.width;
        if !matches!(width, 32 | 64) {
            return Err(unsupported(instr));
        }
        let wide = width == 64;
        match mnemonic {
            M::Andn => {
                let s1 = self.operand(instr, 1)?;
                let s2 = self.operand(instr, 2)?;
                self.read(s1, width, A);
                self.read(s2, width, B);
                self.op(asm::bic(wide, C, B, A));
                self.write(to, C);
                if flags_live {
                    self.flags_from(C, width);
                    self.op(asm::CFINV);
                }
            }
            M::Bextr => {
                let s1 = self.operand(instr, 1)?;
                let s2 = self.operand(instr, 2)?;
                self.read(s1, width, A);
                self.read(s2, width, B);
                // T = start = ctrl[7:0], U = len = ctrl[15:8].
                self.op(asm::bitfield(true, Bitfield::Unsigned, T, B, 0, 7));
                self.op(asm::bitfield(true, Bitfield::Unsigned, U, B, 8, 15));
                self.op(asm::lsrv(wide, C, A, T));
                self.op(asm::add_sub_imm(true, true, true, ZR, T, width));
                self.op(asm::csel(wide, C, ZR, C, Cond::Hs));
                self.imm(AUX, 1);
                self.op(asm::lslv(true, AUX, AUX, U));
                self.sub_imm(AUX, AUX, 1);
                self.alu_reg(Logic::And, AUX, C, AUX);
                self.op(asm::add_sub_imm(true, true, true, ZR, U, width));
                self.op(asm::csel(wide, C, C, AUX, Cond::Hs));
                self.write(to, C);
                if flags_live {
                    self.flags_from(C, width);
                    self.op(asm::CFINV);
                }
            }
            M::Blsi | M::Blsmsk | M::Blsr => {
                let from = self.operand(instr, 1)?;
                self.read(from, width, A);
                match mnemonic {
                    M::Blsi => {
                        self.sub(T, ZR, A);
                        self.alu_reg(Logic::And, C, A, T);
                    }
                    M::Blsmsk => {
                        self.sub_imm(T, A, 1);
                        self.alu_reg(Logic::Eor, C, A, T);
                    }
                    _ => {
                        self.sub_imm(T, A, 1);
                        self.alu_reg(Logic::And, C, A, T);
                    }
                }
                if !wide {
                    self.op(asm::mov(false, C, C));
                }
                self.write(to, C);
                if flags_live {
                    self.op(asm::add_sub_imm(true, true, true, ZR, A, 0));
                    let cond = if mnemonic == M::Blsi {
                        Cond::Ne
                    } else {
                        Cond::Eq
                    };
                    self.op(asm::cset(T, cond));
                    self.flags_from(C, width);
                    self.set_carry(T, 0);
                }
            }
            M::Bzhi => {
                let s1 = self.operand(instr, 1)?;
                let s2 = self.operand(instr, 2)?;
                self.read(s1, width, A);
                self.read(s2, width, B);
                self.op(asm::bitfield(true, Bitfield::Unsigned, B, B, 0, 7));
                self.imm(T, 1);
                self.op(asm::lslv(true, T, T, B));
                self.sub_imm(T, T, 1);
                self.alu_reg(Logic::And, C, A, T);
                self.op(asm::add_sub_imm(true, true, true, ZR, B, width));
                self.op(asm::csel(wide, C, A, C, Cond::Hs));
                if flags_live {
                    self.op(asm::cset(T, Cond::Hs));
                    self.flags_from(C, width);
                    self.set_carry(T, 0);
                }
                self.write(to, C);
            }
            M::Mulx => {
                let lo = self.operand(instr, 1)?;
                let src = self.operand(instr, 2)?;
                self.read(src, width, A);
                if wide {
                    self.op(asm::mul(true, T, RDX, A));
                    self.op(asm::umulh(B, RDX, A));
                } else {
                    self.op(asm::umull(T, RDX, A));
                    self.lsr_imm(B, T, 32);
                }
                self.write(lo, T);
                self.write(to, B);
            }
            M::Rorx => {
                let src = self.operand(instr, 1)?;
                let count = u32::from(instr.immediate8()) & (width - 1);
                self.read(src, width, A);
                self.op(asm::ror(wide, C, A, count));
                self.write(to, C);
            }
            M::Shlx | M::Shrx | M::Sarx => {
                let s1 = self.operand(instr, 1)?;
                let s2 = self.operand(instr, 2)?;
                self.read(s1, width, A);
                self.read(s2, width, B);
                self.op(match mnemonic {
                    M::Shlx => asm::lslv(wide, C, A, B),
                    M::Shrx => asm::lsrv(wide, C, A, B),
                    _ => asm::asrv(wide, C, A, B),
                });
                self.write(to, C);
            }
            M::Pdep => {
                let s1 = self.operand(instr, 1)?;
                let s2 = self.operand(instr, 2)?;
                self.read(s1, width, A);
                self.read(s2, width, B);
                self.op(asm::mov(true, C, ZR));
                let done = self.forward(asm::cbz(B));
                let loop_top = self.code.len();
                self.sub(T, ZR, B);
                self.alu_reg(Logic::And, T, B, T);
                let skip = self.forward(asm::tbz(A, 0));
                self.alu_reg(Logic::Orr, C, C, T);
                self.land(instr, skip)?;
                self.lsr_imm(A, A, 1);
                self.sub_imm(T, B, 1);
                self.alu_reg(Logic::And, B, B, T);
                self.back(instr, asm::cbnz(B), loop_top)?;
                self.land(instr, done)?;
                self.write(to, C);
            }
            M::Pext => {
                let s1 = self.operand(instr, 1)?;
                let s2 = self.operand(instr, 2)?;
                self.read(s1, width, A);
                self.read(s2, width, B);
                self.op(asm::mov(true, C, ZR));
                self.imm(U, 1);
                let done = self.forward(asm::cbz(B));
                let loop_top = self.code.len();
                self.sub(T, ZR, B);
                self.alu_reg(Logic::And, T, B, T);
                self.alu_reg(Logic::And, AUX, A, T);
                let skip = self.forward(asm::cbz(AUX));
                self.alu_reg(Logic::Orr, C, C, U);
                self.land(instr, skip)?;
                self.lsl_imm(U, U, 1);
                self.sub_imm(T, B, 1);
                self.alu_reg(Logic::And, B, B, T);
                self.back(instr, asm::cbnz(B), loop_top)?;
                self.land(instr, done)?;
                self.write(to, C);
            }
            _ => return Err(unsupported(instr)),
        }
        Ok(())
    }

    // ── the stack and `RFLAGS` ───────────────────────────────────────────

    fn general_push(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let bytes = instr.stack_pointer_increment().unsigned_abs();
        if !matches!(bytes, 2 | 8) {
            return Err(unsupported(instr));
        }
        let from = self.operand(instr, 0)?;
        // The value is the one before `rsp` moves, `push rsp` included.
        self.read(from, bytes * 8, A);
        self.sub_imm(T, RSP, bytes);
        self.access(&memory_at(T), size_of(bytes * 8), false, A);
        self.sub_imm(RSP, RSP, bytes);
        Ok(())
    }

    fn general_pop(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let bytes = instr.stack_pointer_increment().unsigned_abs();
        if !matches!(bytes, 2 | 8) {
            return Err(unsupported(instr));
        }
        // An address built on `rsp` sees it already moved.
        if instr.op0_kind() == OpKind::Memory
            && instr.memory_base().full_register() == Register::RSP
        {
            return Err(unsupported(instr));
        }
        let to = self.operand(instr, 0)?;
        self.access(&memory_at(RSP), size_of(bytes * 8), true, A);
        if matches!(to.place, Place::Memory) {
            // The store first: if it faults, `rsp` has not moved.
            self.write(to, A);
            self.add_imm(RSP, RSP, bytes);
        } else {
            // `pop rsp` keeps what was popped.
            self.add_imm(RSP, RSP, bytes);
            self.write(to, A);
        }
        Ok(())
    }

    /// x86 `RFLAGS` into `into`: what the interpreter keeps and `pushfq`
    /// pushes. Reads the flags and the `PF`/`AF` record.
    fn rflags(&mut self, into: u32) {
        // Bit 1 is always set and the guest runs with interrupts enabled.
        self.imm(into, 0x202);
        // `PF`: even parity of the record's low byte.
        self.parity(T);
        self.imm(U, 1);
        self.alu_reg(Logic::Eor, T, T, U);
        self.op(asm::add_sub(true, false, false, into, into, T, 2));
        // `AF`: bit 4 of `result ^ operands`.
        self.alu_reg(Logic::Eor, T, PRES, PTMP);
        self.op(asm::bitfield(true, Bitfield::Unsigned, T, T, 4, 4));
        self.op(asm::add_sub(true, false, false, into, into, T, 4));
        // `DF` from the shadow register.
        self.op(asm::bitfield(true, Bitfield::Unsigned, T, FLAGS, 2, 2));
        self.op(asm::add_sub(true, false, false, into, into, T, 10));
        for (condition, bit) in [(Cond::Lo, 0), (Cond::Eq, 6), (Cond::Mi, 7), (Cond::Vs, 11)] {
            self.op(asm::cset(T, condition));
            self.op(asm::add_sub(true, false, false, into, into, T, bit));
        }
    }

    /// The reverse: `NZCV`, `DF` and the record from the word in `from`.
    fn set_rflags(&mut self, from: u32) {
        // Build `NZCV` as the machine lays it out in bits 3..0, `C` inverted.
        self.op(asm::mov(true, T, ZR));
        for (bit, place) in [(7_u32, 3_u32), (6, 2), (0, 1), (11, 0)] {
            self.op(asm::bitfield(true, Bitfield::Unsigned, U, from, bit, bit));
            self.op(asm::add_sub(true, false, false, T, T, U, place));
        }
        self.op(asm::rmif(T, 0, 0b1111));
        self.op(asm::CFINV);
        // The record: odd parity of `PRES` exactly when `PF` is clear, and
        // `AF` as bit 4 of `PRES ^ PTMP`.
        self.op(asm::bitfield(true, Bitfield::Unsigned, T, from, 2, 2));
        self.imm(U, 1);
        self.alu_reg(Logic::Eor, PRES, T, U);
        self.op(asm::bitfield(true, Bitfield::Unsigned, T, from, 4, 4));
        self.op(asm::add_sub(true, false, false, PTMP, PRES, ZR, 0));
        self.lsl_imm(T, T, 4);
        self.alu_reg(Logic::Eor, PTMP, PRES, T);
        self.op(asm::bitfield(true, Bitfield::Unsigned, T, from, 10, 10));
        self.op(asm::bitfield(true, Bitfield::Insert, FLAGS, T, 62, 0));
    }

    /// Bit 0 of `into`: the **odd** parity of the last result's low byte,
    /// which is `PF` clear. Flag-free.
    pub(super) fn parity(&mut self, into: u32) {
        self.zero_extend(into, PRES, 8);
        for shift in [4, 2, 1] {
            self.op(asm::eor_shifted_right(into, into, shift));
        }
        self.imm(U, 1);
        self.alu_reg(Logic::And, into, into, U);
    }

    // ── multiply and divide ──────────────────────────────────────────────

    fn general_multiply_divide(
        &mut self,
        instr: &Instruction,
        flags_live: bool,
    ) -> Result<(), TranslateError> {
        use Mnemonic as M;
        let mnemonic = instr.mnemonic();
        let signed = matches!(mnemonic, M::Imul | M::Idiv);
        // `imul r, r/m` and `imul r, r/m, imm`.
        if mnemonic == M::Imul && instr.op_count() > 1 {
            let to = self.operand(instr, 0)?;
            let width = to.width;
            let from = self.operand(instr, 1)?;
            self.read(from, width, A);
            self.sign_extend(A, A, width);
            if instr.op_count() == 3 {
                self.imm(B, instr.immediate(2));
            } else {
                self.read(to, width, B);
            }
            self.sign_extend(B, B, width);
            if width == 64 {
                return Err(unsupported(instr));
            }
            self.op(asm::mul(true, C, A, B));
            self.write(to, C);
            if flags_live {
                self.product_overflowed(instr, C, width, true)?;
            }
            return Ok(());
        }
        let from = self.operand(instr, 0)?;
        let width = from.width;
        self.read(from, width, B);
        if signed {
            self.sign_extend(B, B, width);
        }
        if matches!(mnemonic, M::Mul | M::Imul) {
            if width == 64 {
                return Err(unsupported(instr));
            }
            self.zero_extend(A, RAX, width);
            if signed {
                self.sign_extend(A, A, width);
            }
            self.op(asm::mul(true, C, A, B));
            self.write_wide(width, C, None);
            if flags_live {
                self.product_overflowed(instr, C, width, signed)?;
            }
            return Ok(());
        }
        let ip = instr.ip();
        let zero = self.forward(asm::cbz(B));
        self.exits.push((zero, (divide_error(1), ip)));
        if width == 64 {
            return self.divide_128(instr, signed);
        }
        // The dividend: `ax`, or the high half over the low.
        if width == 8 {
            self.zero_extend(A, RAX, 16);
            if signed {
                self.sign_extend(A, A, 16);
            }
        } else {
            self.zero_extend(A, RDX, width);
            self.lsl_imm(A, A, width);
            self.zero_extend(T, RAX, width);
            self.alu_reg(Logic::Orr, A, A, T);
            if signed {
                self.sign_extend(A, A, 2 * width);
            }
        }
        if signed {
            self.op(asm::sdiv(true, C, A, B));
        } else {
            self.op(asm::udiv(true, C, A, B));
        }
        // The remainder.
        self.op(asm::msub(true, AUX, C, B, A));
        // The quotient has to survive the round trip through its width.
        if signed {
            self.sign_extend(T, C, width);
        } else {
            self.zero_extend(T, C, width);
        }
        self.alu_reg(Logic::Eor, T, T, C);
        let fits = self.forward(asm::cbz(T));
        let overflow = self.forward(asm::B);
        self.exits
            .push((overflow, (divide_error(if signed { 3 } else { 2 }), ip)));
        self.land(instr, fits)?;
        if width == 8 {
            // `al` the quotient, `ah` the remainder.
            self.op(asm::bitfield(true, Bitfield::Insert, RAX, C, 0, 7));
            self.op(asm::bitfield(true, Bitfield::Insert, RAX, AUX, 56, 7));
        } else {
            self.write_wide(width, C, Some(AUX));
        }
        Ok(())
    }

    /// The two halves of a one-operand multiply or divide: `low` into
    /// `al`/`ax`/`eax` and `high` (or the bits above `low`) into the other.
    fn write_wide(&mut self, width: u32, low: u32, high: Option<u32>) {
        let rax = Operand {
            place: Place::Register(RAX, false),
            width,
        };
        if width == 8 && high.is_none() {
            self.op(asm::bitfield(true, Bitfield::Insert, RAX, low, 0, 15));
            return;
        }
        let high = match high {
            Some(register) => register,
            None => {
                self.lsr_imm(T, low, width);
                T
            }
        };
        self.write(
            Operand {
                place: Place::Register(RDX, false),
                width,
            },
            high,
        );
        self.write(rax, low);
    }

    /// `CF` and `OF` of a multiply: set when the product does not fit the
    /// operand width.
    fn product_overflowed(
        &mut self,
        instr: &Instruction,
        product: u32,
        width: u32,
        signed: bool,
    ) -> Result<(), TranslateError> {
        if signed {
            self.sign_extend(T, product, width);
        } else {
            self.zero_extend(T, product, width);
        }
        self.alu_reg(Logic::Eor, T, T, product);
        let fits = self.forward(asm::cbz(T));
        self.imm(T, 1);
        self.set_carry(T, 0);
        self.set_overflow(T, 0);
        let done = self.forward(asm::B);
        self.land(instr, fits)?;
        self.set_carry(ZR, 0);
        self.set_overflow(ZR, 0);
        self.land(instr, done)?;
        Ok(())
    }

    /// `div`/`idiv r/m64` in full: `rdx:rax` by the divisor in `B`, which is
    /// not zero. AArch64 has no 128-bit divide, so it is long division, a bit
    /// at a time — skipped for the two shapes compiled code makes, which one
    /// instruction does.
    fn divide_128(&mut self, instr: &Instruction, signed: bool) -> Result<(), TranslateError> {
        let ip = instr.ip();
        // The shapes compiled code makes are one divide: a zero high half
        // (`xor edx, edx`) and, signed, the sign extension of `rax` (`cqo`)
        // by anything but -1, whose one overflow the long path reports.
        let mut long: smallvec::SmallVec<[usize; 2]> = smallvec::SmallVec::new();
        if signed {
            self.op(asm::bitfield(true, Bitfield::Signed, T, RAX, 63, 63));
            self.alu_reg(Logic::Eor, T, T, RDX);
            let wide = self.forward(asm::cbnz(T));
            self.add_imm(T, B, 1);
            let minus_one = self.forward(asm::cbz(T));
            self.op(asm::sdiv(true, C, RAX, B));
            long.push(wide);
            long.push(minus_one);
        } else {
            let wide = self.forward(asm::cbnz(RDX));
            self.op(asm::udiv(true, C, RAX, B));
            long.push(wide);
        }
        self.op(asm::msub(true, RDX, C, B, RAX));
        self.op(asm::mov(true, RAX, C));
        let done = self.forward(asm::B);
        for site in long {
            self.land(instr, site)?;
        }
        // `A:C` = the dividend's magnitude, `B` the divisor's; `AUX` holds the
        // sign of the quotient (bit 0) and of the remainder (bit 1).
        self.op(asm::mov(true, A, RDX));
        self.op(asm::mov(true, C, RAX));
        self.op(asm::mov(true, AUX, ZR));
        if signed {
            let positive = {
                self.lsr_imm(T, A, 63);
                self.forward(asm::cbz(T))
            };
            // Negate the 128 bits: invert, add one, carry by hand.
            self.op(asm::mvn(true, A, A));
            self.sub(C, ZR, C);
            let no_carry = self.forward(asm::cbnz(C));
            self.add_imm(A, A, 1);
            self.land(instr, no_carry)?;
            self.imm(AUX, 3);
            self.land(instr, positive)?;
            self.lsr_imm(T, B, 63);
            let divisor_positive = self.forward(asm::cbz(T));
            self.sub(B, ZR, B);
            self.imm(T, 1);
            self.alu_reg(Logic::Eor, AUX, AUX, T);
            self.land(instr, divisor_positive)?;
        }
        // The quotient fits 64 bits only if the high half is below the
        // divisor. `sub`/shift tests, so the flags the guest holds survive.
        self.borrow_of(T, A, B);
        let fits = self.forward(asm::cbnz(T));
        let overflow = self.forward(asm::B);
        self.exits
            .push((overflow, (divide_error(if signed { 3 } else { 2 }), ip)));
        self.land(instr, fits)?;
        // Long division of `A:C` by `B`: remainder in `A`, quotient into `C`.
        self.imm(PTR, 64);
        let again = self.code.len();
        // The bit shifted out of the remainder makes it exceed any divisor.
        self.lsr_imm(U, A, 63);
        self.lsl_imm(A, A, 1);
        self.lsr_imm(T, C, 63);
        self.alu_reg(Logic::Orr, A, A, T);
        self.lsl_imm(C, C, 1);
        let large = self.forward(asm::cbnz(U));
        self.borrow_of(T, A, B);
        let small = self.forward(asm::cbnz(T));
        self.land(instr, large)?;
        self.sub(A, A, B);
        self.add_imm(C, C, 1);
        self.land(instr, small)?;
        self.sub_imm(PTR, PTR, 1);
        let site = asm::cbnz(PTR);
        self.back(instr, site, again)?;
        if signed {
            // The quotient has to be a signed 64-bit value: at most 2^63 - 1,
            // or 2^63 exactly when it is to be negative.
            self.lsr_imm(T, C, 63);
            let in_range = self.forward(asm::cbz(T));
            self.lsl_imm(T, C, 1);
            let not_minimum = self.forward(asm::cbnz(T));
            self.imm(T, 1);
            self.alu_reg(Logic::And, T, AUX, T);
            let minimum = self.forward(asm::cbnz(T));
            self.land(instr, not_minimum)?;
            let overflow = self.forward(asm::B);
            self.exits.push((overflow, (divide_error(3), ip)));
            self.land(instr, minimum)?;
            self.land(instr, in_range)?;
            self.imm(T, 1);
            self.alu_reg(Logic::And, T, AUX, T);
            let keep = self.forward(asm::cbz(T));
            self.sub(C, ZR, C);
            self.land(instr, keep)?;
            self.lsr_imm(T, AUX, 1);
            let remainder = self.forward(asm::cbz(T));
            self.sub(A, ZR, A);
            self.land(instr, remainder)?;
        }
        self.op(asm::mov(true, RDX, A));
        self.op(asm::mov(true, RAX, C));
        self.land(instr, done)?;
        Ok(())
    }

    /// `into` = 1 when `a < b` unsigned, else 0, without touching the flags:
    /// the borrow out of `a - b` is the top bit of
    /// `(~a & b) | ((~a | b) & (a - b))`.
    fn borrow_of(&mut self, into: u32, a: u32, b: u32) {
        self.op(asm::mvn(true, U, a));
        self.sub(into, a, b);
        // `(~a | b) & (a - b)`
        self.alu_reg(Logic::Orr, PTMP, U, b);
        self.alu_reg(Logic::And, into, into, PTMP);
        self.alu_reg(Logic::And, U, U, b);
        self.alu_reg(Logic::Orr, into, into, U);
        self.lsr_imm(into, into, 63);
        // `PTMP` was borrowed; `AF` after a divide is undefined.
        self.op(asm::mov(true, PTMP, PRES));
    }

    // ── strings ──────────────────────────────────────────────────────────

    /// Any string instruction, one element at a time: `lods`, `scas`, `cmps`,
    /// and what `string_op` leaves of `movs` and `stos`, that is the ones with
    /// a segment override, `repne`, or 32-bit pointers and count (`67h`).
    fn string_general(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        use Mnemonic as M;
        let width = match instr.mnemonic() {
            M::Movsb | M::Stosb | M::Lodsb | M::Scasb | M::Cmpsb => 8,
            M::Movsw | M::Stosw | M::Lodsw | M::Scasw | M::Cmpsw => 16,
            M::Movsd | M::Stosd | M::Lodsd | M::Scasd | M::Cmpsd => 32,
            _ => 64,
        };
        // iced spells the pointers as operand kinds of their own, which also
        // tells the string `movsd` and `cmpsd` from the SSE ones.
        let has = |kind: OpKind| (0..2).any(|i| instr.op_kind(i) == kind);
        let short = has(OpKind::MemorySegESI) || has(OpKind::MemoryESEDI);
        let source = has(OpKind::MemorySegRSI) || has(OpKind::MemorySegESI);
        let target = has(OpKind::MemoryESRDI) || has(OpKind::MemoryESEDI);
        if !source && !target {
            return Err(unsupported(instr));
        }
        let compares = matches!(
            instr.mnemonic(),
            M::Scasb | M::Scasw | M::Scasd | M::Scasq | M::Cmpsb | M::Cmpsw | M::Cmpsd | M::Cmpsq
        );
        let accumulator = Operand {
            place: Place::Register(RAX, false),
            width,
        };
        let repeats = instr.has_rep_prefix() || instr.has_repne_prefix();
        // `C` = +width/8, or its negation when `DF` is set.
        self.op(asm::bitfield(true, Bitfield::Unsigned, T, FLAGS, 2, 2));
        self.imm(U, u64::from(width / 8));
        self.op(asm::mul(true, T, T, U));
        self.op(asm::add_sub(true, true, false, C, U, T, 1));
        let skip = repeats.then(|| self.forward(asm::cbz_sized(!short, RCX)));
        let body = self.code.len();
        if source {
            // The one operand a segment override applies to: `FS` and `GS` add
            // the TEB, the others nothing.
            self.op(asm::mov(!short, PTR, RSI));
            if matches!(instr.segment_prefix(), Register::FS | Register::GS) {
                self.add(PTR, PTR, SEG);
            }
            self.access(&at_pointer(), size_of(width), true, A);
        } else {
            self.zero_extend(A, RAX, width);
        }
        if target {
            self.op(asm::mov(!short, PTR, RDI));
            let into = if compares { B } else { A };
            self.access(&at_pointer(), size_of(width), compares, into);
        } else {
            self.write(accumulator, A);
        }
        for (pointer, used) in [(RSI, source), (RDI, target)] {
            if used {
                self.op(asm::add_sub(!short, false, false, pointer, pointer, C, 0));
            }
        }
        if compares {
            self.arithmetic(Mnemonic::Cmp, A, B, AUX, width, true);
        }
        if repeats {
            self.op(asm::add_sub_imm(!short, true, false, RCX, RCX, 1));
            // `repe` stops on a difference, `repne` on a match.
            let stop = compares.then(|| {
                let condition = if instr.has_repne_prefix() {
                    Cond::Eq
                } else {
                    Cond::Ne
                };
                self.forward(asm::b_cond(condition))
            });
            self.back(instr, asm::cbnz_sized(!short, RCX), body)?;
            if let Some(stop) = stop {
                self.land(instr, stop)?;
            }
        }
        if let Some(skip) = skip {
            self.land(instr, skip)?;
        }
        Ok(())
    }

    /// `enter size, level`: the frame pointer pushed, then for a nested frame
    /// the pointers of the frames around it, copied from the old one.
    fn enter(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        if instr.code() != Code::Enterq_imm16_imm8 {
            return Err(unsupported(instr));
        }
        // `A` is where `rsp` has got to; it moves for good once all is stored.
        self.sub_imm(A, RSP, 8);
        self.access(&memory_at(A), Size::X, false, RBP);
        self.op(asm::mov(true, C, A));
        let level = instr.immediate8_2nd() & 31;
        self.op(asm::mov(true, B, RBP));
        for _ in 1..level {
            self.sub_imm(B, B, 8);
            self.access(&memory_at(B), Size::X, true, AUX);
            self.sub_imm(A, A, 8);
            self.access(&memory_at(A), Size::X, false, AUX);
        }
        if level > 0 {
            self.sub_imm(A, A, 8);
            self.access(&memory_at(A), Size::X, false, C);
        }
        self.op(asm::mov(true, RBP, C));
        self.imm(U, u64::from(instr.immediate16()));
        self.sub(RSP, A, U);
        Ok(())
    }

    // ── conditions ───────────────────────────────────────────────────────

    /// `cmov` of any width, `set` into any byte, and the parity conditions,
    /// which `NZCV` has no flag for.
    fn by_condition(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        use ConditionCode as CC;
        let code = instr.condition_code();
        if code == CC::None {
            return Err(unsupported(instr));
        }
        let jumps = instr.flow_control() == FlowControl::ConditionalBranch;
        if jumps && !instr.is_jcc_short_or_near() {
            return Err(unsupported(instr));
        }
        // `B` = 1 when the condition holds.
        let sets = instr.op_count() == 1 && !jumps;
        if matches!(code, CC::p | CC::np) {
            self.parity(B);
            if code == CC::p {
                self.imm(T, 1);
                self.alu_reg(Logic::Eor, B, B, T);
            }
        } else {
            let condition = condition(code).ok_or_else(|| unsupported(instr))?;
            self.op(asm::cset(B, condition));
        }
        if jumps {
            let around = self.forward(asm::cbz(B));
            self.branch(asm::B, instr.near_branch_target());
            self.land(instr, around)?;
            return Ok(());
        }
        let to = self.operand(instr, 0)?;
        if sets {
            self.write(to, B);
            return Ok(());
        }
        let from = self.operand(instr, 1)?;
        let width = to.width;
        // A memory source is read whether or not the condition holds.
        self.read(from, width, A);
        let holds = self.forward(asm::cbnz(B));
        // A 32-bit `cmov` clears the upper half even when it moves nothing.
        if width == 32 {
            self.read(to, width, A);
            self.write(to, A);
        }
        let done = self.forward(asm::B);
        self.land(instr, holds)?;
        self.write(to, A);
        self.land(instr, done)?;
        Ok(())
    }
}

/// `[register]`.
fn memory_at(register: u32) -> Address {
    Address {
        base: Some(register),
        index: None,
        disp: 0,
        segment: false,
    }
}
