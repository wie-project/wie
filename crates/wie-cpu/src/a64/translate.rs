//! Discover what one entry point reaches, emit it in address order, and wire
//! the control flow.
//!
//! Anything outside the supported subset becomes an exit that names the
//! instruction, never an approximation.

use std::collections::BTreeMap;

use iced_x86::{Decoder, DecoderOptions, FlowControl, Instruction, Mnemonic, OpKind};
use thiserror::Error;

use super::asm::{self, Logic, Size};
use super::flags::{condition, live_flags};
use super::{EXIT_LOOKUP, EXIT_UNSUPPORTED, TABLE_BITS};

pub(super) const RSP: u32 = 4;
/// Scratch: effective address, and the operand of every exit.
pub(super) const ADDR: u32 = 16;
/// Scratch: value loaded from memory.
pub(super) const VALUE: u32 = 17;
/// Scratch: materialised immediate.
pub(super) const IMM: u32 = 19;
const LR: u32 = 30;
/// Scratch for an instruction that has to save flags around itself.
pub(super) const TAIL: u32 = 18;
/// Bit 0 is the *odd* parity of the last result's low byte and bit 1 is `AF`:
/// `NZCV` has no room for either, and x86 only defines them for the
/// arithmetic/logic forms, so they live in a register of their own.
pub(super) const FLAGS: u32 = 20;
/// Scratch for a result that is not written back (`cmp`, `test`) or a
/// materialised immediate.
pub(super) const AUX: u32 = 21;
/// The code cache's base address and length, kept in registers because `ret`
/// needs them and a 64-bit immediate per return would cost four words. The
/// engine sets them once; emitted code never writes either.
const CACHE_BASE: u32 = 23;
const CACHE_LEN: u32 = 24;
/// The guest's segment base (`gs_base`), for `fs:`/`gs:` operands. It is a
/// runtime value — the guest's TEB — so it cannot be folded into a
/// displacement.
pub(super) const SEG: u32 = 22;
/// Instructions in one unit, at most. It bounds translation time, and keeps
/// every unit well inside the 1 MiB that `b.cond` and `cbnz` reach.
const UNIT_LIMIT: usize = 2048;

#[derive(Debug, Error)]
pub enum TranslateError {
    #[error("unsupported at {0:#x}: {1}")]
    Unsupported(u64, String),
    #[error("address {0:#x} is outside the code")]
    OutOfRange(u64),
}

/// Code for one unit, to be placed `at` words into the cache.
pub struct Unit {
    pub code: Vec<u32>,
    /// Guest address and cache word offset of every instruction.
    pub entries: Vec<(u64, usize)>,
}

pub(super) struct Emitter {
    pub(super) code: Vec<u32>,
    /// Cache word offset of `code[0]`.
    at: usize,
    /// Virtual address of the lookup table.
    table: u64,
    /// Branches to patch: index in `code`, guest target.
    fixups: Vec<(usize, u64)>,
    /// Lookup misses to emit out of line: branch index, retry index.
    misses: Vec<(usize, usize)>,
}

pub(super) fn unsupported(instr: &Instruction) -> TranslateError {
    TranslateError::Unsupported(
        instr.ip(),
        format!("{:?} {:?}", instr.mnemonic(), instr.code()),
    )
}

/// The bytes at guest address `ip`, if `code` (starting at `base`) holds them.
fn bytes_at(code: &[u8], base: u64, ip: u64) -> Option<&[u8]> {
    let offset = usize::try_from(ip.checked_sub(base)?).ok()?;
    code.get(offset..).filter(|b| !b.is_empty())
}

/// Decode what is reachable from `entry` by direct control flow and is not
/// translated yet.
fn discover(
    code: &[u8],
    base: u64,
    entry: u64,
    known: &dyn Fn(u64) -> Option<usize>,
) -> Result<BTreeMap<u64, Instruction>, TranslateError> {
    let mut found = BTreeMap::new();
    let mut work = vec![entry];
    while let Some(ip) = work.pop() {
        // What is left over is looked up, like any untranslated target.
        if found.len() == UNIT_LIMIT {
            break;
        }
        if found.contains_key(&ip) || (ip != entry && known(ip).is_some()) {
            continue;
        }
        let Some(bytes) = bytes_at(code, base, ip) else {
            // A branch out of the image is looked up when it is taken.
            if ip == entry {
                return Err(TranslateError::OutOfRange(ip));
            }
            continue;
        };
        let instr = Decoder::with_ip(64, bytes, ip, DecoderOptions::NONE).decode();
        let next = instr.next_ip();
        match instr.flow_control() {
            FlowControl::Next => work.push(next),
            FlowControl::UnconditionalBranch => work.push(instr.near_branch_target()),
            FlowControl::ConditionalBranch => work.extend([instr.near_branch_target(), next]),
            FlowControl::Call => work.extend([instr.near_branch_target(), next]),
            FlowControl::IndirectCall => work.push(next),
            _ => {}
        }
        found.insert(ip, instr);
    }
    Ok(found)
}

