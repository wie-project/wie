//! Discover what one entry point reaches, emit it in address order, and wire
//! the control flow.
//!
//! Anything outside the supported subset becomes an exit that names the
//! instruction, never an approximation.

use std::collections::{BTreeMap, BTreeSet};

use iced_x86::{Decoder, DecoderOptions, FlowControl, Instruction, Mnemonic, OpKind};
use thiserror::Error;

use super::asm::{self, Logic, Size};
use super::flags::{condition, live_flags, live_shadow_flags};
use super::{EXIT_LOOKUP, EXIT_UNSUPPORTED, TABLE_BITS, invalid_access};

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
/// arithmetic/logic forms, so they live in a register of their own. The two
/// bits are materialised from [`PRES`]/[`PTMP`] by the host when the guest
/// stops, not by the code that writes the flags.
pub(super) const FLAGS: u32 = 20;
/// The last flag-setting instruction's result, for the host to take `PF` from.
pub const PRES: u32 = 24;
/// `dst ^ src` of that instruction, whose bit 4 XOR the result's is `AF`.
pub const PTMP: u32 = 25;
/// Scratch for the address guard's bit test, and nothing else: every other
/// scratch is live across a memory operand somewhere (`imm` in `imul r, m, i`,
/// `tail` in the narrow forms), and a guard sits in front of the access.
pub(super) const GUARD: u32 = 23;
/// Scratch for a result that is not written back (`cmp`, `test`) or a
/// materialised immediate.
pub(super) const AUX: u32 = 21;
/// The guest's segment base (`gs_base`), for `fs:`/`gs:` operands. It is a
/// runtime value — the guest's TEB — so it cannot be folded into a
/// displacement.
pub(super) const SEG: u32 = 22;
/// Instructions in one unit, at most. It bounds translation time, and keeps
/// every unit well inside the 1 MiB that `b.cond` and `cbnz` reach.
const UNIT_LIMIT: usize = 2048;
/// Host words in one unit, at most. A guard branches to a fault stub at the end
/// of the unit, and `tbz` reaches 32 KiB: at 4 KiB a unit any length still
/// reaches its stubs, and the fall-through past the cap becomes a lookup.
const UNIT_WORDS: usize = 1024;

/// `WIE_VM_GUARD=1` tests every guest access for an address in the translator's
/// half before it runs. Off by default: see [`Emitter::guard`] for the cost.
pub(crate) fn guard_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("WIE_VM_GUARD").is_some())
}

/// `WIE_VM_UNIT` shrinks a unit for debugging. A fault inside translated code
/// names a *host* address, so there is no way to tell which guest instruction
/// formed the bad address; at a limit of one, the trace's last `enter` line is
/// that instruction.
fn unit_limit() -> usize {
    static LIMIT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        std::env::var("WIE_VM_UNIT")
            .ok()
            .and_then(|n| n.parse::<usize>().ok())
            .filter(|n| (1..=UNIT_LIMIT).contains(n))
            .unwrap_or(UNIT_LIMIT)
    })
}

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
    /// Virtual address one past this vCPU's shadow return stack: a `ret`
    /// whose `sp` has reached it has no pair to pop, and popping would fault.
    shadow_top: u64,
    /// Branches to patch: index in `code`, guest target.
    fixups: Vec<(usize, u64)>,
    /// Lookup misses to emit out of line: branch index, retry index.
    misses: Vec<(usize, usize)>,
    /// Guards to point at a fault stub: branch index, and the stub they need —
    /// the register the exit reports and its [`EXIT_INVALID_ACCESS`] immediate.
    guards: Vec<(usize, (Option<u32>, u16))>,
    /// Branches to an exit stub: branch index, and the (immediate, guest
    /// address) the stub will report. Used where the exit is not the whole
    /// instruction (`div`), so it cannot be emitted inline.
    pub(super) exits: Vec<(usize, (u16, u64))>,
    /// Constants to load from the pool at the end of the unit: the `ldr` site
    /// and the value. One pool word pair per distinct value, never executed.
    literals: Vec<(usize, u64)>,
    /// Instructions whose `PF`/`AF` a later one reads: only those pay for the
    /// shadow-register update (see [`live_shadow_flags`]).
    pub(super) shadow: BTreeSet<u64>,
    /// Guest address of the instruction being emitted, for that lookup.
    pub(super) ip: u64,
}