impl Emitter {
    pub(super) fn op(&mut self, word: u32) {
        self.code.push(word);
    }

    fn branch(&mut self, word: u32, target: u64) {
        self.fixups.push((self.code.len(), target));
        self.code.push(word);
    }

    fn exit(&mut self, kind: u16, guest: u64) {
        asm::mov_imm(&mut self.code, ADDR, guest);
        self.op(asm::hvc(u32::from(kind)));
    }

    /// Jump (or call) to the translation of the guest address in `x16`.
    fn lookup(&mut self, link: bool) {
        let start = self.code.len();
        self.op(asm::eor_shifted_right(VALUE, ADDR, TABLE_BITS));
        self.op(asm::bitfield(
            true,
            asm::Bitfield::Unsigned,
            VALUE,
            VALUE,
            0,
            TABLE_BITS - 1,
        ));
        asm::mov_imm(&mut self.code, IMM, self.table);
        self.op(asm::add_sub(true, false, false, VALUE, IMM, VALUE, 4));
        self.op(asm::load_pair(IMM, VALUE, VALUE));
        // `eor` + `cbnz` compares without touching the guest flags.
        self.op(asm::logic(true, Logic::Eor, IMM, IMM, ADDR));
        self.misses.push((self.code.len(), start));
        self.op(asm::cbnz(IMM));
        self.op(if link {
            asm::blr(VALUE)
        } else {
            asm::br(VALUE)
        });
    }

    /// The part of `call` before the branch: push the guest return address on
    /// the guest stack, and (host, guest) on the shadow stack. `to_end` is the
    /// number of instructions from the `adr` to the host return point.
    fn push_return(&mut self, guest: u64) -> usize {
        asm::mov_imm(&mut self.code, IMM, guest);
        self.op(asm::mem_pre(Size::X, false, IMM, RSP, -8));
        let adr = self.code.len();
        self.op(0);
        self.op(asm::push_pair(VALUE, IMM));
        adr
    }

    /// Point the `adr` of [`Self::push_return`] at the next instruction.
    fn return_here(&mut self, adr: usize) {
        let offset = ((self.code.len() - adr) * 4) as u32;
        if let Some(slot) = self.code.get_mut(adr) {
            *slot = asm::adr(VALUE, offset);
        }
    }

    /// The target of an indirect `jmp`/`call`, into `x16`.
    fn indirect_target(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        match instr.op0_kind() {
            OpKind::Register => {
                let (reg, wide) = super::int::gpr(instr, instr.op0_register())?;
                if !wide {
                    return Err(unsupported(instr));
                }
                self.op(asm::mov(true, ADDR, reg));
            }
            OpKind::Memory => {
                let a = super::int::address(instr)?;
                self.access(&a, Size::X, true, ADDR);
            }
            _ => return Err(unsupported(instr)),
        }
        Ok(())
    }

    fn ret(&mut self) {
        // x16 = guest return address; (x30, x17) = the shadow pair.
        self.op(asm::mem_post(Size::X, true, ADDR, RSP, 8));
        self.op(asm::pop_pair(LR, VALUE));
        self.op(asm::logic(true, Logic::Eor, VALUE, VALUE, ADDR));
        // A pair that does not match the guest's own stack is looked up.
        let mismatch = self.code.len();
        self.op(asm::cbnz(VALUE));
        // A matching pair still has to point into the code cache: the guest can
        // write the shadow stack, and a forged `x30` is then an arbitrary host
        // address. `x23`/`x24` hold the cache's base and length, so the test is
        // `x30 - base` against the length, and it must not touch `NZCV` —
        // `ret` leaves the flags alone. `t` and `t - length` differ in sign
        // exactly when `t` is inside the range, so `eor` and a bit test do it.
        self.op(asm::add_sub(true, true, false, TAIL, LR, CACHE_BASE, 0));
        self.op(asm::add_sub(true, true, false, AUX, TAIL, CACHE_LEN, 0));
        self.op(asm::logic(true, Logic::Eor, AUX, AUX, TAIL));
        let outside = self.code.len();
        self.op(asm::tbz(AUX, 63));
        self.op(asm::RET);
        let lookup_at = self.code.len();
        self.lookup(false);
        for branch in [mismatch, outside] {
            let offset = lookup_at as i64 - branch as i64;
            self.code[branch] = asm::patch(self.code[branch], offset).unwrap_or(self.code[branch]);
        }
    }