pub(super) fn unsupported(instr: &Instruction) -> TranslateError {
    TranslateError::Unsupported(
        instr.ip(),
        format!("{:?} {:?}", instr.mnemonic(), instr.code()),
    )
}

/// Where the translator reads guest code: copy the bytes at an address into
/// the buffer and return how many there are, zero when there is no code there.
/// Asked once per instruction, so a unit costs what it decodes and not what
/// surrounds it.
pub type Fetch<'a> = dyn Fn(u64, &mut [u8; 15]) -> usize + 'a;

/// Decode what is reachable from `entry` by direct control flow and is not
/// translated yet.
fn discover(
    fetch: &Fetch<'_>,
    entry: u64,
    known: &dyn Fn(u64) -> Option<usize>,
) -> Result<BTreeMap<u64, Instruction>, TranslateError> {
    let mut found = BTreeMap::new();
    let mut work = vec![entry];
    while let Some(ip) = work.pop() {
        // What is left over is looked up, like any untranslated target.
        if found.len() == unit_limit() {
            break;
        }
        if found.contains_key(&ip) || (ip != entry && known(ip).is_some()) {
            continue;
        }
        let mut buffer = [0; 15];
        let got = fetch(ip, &mut buffer);
        let Some(bytes) = buffer.get(..got).filter(|b| !b.is_empty()) else {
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

    pub(super) fn branch(&mut self, word: u32, target: u64) {
        self.fixups.push((self.code.len(), target));
        self.code.push(word);
    }

    fn exit(&mut self, kind: u16, guest: u64) {
        asm::mov_imm(&mut self.code, ADDR, guest);
        self.op(super::trap(kind));
    }

    /// Load 64-bit `value` into `rd` from the unit's literal pool: one word
    /// where [`asm::mov_imm`] needs three, and the pool word is never executed.
    pub(super) fn literal(&mut self, value: u64, rd: u32) {
        let site = self.code.len();
        self.op(asm::ldr_literal(rd));
        self.literals.push((site, value));
    }

    /// Fault on an access this register takes part in, before the access runs.
    ///
    /// Every address the guest may name has the top bit clear — the upper half
    /// is the translator's own memory ([`crate::vm::hv`]): code cache, lookup
    /// table, shadow stack, stubs. One test catches all of it, and it survives
    /// the folded `ldr [base, #disp]` forms because a displacement of 2^31
    /// cannot carry a top-bit-clear base into a top-bit-set address.
    ///
    /// `report` is the register holding the address the exit names: the
    /// effective address, or the base of a folded form (whose displacement is
    /// lost in the report).
    ///
    /// **Off unless `WIE_VM_GUARD=1`.** The test is two words and two µops in
    /// front of every access, and a kernel that is one access per instruction
    /// pays for it twice over: measured `alu` 1.00x → 1.36x, `sib` 1.01x →
    /// 1.33x, `bytes` 0.99x → 1.97x, `fib` 1.58x → 1.78x against Rosetta
    /// (`./scripts/vm.sh compare`). What it closes is a *leak* — the guest can
    /// read the code cache, the table and the shadow stack, all of which hold
    /// nothing but its own translations — and the escape it closes as well (a
    /// store into the shadow stack) is already caught by `XN` plus the wild
    /// return recovery. The structural fix is stage-1 permissions plus `PAN` and
    /// `LDTR`/`STTR`, which costs nothing per access; see plan §13.
    pub(super) fn guard(&mut self, report: Option<u32>, bytes: u32, load: bool) {
        if !guard_enabled() {
            return;
        }
        let test = report.unwrap_or(ADDR);
        // One branch, *not taken* when the address is fine: a taken branch
        // costs a fetch bubble on every access, which a kernel that is one
        // access per instruction pays for twice over (measured: `alu` 2.65x,
        // `bytes` 3.87x with the taken form on 2026-11-28). Its target is the
        // fault stub at the end of the unit, within `tbz`'s 32 KiB reach because
        // a unit stops at [`UNIT_WORDS`].
        self.op(asm::bitfield(
            true,
            asm::Bitfield::Unsigned,
            GUARD,
            test,
            63,
            63,
        ));
        let site = self.code.len();
        self.op(asm::cbnz(GUARD));
        self.guards
            .push((site, (report, invalid_access(bytes, !load))));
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
        self.literal(self.table, IMM);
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
        // From the pool: three words of `movz`/`movk` per `call` is most of what
        // makes `fib` 1.58x, and the constant never changes.
        self.literal(guest, IMM);
        self.guard(Some(RSP), 8, false);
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

    fn ret(&mut self, extra: u32) {
        // x16 = guest return address; (x30, x17) = the shadow pair.
        self.guard(Some(RSP), 8, true);
        self.op(asm::mem_post(Size::X, true, ADDR, RSP, 8));
        if extra != 0 {
            // The pop has already moved `rsp` by 8; `ret imm16` adds the rest.
            // It goes before the validation so the looked-up path sees the same
            // stack.
            self.op(asm::add_sub_imm(true, false, false, RSP, RSP, extra));
        }
        // A pop needs a pair under the stack's top. Past it — every unmatched
        // `ret` of an episode has walked `sp` onto the sentinel and then up —
        // the load would fault into the next slot's guard page and cost a host
        // round trip, which the host resolves by resetting `sp` and retrying:
        // the retried pop reads the sentinel pair, misses, and falls through
        // to the lookup below. Take that path directly when `sp` has reached
        // the top, so the storm of unmatched returns after a boundary costs
        // one lookup each instead of one fault each. `sp` stops at the top:
        // the skipped pop leaves it there, and a later `call` pushes under it
        // again.
        self.literal(self.shadow_top, IMM);
        // The *shadow stack's* `sp`, not the guest's: the pairs a `call` pushed
        // live there, and a guest `rsp` below the top (every guest's is, since
        // the shadow stack sits in the upper half) would say "pop" with nothing
        // under it and leak one pair per call until the stack filled and every
        // push faulted into the guard page.
        //
        // Two words instead of a `sub rd, rsp, rm`, because the shifted-
        // register form has no way to name `sp`: `add rd, sp, #0` reads it.
        self.op(asm::add_sub_imm(true, false, false, GUARD, 31, 0));
        self.op(asm::add_sub(true, true, false, GUARD, GUARD, IMM, 0));
        let no_pair = self.code.len();
        // `sp` and the top share their upper 32 bits — both are in this slot's
        // region, and the skipped pop keeps `sp` from rising past the top — so
        // the sign of the low half is the whole answer. Bit 63 is what a vCPU
        // with a sound `tbz` tests; this one tests bit 31 for any bit number
        // past 31 (see the `tbz_bit_63_is_not_tested` scenario), which is the
        // same answer here.
        self.op(asm::tbz(GUARD, 63));
        self.op(asm::pop_pair(LR, VALUE));
        // A pair that does not match the guest's own stack is looked up. `x17`
        // keeps the guest return address: the fault path needs it when the pair
        // was forged and `x30` does not point into the cache.
        self.op(asm::logic(true, Logic::Eor, AUX, VALUE, ADDR));
        let mismatch = self.code.len();
        self.op(asm::cbnz(AUX));
        // No range check on `x30` any more: every page of the upper half but the
        // code cache is mapped `XN` (see `hv::set_page`), so a forged return
        // address faults instead of running, and one that lands *inside* the
        // cache is a mid-unit entry the lookup table already allows.
        self.op(asm::RET);
        let lookup_at = self.code.len();
        self.lookup(false);
        for site in [mismatch, no_pair] {
            let offset = lookup_at as i64 - site as i64;
            self.code[site] = asm::patch(self.code[site], offset).unwrap_or(self.code[site]);
        }
    }

    /// [`Emitter::state`], in the shape of the other lowerings.
    fn state_forms(&mut self, instr: &Instruction, _: bool) -> Result<(), TranslateError> {
        self.state(instr)
    }

    /// [`Emitter::vector`], in the shape of the other lowerings.
    fn vector_forms(&mut self, instr: &Instruction, _: bool) -> Result<(), TranslateError> {
        self.vector(instr)
    }

    fn instruction(&mut self, instr: &Instruction, flags_live: bool) -> Result<(), TranslateError> {
        match instr.mnemonic() {
            Mnemonic::Nop => {}
            // A spinlock turns on this: a fallback here exited every turn.
            Mnemonic::Pause => self.op(asm::YIELD),
            // x86 ordering is already the machine's (`EnTSO`), which lets a
            // store pass a later load: that is what `mfence` forbids. `lfence`
            // and `sfence` order nothing that is not already ordered.
            Mnemonic::Mfence => self.op(asm::DMB_ISH),
            Mnemonic::Lfence | Mnemonic::Sfence => {}
            Mnemonic::Xadd => self.exchange_add(instr, flags_live)?,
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
            Mnemonic::Cdq | Mnemonic::Cqo => self.cdq(instr)?,
            Mnemonic::Xchg => self.xchg(instr)?,
            Mnemonic::Bswap => self.bswap(instr)?,
            Mnemonic::Cld | Mnemonic::Std => self.direction_flag(instr)?,
            Mnemonic::Adc | Mnemonic::Sbb => self.add_carry(instr, flags_live)?,
            Mnemonic::Imul if instr.op_count() == 1 => {
                self.imul_wide(instr, flags_live)?;
            }
            Mnemonic::Imul => self.imul(instr, flags_live)?,
            Mnemonic::Mul => self.mul_wide(instr, flags_live)?,
            Mnemonic::Div => self.divide(instr, false)?,
            Mnemonic::Idiv => self.divide(instr, true)?,
            Mnemonic::Cmpxchg => self.cmpxchg(instr, flags_live)?,
            Mnemonic::Lea => self.load_address(instr)?,
            Mnemonic::Push => self.push(instr)?,
            Mnemonic::Pop => self.pop(instr)?,
            Mnemonic::Shl | Mnemonic::Shr | Mnemonic::Sar => self.shift(instr, flags_live)?,
            Mnemonic::Rol | Mnemonic::Ror => self.rotate(instr, flags_live)?,
            Mnemonic::Bt | Mnemonic::Bts | Mnemonic::Btr | Mnemonic::Btc => {
                self.bit_test(instr, flags_live)?;
            }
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
            | Mnemonic::Psubb
            | Mnemonic::Psubw
            | Mnemonic::Psubd
            | Mnemonic::Psubq
            | Mnemonic::Pand
            | Mnemonic::Pandn
            | Mnemonic::Por
            | Mnemonic::Punpcklbw
            | Mnemonic::Punpckhbw
            | Mnemonic::Punpcklwd
            | Mnemonic::Punpckhwd
            | Mnemonic::Punpckldq
            | Mnemonic::Punpckhdq
            | Mnemonic::Punpcklqdq
            | Mnemonic::Punpckhqdq
            | Mnemonic::Pcmpeqb
            | Mnemonic::Pcmpeqw
            | Mnemonic::Pcmpeqd
            | Mnemonic::Packuswb
            | Mnemonic::Psllw
            | Mnemonic::Pslld
            | Mnemonic::Psllq
            | Mnemonic::Psrlw
            | Mnemonic::Psrld
            | Mnemonic::Psrlq
            | Mnemonic::Psraw
            | Mnemonic::Psrad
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
            | Mnemonic::Cvtsi2sd
            | Mnemonic::Pshufd
            | Mnemonic::Divss
            | Mnemonic::Movd
            | Mnemonic::Movq
            | Mnemonic::Movss
            | Mnemonic::Movhps
            | Mnemonic::Movlpd => self.sse(instr)?,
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
            Mnemonic::Ret if instr.op_count() == 0 => self.ret(0),
            // `ret imm16`: the pop, then the immediate off `rsp`. iced gives
            // this form one `Immediate16` operand, which is why the form above
            // did not match it and it went to the fallback.
            Mnemonic::Ret if instr.op_count() == 1 && instr.op0_kind() == OpKind::Immediate16 => {
                self.ret(u32::from(instr.immediate16()));
            }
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
/// lookup table's virtual address, `shadow_top` is the virtual address one past
/// this vCPU's shadow return stack, and `known` gives the cache offset of
/// instructions translated earlier.
///
/// The cache, table and shadow stack are per-vCPU, so a unit only ever runs on
/// the vCPU that translated it and a per-slot constant is safe to bake in.
pub fn translate(
    code: &[u8],
    base: u64,
    entry: u64,
    at: usize,
    table: u64,
    shadow_top: u64,
    known: &dyn Fn(u64) -> Option<usize>,
) -> Result<Unit, TranslateError> {
    translate_from(
        &|ip, out| {
            let from = ip
                .checked_sub(base)
                .and_then(|offset| usize::try_from(offset).ok())
                .and_then(|offset| code.get(offset..))
                .unwrap_or_default();
            let got = from.len().min(out.len());
            if let (Some(to), Some(from)) = (out.get_mut(..got), from.get(..got)) {
                to.copy_from_slice(from);
            }
            got
        },
        entry,
        at,
        table,
        shadow_top,
        known,
    )
}

/// Where a unit sits, and how its edges leave it: the placement arguments
/// [`translate`] and [`translate_from`] carry into [`emit_unit`].
struct Spec<'a> {
    /// The guest address the unit is entered at.
    entry: u64,
    /// Cache word offset the unit is placed at.
    at: usize,
    /// Virtual address of the direct-mapped lookup table.
    table: u64,
    /// Virtual address one past this vCPU's shadow return stack.
    shadow_top: u64,
    /// Cache word offset of a guest address translated earlier, if it was.
    known: &'a dyn Fn(u64) -> Option<usize>,
}

/// [`translate`] over code read on demand.
pub fn translate_from(
    fetch: &Fetch<'_>,
    entry: u64,
    at: usize,
    table: u64,
    shadow_top: u64,
    known: &dyn Fn(u64) -> Option<usize>,
) -> Result<Unit, TranslateError> {
    let instructions = discover(fetch, entry, known)?;
    let live = live_flags(&instructions);
    let shadow = live_shadow_flags(&instructions);
    let spec = Spec {
        entry,
        at,
        table,
        shadow_top,
        known,
    };
    let (unit, refused) = emit_unit(&instructions, &live, &shadow, &spec)?;
    if !refused {
        return Ok(unit);
    }
    // An instruction this unit hands to the fallback stops the guest with
    // `FLAGS` observable, and the analysis cannot see that coming. Nothing may
    // be dropped, so every write in the unit keeps the record: the unit is
    // exit-heavy by construction anyway, and paying one extra emission for it
    // is cheaper than never being able to trust the record.
    let everything = instructions.keys().copied().collect();
    Ok(emit_unit(&instructions, &live, &everything, &spec)?.0)
}

/// Emit one unit, and say whether any of it had to be handed to the fallback.
fn emit_unit(
    instructions: &BTreeMap<u64, Instruction>,
    live: &BTreeSet<u64>,
    shadow: &BTreeSet<u64>,
    spec: &Spec<'_>,
) -> Result<(Unit, bool), TranslateError> {
    let mut refused = false;
    let mut e = Emitter {
        code: Vec::new(),
        at: spec.at,
        table: spec.table,
        shadow_top: spec.shadow_top,
        fixups: Vec::new(),
        misses: Vec::new(),
        guards: Vec::new(),
        exits: Vec::new(),
        literals: Vec::new(),
        shadow: shadow.clone(),
        ip: spec.entry,
    };
    let mut bodies = BTreeMap::new();
    // The entry is the word the host jumps to, so its block is emitted first and
    // the rest follow in address order: a unit that runs out of its word budget
    // leaves later blocks to lookups, never the one it was asked to translate.
    let mut order: Vec<u64> = Vec::with_capacity(instructions.len());
    let mut ip = spec.entry;
    while let Some(instr) = instructions.get(&ip) {
        order.push(ip);
        if !falls_through(instr) {
            break;
        }
        ip = instr.next_ip();
    }
    let first: BTreeSet<u64> = order.iter().copied().collect();
    order.extend(
        instructions
            .keys()
            .copied()
            .filter(|ip| !first.contains(ip)),
    );
    let mut ordered = order.into_iter().peekable();
    while let Some(ip) = ordered.next() {
        let instr = &instructions[&ip];
        if e.code.len() >= UNIT_WORDS {
            // Long enough: what is left is looked up when reached, like a
            // target this unit does not hold. It keeps every guard's `tbz`
            // within reach of the fault stubs at the end.
            e.branch(asm::B, ip);
            break;
        }
        bodies.insert(ip, e.code.len());
        let start = (
            e.code.len(),
            e.fixups.len(),
            e.misses.len(),
            e.guards.len(),
            e.exits.len(),
        );
        e.ip = ip;
        // The first lowering that takes the instruction wins; each is tried
        // from a clean slate, with whatever the last one half-emitted dropped.
        let live_flags = live.contains(&ip);
        let mut lowered = false;
        for lower in [
            Emitter::instruction,
            Emitter::vector_forms,
            Emitter::general,
            Emitter::state_forms,
        ] {
            if lower(&mut e, instr, live_flags).is_ok() {
                lowered = true;
                break;
            }
            e.code.truncate(start.0);
            e.fixups.truncate(start.1);
            e.misses.truncate(start.2);
            e.guards.truncate(start.3);
            e.exits.truncate(start.4);
            e.literals.retain(|&(site, _)| site < start.0);
        }
        if !lowered {
            refused = true;
            e.exit(EXIT_UNSUPPORTED, ip);
        } else if falls_through(instr) {
            // The fall-through is usually the next one emitted. It is not when
            // it was translated earlier or instructions overlap.
            let next = instr.next_ip();
            if ordered.peek().is_none_or(|&following| following != next) {
                e.branch(asm::B, next);
            }
        }
    }

    // Targets neither here nor translated earlier are looked up when reached.
    let mut stubs = BTreeMap::new();
    for (index, target) in std::mem::take(&mut e.fixups) {
        let to = if let Some(&body) = bodies.get(&target) {
            body as i64
        } else if let Some(cached) = (spec.known)(target) {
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
    // One fault stub per register and access it reports: the address goes in
    // `x16` there, so a guarded site is a single branch.
    let mut faults = BTreeMap::new();
    for (index, key) in std::mem::take(&mut e.guards) {
        let stub = *faults.entry(key).or_insert_with(|| {
            let stub = e.code.len();
            if let Some(reg) = key.0 {
                e.op(asm::mov(true, ADDR, reg));
            }
            e.op(super::trap(key.1));
            stub
        });
        e.patch(index, stub as i64, spec.entry)?;
    }
    let mut exits = BTreeMap::new();
    for (index, key) in std::mem::take(&mut e.exits) {
        let stub = *exits.entry(key).or_insert_with(|| {
            let stub = e.code.len();
            asm::mov_imm(&mut e.code, ADDR, key.1);
            e.op(super::trap(key.0));
            stub
        });
        e.patch(index, stub as i64, spec.entry)?;
    }
    for (index, retry) in std::mem::take(&mut e.misses) {
        let stub = e.code.len();
        e.op(super::trap(EXIT_LOOKUP));
        let back = e.code.len();
        e.op(asm::B);
        e.patch(back, retry as i64, spec.entry)?;
        e.patch(index, stub as i64, spec.entry)?;
    }

    // The pool, last and never fallen into: a literal load is PC-relative and
    // must be 8-byte aligned, so the pool starts on an even word.
    if !e.literals.is_empty() {
        if e.code.len() % 2 == 1 {
            e.op(asm::NOP);
        }
        let mut pool = BTreeMap::new();
        for (site, value) in std::mem::take(&mut e.literals) {
            let slot = *pool.entry(value).or_insert_with(|| {
                let slot = e.code.len();
                e.op(value as u32);
                e.op((value >> 32) as u32);
                slot
            });
            e.patch(site, slot as i64, spec.entry)?;
        }
    }

    Ok((
        Unit {
            entries: bodies.iter().map(|(&ip, &i)| (ip, spec.at + i)).collect(),
            code: e.code,
        },
        refused,
    ))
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
        translate(code, 0, 0, 0, 0, 0, &|_| None)
            .expect("translates")
            .code
    }

    #[test]
    fn unsupported_instructions_become_exits() {
        // `syscall; ret`: nothing in user mode on Windows reaches it this way,
        // and no backend runs it.
        let code = unit(&[0x0f, 0x05, 0xc3]);
        assert!(code.contains(&crate::a64::trap(EXIT_UNSUPPORTED)));
    }

    #[test]
    fn parity_branches_are_translated() {
        // `cmp eax, eax; jp +0; ret`: `NZCV` has no parity, the record does.
        let code = unit(&[0x39, 0xc0, 0x7a, 0x00, 0xc3]);
        assert!(!code.contains(&crate::a64::trap(EXIT_UNSUPPORTED)));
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
            translate(&code, 0, 0, 100, 0, 0, &|ip| (ip == 0x10).then_some(7)).expect("translates");
        assert!(unit.code.contains(&asm::CFINV));
        assert_eq!(unit.entries.len(), 2);
    }

    #[test]
    fn a_far_conditional_branch_goes_through_a_veneer() {
        // `jb 0x10; ret`, with 0x10 translated 8 MiB earlier in the cache.
        let mut code = vec![0x72, 0x0e];
        code.resize(0x11, 0xc3);
        // Counted, not measured as a length: the literal pool pads the unit to
        // an even word, so the total grows by two when the veneer makes it odd.
        let branches = |at| {
            translate(&code, 0, 0, at, 0, 0, &|ip| (ip == 0x10).then_some(0))
                .expect("translates")
                .code
                .iter()
                .filter(|&&word| word & 0x7C00_0000 == asm::B)
                .count()
        };
        // 8 MiB away costs exactly one extra `b`.
        assert_eq!(branches(1 << 21), branches(16) + 1);
    }

    #[test]
    fn a_write_before_a_memory_operand_keeps_the_record() {
        // `add eax,ecx; mov rax,[rbx]; add ebx,edx; ret`: the first `add`'s
        // `PF`/`AF` are overwritten before anything reads them in this unit, but
        // the load can fault and the host reads `FLAGS` there, so the record has
        // to describe the first `add` when it does.
        let code = [0x01, 0xc8, 0x48, 0x8b, 0x03, 0x01, 0xd3, 0xc3];
        let fetch = |ip: u64, out: &mut [u8; 15]| {
            let from = &code[usize::try_from(ip).expect("fits").min(code.len())..];
            let got = from.len().min(15);
            out[..got].copy_from_slice(&from[..got]);
            got
        };
        let instructions = discover(&fetch, 0, &|_| None).expect("decodes");
        assert!(live_shadow_flags(&instructions).contains(&0));
    }

    #[test]
    fn a_unit_always_holds_its_entry() {
        // A backward `call` whose callee fills the word budget before the
        // entry's own block is reached: the entry used to be dropped from the
        // unit, and the host then had no word to jump to.
        let mut code = Vec::new();
        for _ in 0..400 {
            code.extend_from_slice(&[0x48, 0x01, 0xc8, 0x74, 0x00]); // add rax,rcx; jz next
        }
        code.push(0xc3); // the callee's `ret`
        code.resize(0x800, 0x90);
        code.push(0xe8); // `call 0`
        code.extend_from_slice(&(-0x805_i32).to_le_bytes());
        code.push(0xc3);
        let unit = translate(&code, 0, 0x800, 0, 0, 0, &|_| None).expect("translates");
        assert!(unit.entries.iter().any(|&(ip, _)| ip == 0x800));
    }

    #[test]
    fn the_accumulator_sign_lands_in_rdx() {
        let asr = |wide, imm| asm::bitfield(wide, asm::Bitfield::Signed, 2, 0, imm, imm);
        // `cdq; ret`, the first word of every 32-bit signed divide.
        assert!(unit(&[0x99, 0xc3]).contains(&asr(false, 31)));
        // `cqo; ret`
        assert!(unit(&[0x48, 0x99, 0xc3]).contains(&asr(true, 63)));
        // and neither is a fallback any more
        assert!(!unit(&[0x99, 0xc3]).contains(&crate::a64::trap(EXIT_UNSUPPORTED)));
        // `cwd` writes `dx` alone and is translated too.
        assert!(!unit(&[0x66, 0x99, 0xc3]).contains(&crate::a64::trap(EXIT_UNSUPPORTED)));
    }

    #[test]
    fn bswap_is_a_single_rev() {
        // `bswap eax; ret`: the W form of `rev` zero-extends, which is the
        // whole of the 32-bit guest instruction.
        assert!(unit(&[0x0f, 0xc8, 0xc3]).contains(&asm::rev(false, 0, 0)));
        // `bswap rax; ret`
        assert!(unit(&[0x48, 0x0f, 0xc8, 0xc3]).contains(&asm::rev(true, 0, 0)));
        // `bswap edx; ret` is translated, not refused.
        assert!(!unit(&[0x0f, 0xca, 0xc3]).contains(&crate::a64::trap(EXIT_UNSUPPORTED)));
    }

    #[test]
    fn a_unit_stops_at_its_limit() {
        let mut code = vec![0x90; UNIT_LIMIT + 10]; // `nop`s
        code.push(0xc3);
        let unit = translate(&code, 0, 0, 0, 0, 0, &|_| None).expect("translates");
        assert_eq!(unit.entries.len(), UNIT_LIMIT);
    }

    /// The spent-stack test before a `ret`'s pop reads the *shadow stack's*
    /// `sp`, not the guest's: `add x23, sp, #0` — `rn` 31 in the immediate
    /// form is `sp`, where the pair a `call` pushed lives. A test against the
    /// guest `rsp` never fires (the shadow stack sits in the upper half, every
    /// guest address below it), every pair leaks, and the stack fills until
    /// its pushes fault into the guard page.
    #[test]
    fn a_ret_tests_the_shadow_sp_before_its_pop() {
        // `add x23, sp, #0`, then `sub x23, x23, x19` (the loaded top).
        let from_sp = asm::add_sub_imm(true, false, false, GUARD, 31, 0);
        let minus_top = asm::add_sub(true, false, false, GUARD, GUARD, IMM, 0);
        let unit = unit(&[0xc3]);
        assert!(
            unit.contains(&from_sp),
            "no `add {GUARD}, sp, #0` in {unit:08x?}"
        );
        assert!(
            unit.contains(&minus_top),
            "no `sub {GUARD}, {GUARD}, top` in {unit:08x?}"
        );
    }
}