    fn instruction(&mut self, instr: &Instruction, flags_live: bool) -> Result<(), TranslateError> {
        match instr.mnemonic() {
            Mnemonic::Nop => {}
            Mnemonic::Add
            | Mnemonic::Sub
            | Mnemonic::Cmp
            | Mnemonic::And
            | Mnemonic::Or
            | Mnemonic::Xor
            | Mnemonic::Test => self.alu(instr, flags_live)?,
            Mnemonic::Inc | Mnemonic::Dec | Mnemonic::Neg | Mnemonic::Not => {
                self.unary(instr, flags_live)?;
            }
            Mnemonic::Mov => self.mov(instr)?,
            Mnemonic::Movzx => self.movzx(instr)?,
            Mnemonic::Movsx => self.movsx(instr)?,
            Mnemonic::Movsxd => self.movsxd(instr)?,
            Mnemonic::Cdqe | Mnemonic::Cwde => self.cdqe(instr)?,
            Mnemonic::Xchg => self.xchg(instr)?,
            Mnemonic::Cld | Mnemonic::Std => self.direction_flag(instr)?,
            Mnemonic::Adc | Mnemonic::Sbb => self.add_carry(instr, flags_live)?,
            Mnemonic::Imul => self.imul(instr, flags_live)?,
            Mnemonic::Cmpxchg => self.cmpxchg(instr, flags_live)?,
            Mnemonic::Lea => self.load_address(instr)?,
            Mnemonic::Push => self.push(instr)?,
            Mnemonic::Pop => self.pop(instr)?,
            Mnemonic::Shl | Mnemonic::Shr | Mnemonic::Sar => self.shift(instr, flags_live)?,
            Mnemonic::Rol | Mnemonic::Ror => self.rotate(instr, flags_live)?,
            Mnemonic::Btc => self.bit_complement(instr, flags_live)?,
            // The string forms before the SSE ones: `movsd` is both, and the
            // string form has no operands.
            Mnemonic::Movsb
            | Mnemonic::Movsw
            | Mnemonic::Movsq
            | Mnemonic::Stosb
            | Mnemonic::Stosw
            | Mnemonic::Stosd
            | Mnemonic::Stosq
            | Mnemonic::Movsd
                if is_string_form(instr) =>
            {
                self.string_op(instr)?;
            }
            Mnemonic::Movsd
            | Mnemonic::Movapd
            | Mnemonic::Movaps
            | Mnemonic::Movupd
            | Mnemonic::Movups
            | Mnemonic::Movdqa
            | Mnemonic::Movdqu
            | Mnemonic::Pxor
            | Mnemonic::Paddb
            | Mnemonic::Paddw
            | Mnemonic::Paddd
            | Mnemonic::Paddq
            | Mnemonic::Xorpd
            | Mnemonic::Xorps
            | Mnemonic::Addsd
            | Mnemonic::Subsd
            | Mnemonic::Mulsd
            | Mnemonic::Divsd
            | Mnemonic::Comisd
            | Mnemonic::Ucomisd
            | Mnemonic::Cvttsd2si
            | Mnemonic::Cvttss2si
            | Mnemonic::Cvtsi2ss
            | Mnemonic::Pshufd
            | Mnemonic::Divss
            | Mnemonic::Movd
            | Mnemonic::Movq
            | Mnemonic::Movss
            | Mnemonic::Movhps => self.sse(instr)?,
            Mnemonic::Jmp if instr.op0_kind() == OpKind::NearBranch64 => {
                self.branch(asm::B, instr.near_branch_target());
            }
            Mnemonic::Jmp if instr.is_jmp_near_indirect() => {
                self.indirect_target(instr)?;
                self.lookup(false);
            }
            Mnemonic::Call if instr.op0_kind() == OpKind::NearBranch64 => {
                let adr = self.push_return(instr.next_ip());
                self.branch(asm::BL, instr.near_branch_target());
                self.return_here(adr);
            }
            Mnemonic::Call if instr.is_call_near_indirect() => {
                // The target is read before the push moves `rsp`.
                self.indirect_target(instr)?;
                let adr = self.push_return(instr.next_ip());
                self.lookup(true);
                self.return_here(adr);
            }
            Mnemonic::Ret if instr.op_count() == 0 => self.ret(),
            _ if instr.is_jcc_short_or_near() => {
                let cond = condition(instr.condition_code()).ok_or_else(|| unsupported(instr))?;
                self.branch(asm::b_cond(cond), instr.near_branch_target());
            }
            m if is_cmov_or_set(m) => self.conditional(instr)?,
            _ => return Err(unsupported(instr)),
        }
        Ok(())
    }
}

/// The string form of `movs`/`stos`. iced spells the destination operand
/// `ES:[RDI]` rather than a plain memory operand, which is what tells `movsd`
/// the string op apart from `movsd xmm0,xmm1` and `movsd [rsi],xmm1` — those
/// have a register operand, and the SSE ones are `OpKind::Memory`.
pub(super) fn is_string_form(instr: &Instruction) -> bool {
    matches!(
        instr.op0_kind(),
        OpKind::MemoryESDI | OpKind::MemoryESEDI | OpKind::MemoryESRDI
    )
}

fn is_cmov_or_set(m: Mnemonic) -> bool {
    use Mnemonic::{
        Cmova, Cmovae, Cmovb, Cmovbe, Cmove, Cmovg, Cmovge, Cmovl, Cmovle, Cmovne, Cmovno, Cmovns,
        Cmovo, Cmovs, Seta, Setae, Setb, Setbe, Sete, Setg, Setge, Setl, Setle, Setne, Setno,
        Setns, Seto, Sets,
    };
    matches!(
        m,
        Cmova
            | Cmovae
            | Cmovb
            | Cmovbe
            | Cmove
            | Cmovg
            | Cmovge
            | Cmovl
            | Cmovle
            | Cmovne
            | Cmovno
            | Cmovns
            | Cmovo
            | Cmovs
            | Seta
            | Setae
            | Setb
            | Setbe
            | Sete
            | Setg
            | Setge
            | Setl
            | Setle
            | Setne
            | Setno
            | Setns
            | Seto
            | Sets
    )
}

/// True when control can reach the next instruction without a branch.
fn falls_through(instr: &Instruction) -> bool {
    !matches!(
        instr.flow_control(),
        FlowControl::Return | FlowControl::UnconditionalBranch | FlowControl::IndirectBranch
    )
}

/// Translate the unit at guest address `entry`, to be placed `at` words into
/// the cache. `code` holds the guest bytes from address `base`, `table` is the
/// lookup table's virtual address, and `known` gives the cache offset of
/// instructions translated earlier.
pub fn translate(
    code: &[u8],
    base: u64,
    entry: u64,
    at: usize,
    table: u64,
    known: &dyn Fn(u64) -> Option<usize>,
) -> Result<Unit, TranslateError> {
    let instructions = discover(code, base, entry, known)?;
    let live = live_flags(&instructions);
    let mut e = Emitter {
        code: Vec::new(),
        at,
        table,
        fixups: Vec::new(),
        misses: Vec::new(),
    };
    let mut bodies = BTreeMap::new();
    let mut ordered = instructions.iter().peekable();
    while let Some((&ip, instr)) = ordered.next() {
        bodies.insert(ip, e.code.len());
        let start = (e.code.len(), e.fixups.len(), e.misses.len());
        if e.instruction(instr, live.contains(&ip)).is_err() {
            // Drop whatever was half-emitted.
            e.code.truncate(start.0);
            e.fixups.truncate(start.1);
            e.misses.truncate(start.2);
            e.exit(EXIT_UNSUPPORTED, ip);
        } else if falls_through(instr) {
            // The fall-through is usually the next one emitted. It is not when
            // it was translated earlier or instructions overlap.
            let next = instr.next_ip();
            if ordered
                .peek()
                .is_none_or(|(following, _)| **following != next)
            {
                e.branch(asm::B, next);
            }
        }
    }

    // Targets neither here nor translated earlier are looked up when reached.
    let mut stubs = BTreeMap::new();
    for (index, target) in std::mem::take(&mut e.fixups) {
        let to = if let Some(&body) = bodies.get(&target) {
            body as i64
        } else if let Some(cached) = known(target) {
            cached as i64 - e.at as i64
        } else {
            let stub = *stubs.entry(target).or_insert_with(|| {
                let stub = e.code.len();
                asm::mov_imm(&mut e.code, ADDR, target);
                e.lookup(false);
                stub
            });
            stub as i64
        };
        // A conditional branch into an older part of the cache may not reach:
        // go through a `b`, which spans 128 MiB.
        if e.patch(index, to, target).is_err() {
            let veneer = e.code.len();
            e.op(asm::B);
            e.patch(veneer, to, target)?;
            e.patch(index, veneer as i64, target)?;
        }
    }
    for (index, retry) in std::mem::take(&mut e.misses) {
        let stub = e.code.len();
        e.op(asm::hvc(u32::from(EXIT_LOOKUP)));
        let back = e.code.len();
        e.op(asm::B);
        e.patch(back, retry as i64, entry)?;
        e.patch(index, stub as i64, entry)?;
    }

    Ok(Unit {
        entries: bodies.iter().map(|(&ip, &i)| (ip, at + i)).collect(),
        code: e.code,
    })
}

impl Emitter {
    /// Point the branch at `index` to `to`, both relative to this unit.
    fn patch(&mut self, index: usize, to: i64, guest: u64) -> Result<(), TranslateError> {
        let slot = self
            .code
            .get_mut(index)
            .ok_or(TranslateError::OutOfRange(guest))?;
        *slot = asm::patch(*slot, to - index as i64).ok_or(TranslateError::OutOfRange(guest))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(code: &[u8]) -> Vec<u32> {
        translate(code, 0, 0, 0, 0, &|_| None)
            .expect("translates")
            .code
    }

    #[test]
    fn unsupported_instructions_become_exits() {
        // `cpuid; ret`
        let code = unit(&[0x0f, 0xa2, 0xc3]);
        assert!(code.contains(&asm::hvc(u32::from(EXIT_UNSUPPORTED))));
    }

    #[test]
    fn parity_branches_are_refused_not_guessed() {
        // `cmp eax, eax; jp +0; ret`
        let code = unit(&[0x39, 0xc0, 0x7a, 0x00, 0xc3]);
        assert!(code.contains(&asm::hvc(u32::from(EXIT_UNSUPPORTED))));
    }

    #[test]
    fn cfinv_is_emitted_only_for_live_flags() {
        // `add eax, ecx; cmp eax, ecx; ret` — the add's flags are dead.
        assert!(!unit(&[0x01, 0xc8, 0x39, 0xc8, 0xc3]).contains(&asm::CFINV));
        // `add eax, ecx; ret` — a `ret` counts as a reader.
        assert!(unit(&[0x01, 0xc8, 0xc3]).contains(&asm::CFINV));
    }

    #[test]
    fn an_edge_into_an_earlier_unit_keeps_the_flags() {
        // `add eax, ecx; jmp 0x10` where 0x10 is already translated.
        let mut code = vec![0x01, 0xc8, 0xeb, 0x0c];
        code.resize(0x11, 0xc3);
        let unit =
            translate(&code, 0, 0, 100, 0, &|ip| (ip == 0x10).then_some(7))
                .expect("translates");
        assert!(unit.code.contains(&asm::CFINV));
        assert_eq!(unit.entries.len(), 2);
    }

    #[test]
    fn a_far_conditional_branch_goes_through_a_veneer() {
        // `jb 0x10; ret`, with 0x10 translated 8 MiB earlier in the cache.
        let mut code = vec![0x72, 0x0e];
        code.resize(0x11, 0xc3);
        let placed = |at| {
            translate(&code, 0, 0, at, 0, &|ip| (ip == 0x10).then_some(0))
                .expect("translates")
                .code
                .len()
        };
        // 8 MiB away costs exactly one extra `b`.
        assert_eq!(placed(1 << 21), placed(16) + 1);
    }

    #[test]
    fn a_unit_stops_at_its_limit() {
        let mut code = vec![0x90; UNIT_LIMIT + 10]; // `nop`s
        code.push(0xc3);
        let unit = translate(&code, 0, 0, 0, 0, &|_| None).expect("translates");
        assert_eq!(unit.entries.len(), UNIT_LIMIT);
    }
}
