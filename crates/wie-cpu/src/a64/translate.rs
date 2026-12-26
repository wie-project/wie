//! Discover what one entry point reaches, emit it in address order, and wire
//! the control flow.
//!
//! Anything outside the supported subset becomes an exit that names the
//! instruction, never an approximation.

use std::cell::Cell;

use iced_x86::{Code, Decoder, DecoderOptions, EncodingKind, Instruction, Mnemonic, OpKind};
use smallvec::{SmallVec, smallvec};
use thiserror::Error;

use super::asm::{self, Logic, Size};
#[cfg(test)]
use super::flags::live_shadow_flags;
use super::flags::{Facts, LiveFlags, SHADOW_BIT, analyze_flags, condition};
use super::{
    EXIT_LOOKUP, EXIT_UNSUPPORTED, TABLE_BITS, TRAP_BREAKPOINT, TRAP_ILLEGAL_INSTRUCTION,
    TRAP_STACK_BUFFER_OVERRUN, invalid_access, trap_exit,
};

pub(super) const RSP: u32 = 4;
/// Guest `rax` (the Win64 return-value register, and the syscall's SSN).
pub(super) const RAX: u32 = 0;
/// Guest `rcx` (the Win64 first argument, and the syscall stub's resume rip).
pub(super) const RCX: u32 = 1;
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
/// Instructions in one unit, at most. Sized to match [`UNIT_WORDS`] (~2.5–3.5
/// host words per guest instruction) so discovery and liveness do not process
/// hundreds of instructions that `emit_unit` immediately discards.
const UNIT_LIMIT: usize = 512;
/// Host words in one unit, at most. A guard branches to a fault stub at the end
/// of the unit, and `tbz` reaches 32 KiB: at 4 KiB a unit any length still
/// reaches its stubs, and the fall-through past the cap becomes a lookup.
const UNIT_WORDS: usize = 1024;

/// Pushes or pops translated as one, at most: every register but `rsp`, and
/// within reach of an unscaled access.
const STACK_RUN: usize = 15;

/// Software bounds guard is always off; EL0 `AP[1]` protects translator memory.
pub(crate) fn guard_enabled() -> bool {
    false
}

/// Maximum guest instructions discovered per translation unit.
fn unit_limit() -> usize {
    UNIT_LIMIT
}

#[derive(Debug, Error)]
pub enum TranslateError {
    /// Not a `String`: a lowering that does not take an instruction says so with
    /// this, and the next one is tried.
    #[error("unsupported at {0:#x}: {1:?} {2:?}")]
    Unsupported(u64, Mnemonic, Code),
    #[error("address {0:#x} is outside the code")]
    OutOfRange(u64),
}

/// The guest bytes a unit was decoded from: every discovered instruction's, the
/// ones past the word budget too, because the flag analysis read those.
#[derive(Default)]
pub struct Source {
    /// Address and length of each run, in the order `bytes` holds them.
    runs: Vec<(u64, u32)>,
    bytes: Vec<u8>,
    /// An instruction did not decode, which can depend on how many bytes there
    /// were to read and not only on the ones kept here.
    partial: bool,
}

impl Source {
    fn push(&mut self, ip: u64, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
        let len = bytes.len() as u32;
        match self.runs.last_mut() {
            Some((start, run)) if start.wrapping_add(u64::from(*run)) == ip => *run += len,
            _ => self.runs.push((ip, len)),
        }
    }

    /// Whether these bytes decide the unit, so that finding them again is
    /// reason enough to run its words.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        !self.partial
    }

    /// The address and length of each run, and the bytes of all of them.
    #[must_use]
    pub fn parts(&self) -> (&[(u64, u32)], &[u8]) {
        (&self.runs, &self.bytes)
    }
}

/// Code for one unit, to be placed `at` words into the cache.
#[derive(Default)]
pub struct Unit {
    pub code: Vec<u32>,
    /// Guest address and cache word offset of every instruction.
    pub entries: Vec<(u64, usize)>,
    /// The guest bytes the instructions were decoded from, `[first, end)`.
    ///
    /// Not the entries widened: an instruction's bytes begin at its address and
    /// run past it, so a unit whose last instruction sits at the end of a page
    /// was also compiled from the page after it. That page has to be treated as
    /// code — write-protected while these words are live, and dropped with them
    /// when a store to it is what changed — so the range that says what this
    /// unit is made of is the bytes, not the addresses the host jumps to.
    pub span: (u64, u64),
    /// `(target_guest_ip, cache word)` for every direct branch this unit
    /// compiled into a translation that already existed: the word holds the
    /// branch itself, so the engine can point it somewhere else when those
    /// words are recycled or dropped. A conditional branch that could not reach
    /// is recorded through its veneer — the word that actually holds the `b`.
    pub cross_sites: SmallVec<[(u64, usize); 8]>,
    /// `(target_guest_ip, stub_abs_word)` for each direct-branch lookup stub
    /// emitted at the end of this unit. Once `target_guest_ip` is translated,
    /// overwriting `stub_abs_word` with `b target_word` turns the lookup into a
    /// single direct branch.
    pub patch_sites: SmallVec<[(u64, usize); 8]>,
    /// What the unit was decoded from.
    pub source: Source,
}

type GuardFixup = (usize, (Option<u32>, u16));

pub(super) struct Emitter {
    pub(super) code: Vec<u32>,
    /// Cache word offset of `code[0]`.
    at: usize,
    /// Branches to patch: index in `code`, guest target.
    fixups: SmallVec<[(usize, u64); 32]>,
    /// Lookup misses to emit out of line: branch index, retry index.
    misses: SmallVec<[(usize, usize); 8]>,
    /// Guards to point at a fault stub: branch index, and the stub they need —
    /// the register the exit reports and its [`EXIT_INVALID_ACCESS`] immediate.
    guards: SmallVec<[GuardFixup; 8]>,
    /// Branches to an exit stub: branch index, and the (immediate, guest
    /// address) the stub will report. Used where the exit is not the whole
    /// instruction (`div`), so it cannot be emitted inline.
    pub(super) exits: SmallVec<[(usize, (u16, u64)); 4]>,
    /// Constants to load from the pool at the end of the unit: the `ldr` site
    /// and the value. One pool word pair per distinct value, never executed.
    literals: SmallVec<[(usize, u64); 16]>,
    /// Whether the instruction currently being emitted has live `PF`/`AF`
    /// shadow flags (set per instruction from `analyze_flags`).
    shadow_is_live: bool,
    /// Guest address of the instruction being emitted.
    pub(super) ip: u64,
}

thread_local! {
    /// Which NEON register each `xmm` number of the instruction being lowered
    /// names. `None` is the identity. [`Emitter::vex_forms`] lowers a VEX form
    /// as its legacy SSE twin on placeholder registers and points them at
    /// whatever holds the operands: a guest register, a scratch register, or
    /// the loaded upper half of a `ymm`.
    static XMM_ALIAS: Cell<Option<[u8; 16]>> = const { Cell::new(None) };
}

/// The NEON register `xmm{n}` stands for in the instruction being lowered.
pub(super) fn alias_xmm(n: u32) -> u32 {
    XMM_ALIAS.with(|map| {
        map.get()
            .map_or(n, |table| u32::from(table[(n & 15) as usize]))
    })
}

/// Holds an alias table for as long as it lives.
pub(super) struct XmmAlias;

impl XmmAlias {
    pub(super) fn set(table: [u8; 16]) -> Self {
        XMM_ALIAS.with(|map| map.set(Some(table)));
        Self
    }
}

impl Drop for XmmAlias {
    fn drop(&mut self) {
        XMM_ALIAS.with(|map| map.set(None));
    }
}

pub(super) fn unsupported(instr: &Instruction) -> TranslateError {
    TranslateError::Unsupported(instr.ip(), instr.mnemonic(), instr.code())
}

/// Bytes a [`Fetch`] hands over at most.
pub const FETCH_BYTES: usize = 256;
/// The longest x86 instruction. A decoder that has this many bytes left decodes
/// what it would with more.
const LONGEST: usize = 15;

/// Where the translator reads guest code: copy the bytes at an address into
/// the buffer and return how many there are, zero when there is no code there.
///
/// At least 15 unless the code ends before. More only where that asks nothing
/// else of the source: the ones past the instruction at the address may never
/// be decoded.
pub type Fetch<'a> = dyn Fn(u64, &mut [u8; FETCH_BYTES]) -> usize + 'a;

/// A decoded instruction, and what is asked about it more than once.
#[derive(Clone, Copy)]
pub(super) struct Insn {
    pub(super) instr: Instruction,
    pub(super) facts: Facts,
}

impl Insn {
    fn ip(&self) -> u64 {
        self.instr.ip()
    }
}

/// Slots of an [`Index`]: at least twice [`UNIT_LIMIT`], and a power of two.
const INDEX_SLOTS: usize = 1024;

/// Finds an instruction of a unit by its address: an open hash table of places
/// in the list of instructions, plus one. A unit is small enough for one that
/// never grows and is no allocation.
struct Index([u16; INDEX_SLOTS]);

impl Index {
    /// The slot that has `ip`, or the empty one where it would go.
    fn slot(&self, insns: &[Insn], ip: u64) -> usize {
        const { assert!(INDEX_SLOTS >= 2 * UNIT_LIMIT && INDEX_SLOTS.is_power_of_two()) };
        let hash = ip.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - INDEX_SLOTS.ilog2());
        let mut slot = hash as usize;
        while let Some(at) = usize::from(self.0[slot]).checked_sub(1)
            && insns[at].ip() != ip
        {
            slot = (slot + 1) % INDEX_SLOTS;
        }
        slot
    }

    fn find(&self, insns: &[Insn], ip: u64) -> Option<usize> {
        usize::from(self.0[self.slot(insns, ip)]).checked_sub(1)
    }

    /// Of all of `insns`, whose addresses differ.
    fn of(insns: &[Insn]) -> Self {
        let mut index = Self([0; INDEX_SLOTS]);
        for (at, insn) in insns.iter().enumerate() {
            let slot = index.slot(insns, insn.ip());
            index.0[slot] = at as u16 + 1;
        }
        index
    }
}

/// Discovered instructions sorted by guest address, with an O(1) IP → index map.
pub(super) struct Discovered {
    pub(super) insns: Vec<Insn>,
    index: Index,
    /// Where its direct branches and calls go.
    targets: SmallVec<[u64; 64]>,
    source: Source,
}

impl Discovered {
    /// The place in `insns` of the instruction at `ip`.
    pub(super) fn find(&self, ip: u64) -> Option<usize> {
        self.index.find(&self.insns, ip)
    }

    /// The place of the instruction behind the one at `at`, which is nearly
    /// always the next one.
    pub(super) fn after(&self, at: usize) -> Option<usize> {
        let ip = self.insns[at].instr.next_ip();
        match self.insns.get(at + 1) {
            Some(next) if next.ip() == ip => Some(at + 1),
            _ => self.find(ip),
        }
    }
}

/// `insns` in address order. `runs` are the places where a straight piece of
/// them starts, whose addresses ascend.
fn in_order(insns: Vec<Insn>, runs: &[usize]) -> Vec<Insn> {
    if insns.is_sorted_by_key(Insn::ip) {
        return insns;
    }
    let ends = runs.iter().skip(1).copied().chain([insns.len()]);
    let mut pieces: SmallVec<[&[Insn]; 64]> = runs
        .iter()
        .zip(ends)
        .filter_map(|(&first, end)| insns.get(first..end))
        .collect();
    pieces.sort_unstable_by_key(|piece| piece.first().map(Insn::ip));
    let mut sorted = pieces.concat();
    // Two pieces that overlap: the guest jumps into the middle of instructions.
    if !sorted.is_sorted_by_key(Insn::ip) {
        sorted.sort_unstable_by_key(Insn::ip);
    }
    sorted
}

/// Decode what is reachable from `entry` by direct control flow and is not
/// translated yet. A `shared` unit leaves a callee to a unit of its own, which
/// every caller's vCPU can then find, instead of repeating it in each caller.
fn discover(
    fetch: &Fetch<'_>,
    entry: u64,
    shared: bool,
    known: &dyn Fn(u64) -> Option<usize>,
) -> Result<Discovered, TranslateError> {
    let limit = unit_limit();
    let mut insns: Vec<Insn> = Vec::with_capacity(limit);
    let mut index = Index([0; INDEX_SLOTS]);
    let mut runs: SmallVec<[usize; 64]> = SmallVec::new();
    let mut work: SmallVec<[u64; 64]> = smallvec![entry];
    let mut targets = SmallVec::new();
    let mut source = Source::default();
    let mut buffer = [0; FETCH_BYTES];
    while let Some(start) = work.pop() {
        // What is left over is looked up, like any untranslated target.
        if insns.len() == limit {
            break;
        }
        let mut slot = index.slot(&insns, start);
        if index.0[slot] != 0 || (start != entry && known(start).is_some()) {
            continue;
        }
        let got = fetch(start, &mut buffer);
        let Some(bytes) = buffer.get(..got).filter(|b| !b.is_empty()) else {
            // A branch out of the image is looked up when it is taken.
            if start == entry {
                return Err(TranslateError::OutOfRange(start));
            }
            continue;
        };
        runs.push(insns.len());
        // Straight on from `start`, as far as the bytes go.
        let mut decoder = Decoder::with_ip(64, bytes, start, DecoderOptions::NONE);
        loop {
            let mut instr = Instruction::default();
            decoder.decode_out(&mut instr);
            let facts = Facts::of(&instr);
            insns.push(Insn { instr, facts });
            source.partial |= instr.is_invalid();
            if facts.has(Facts::DIRECT) {
                let target = instr.near_branch_target();
                targets.push(target);
                if !shared || facts.has(Facts::JUMPS) {
                    work.push(target);
                }
            }
            let ip = instr.next_ip();
            index.0[slot] = insns.len() as u16;
            if !facts.has(Facts::DECODE_ON) {
                break;
            }
            if insns.len() == limit || bytes.len() - decoder.position() < LONGEST {
                work.push(ip);
                break;
            }
            slot = index.slot(&insns, ip);
            if index.0[slot] != 0 || known(ip).is_some() {
                break;
            }
        }
        source.push(start, bytes.get(..decoder.position()).unwrap_or(bytes));
    }
    let insns = in_order(insns, &runs);
    Ok(Discovered {
        index: Index::of(&insns),
        insns,
        targets,
        source,
    })
}

impl Emitter {
    pub(super) fn shadow_live(&self) -> bool {
        self.shadow_is_live
    }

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
    /// Where the emission buffers stand, so a lowering that fails half way can
    /// be undone.
    pub(super) fn mark(&self) -> [usize; 5] {
        [
            self.code.len(),
            self.fixups.len(),
            self.misses.len(),
            self.guards.len(),
            self.exits.len(),
        ]
    }

    /// Drop everything emitted since `mark`.
    pub(super) fn rewind(&mut self, mark: [usize; 5]) {
        self.code.truncate(mark[0]);
        self.fixups.truncate(mark[1]);
        self.misses.truncate(mark[2]);
        self.guards.truncate(mark[3]);
        self.exits.truncate(mark[4]);
        self.drop_literals(mark[0]);
    }

    /// Forget the literals loaded at word `from` or behind it.
    fn drop_literals(&mut self, from: usize) {
        while self.literals.last().is_some_and(|&(site, _)| site >= from) {
            self.literals.pop();
        }
    }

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
        self.literal(super::LOOKUP_TABLE, IMM);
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
        // Peek the top shadow pair without advancing `sp` yet. At the sentinel
        // slot (`shadow_top - 16`), `x17` holds `u64::MAX`, which never matches
        // a valid guest return address, so an unmatched `ret` branches straight
        // to `lookup` without moving `sp` past the sentinel or touching the
        // guard page. `sp` advances only on a confirmed match.
        self.op(asm::load_pair(LR, VALUE, asm::ZR));
        // A pair that does not match the guest's own stack is looked up. `x17`
        // keeps the guest return address: the fault path needs it when the pair
        // was forged and `x30` does not point into the cache.
        self.op(asm::logic(true, Logic::Eor, AUX, VALUE, ADDR));
        let mismatch = self.code.len();
        self.op(asm::cbnz(AUX));
        self.op(asm::add_sub_imm(true, false, false, asm::ZR, asm::ZR, 16));
        // No range check on `x30` any more: every page of the upper half but the
        // code cache is mapped `XN` (see `hv::set_page`), so a forged return
        // address faults instead of running, and one that lands *inside* the
        // cache is a mid-unit entry the lookup table already allows.
        self.op(asm::RET);
        let lookup_at = self.code.len();
        self.lookup(false);
        let offset = lookup_at as i64 - mismatch as i64;
        self.code[mismatch] =
            asm::patch(self.code[mismatch], offset).unwrap_or(self.code[mismatch]);
    }

    /// [`Emitter::state`], in the shape of the other lowerings.
    fn state_forms(&mut self, instr: &Instruction, _: LiveFlags) -> Result<(), TranslateError> {
        self.state(instr)
    }

    /// [`Emitter::vector`], falling back to [`Emitter::sse_ext`] and [`Emitter::crypto`].
    pub(super) fn vector_forms(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        self.vector(instr)
            .or_else(|_| self.sse_ext(instr, flags_live))
            .or_else(|_| self.crypto(instr))
    }

    /// [`Emitter::general`], bridging `LiveFlags` to the general lowering's `bool`.
    fn general_forms(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        self.general(instr, flags_live.any())
    }

    pub(super) fn instruction(
        &mut self,
        instr: &Instruction,
        flags_live: LiveFlags,
    ) -> Result<(), TranslateError> {
        // Before the mnemonic match: `movd`, `movq` and `punpckhdq` are SSE's
        // names too.
        if Facts::of(instr).is_mmx() {
            return self.mmx(instr, flags_live);
        }
        match instr.mnemonic() {
            Mnemonic::Nop | Mnemonic::Reservednop => {}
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
            Mnemonic::Cmpxchg16b => self.cmpxchg16b(instr, flags_live)?,
            Mnemonic::Cmpxchg8b => self.cmpxchg8b(instr, flags_live)?,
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
            | Mnemonic::Movntps
            | Mnemonic::Movntpd
            | Mnemonic::Movntdq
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
            // Traps: raised where they stand, so the guest's handlers see the
            // faulting address. `int 0x29` is the one that is not a coding
            // error — it is `__fastfail`, which the CRT's stack-cookie report
            // and Qt's `qFatal` use to abort the process — so it carries its
            // own reason and reaches SEH as a stack buffer overrun.
            Mnemonic::Ud0 | Mnemonic::Ud1 | Mnemonic::Ud2 => {
                self.exit(trap_exit(TRAP_ILLEGAL_INSTRUCTION), instr.ip());
            }
            Mnemonic::Int3 => self.exit(trap_exit(TRAP_BREAKPOINT), instr.ip()),
            Mnemonic::Int => {
                let reason = if instr.immediate8() == 0x29 {
                    TRAP_STACK_BUFFER_OVERRUN
                } else {
                    TRAP_ILLEGAL_INSTRUCTION
                };
                self.exit(trap_exit(reason), instr.ip());
            }
            Mnemonic::Loop
            | Mnemonic::Loope
            | Mnemonic::Loopne
            | Mnemonic::Jrcxz
            | Mnemonic::Jecxz => self.counted_branch(instr)?,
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

/// Translate the unit at guest address `entry`, to be placed `at` words into
/// the cache. `code` holds the guest bytes from address `base`, and `known` gives
/// the cache offset of instructions translated earlier.
///
/// The unit may branch straight into those, so it belongs to that place in that
/// cache; [`translate_shared`] is the other kind.
pub fn translate(
    code: &[u8],
    base: u64,
    entry: u64,
    at: usize,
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
        known,
    )
}

/// Where a unit sits, and how its edges leave it: the placement arguments
/// [`translate`] and [`translate_from`] carry into [`emit_unit`].
struct Spec<'a> {
    /// The guest address the unit is entered at.
    entry: u64,
    /// Emitted by [`translate_shared`].
    shared: bool,
    /// Cache word offset the unit is placed at.
    at: usize,
    /// Cache word offset of a guest address translated earlier, if it was.
    known: &'a dyn Fn(u64) -> Option<usize>,
}

/// [`translate`] over code read on demand.
pub fn translate_from(
    fetch: &Fetch<'_>,
    entry: u64,
    at: usize,
    known: &dyn Fn(u64) -> Option<usize>,
) -> Result<Unit, TranslateError> {
    let discovered = discover(fetch, entry, false, known)?;
    let spec = Spec {
        entry,
        shared: false,
        at,
        known,
    };
    emit(discovered, &spec)
}

/// [`translate_from`] for a unit that can be placed anywhere: it names no other
/// translation, its word offsets count from its own start, and it is an even
/// number of words long, so units placed back to back keep their pools aligned.
///
/// Discovery ends at the addresses `stop` holds for, the ones the caller has
/// translated: without that, units repeat each other, which cost three times
/// what sharing them saves. Another guest process has other translations, but which
/// addresses were left out only shapes the unit: each has a stub, and the
/// engine must link the stub whenever its target has a translation.
pub fn translate_shared(
    fetch: &Fetch<'_>,
    entry: u64,
    stop: &dyn Fn(u64) -> bool,
) -> Result<Unit, TranslateError> {
    let discovered = discover(fetch, entry, true, &|ip| stop(ip).then_some(0))?;
    let spec = Spec {
        entry,
        shared: true,
        at: 0,
        known: &|_| None,
    };
    let mut unit = emit(discovered, &spec)?;
    if unit.code.len() % 2 == 1 {
        unit.code.push(asm::NOP);
    }
    Ok(unit)
}

fn emit(discovered: Discovered, spec: &Spec<'_>) -> Result<Unit, TranslateError> {
    let liveness = analyze_flags(&discovered);
    let (mut unit, refused) = emit_unit(&discovered, &liveness, false, spec)?;
    // An instruction this unit hands to the fallback stops the guest with
    // `FLAGS` observable, and the analysis cannot see that coming. Nothing may
    // be dropped, so every write in the unit keeps the record: the unit is
    // exit-heavy by construction anyway, and paying one extra emission for it
    // is cheaper than never being able to trust the record.
    if refused {
        unit = emit_unit(&discovered, &liveness, true, spec)?.0;
    }
    unit.source = discovered.source;
    Ok(unit)
}

/// Try to fuse a register-only `cmp r, 0` / `test r, r` / `test r, #(1<<k)`
/// with a following `je`/`jne` into a single `cbz`/`cbnz`/`tbz`/`tbnz` when
/// all flags are dead after the branch.
fn fuse_branch(instr: &Instruction, jcc: &Instruction) -> Option<u32> {
    if !jcc.is_jcc_short_or_near() {
        return None;
    }
    let taken_on_nonzero = match jcc.condition_code() {
        iced_x86::ConditionCode::e => false,
        iced_x86::ConditionCode::ne => true,
        _ => return None,
    };
    if instr.op0_kind() != OpKind::Register {
        return None;
    }
    let reg = instr.op0_register();
    if super::int::is_high_byte(reg) {
        return None;
    }
    let r = reg.full_register().number() as u32;
    let size = reg.size();
    match instr.mnemonic() {
        Mnemonic::Test if instr.op1_kind() == OpKind::Register => {
            if instr.op1_register() == reg && (size == 4 || size == 8) {
                let wide = size == 8;
                return Some(if taken_on_nonzero {
                    asm::cbnz_sized(wide, r)
                } else {
                    asm::cbz_sized(wide, r)
                });
            }
            None
        }
        Mnemonic::Test if !matches!(instr.op1_kind(), OpKind::Register | OpKind::Memory) => {
            let width = size * 8;
            let mask = if width == 64 {
                u64::MAX
            } else {
                (1_u64 << width) - 1
            };
            let imm = instr.immediate(1) & mask;
            if imm.is_power_of_two() {
                let bit = imm.trailing_zeros();
                // Restrict to bits 0..32 (see `tbz_bit_63_is_not_tested`).
                if bit < 32 {
                    return Some(if taken_on_nonzero {
                        asm::tbnz(r, bit)
                    } else {
                        asm::tbz(r, bit)
                    });
                }
            }
            None
        }
        Mnemonic::Cmp
            if !matches!(instr.op1_kind(), OpKind::Register | OpKind::Memory)
                && (size == 4 || size == 8) =>
        {
            let wide = size == 8;
            let mask = if wide { u64::MAX } else { 0xffff_ffff };
            if instr.immediate(1) & mask == 0 {
                return Some(if taken_on_nonzero {
                    asm::cbnz_sized(wide, r)
                } else {
                    asm::cbz_sized(wide, r)
                });
            }
            None
        }
        _ => None,
    }
}

/// Where a unit has the words for a key it needs once: a unit has about ten of
/// them, for which looking through all is quicker than a hash map.
struct Few<K>(SmallVec<[(K, usize); 16]>);

impl<K> Default for Few<K> {
    fn default() -> Self {
        Self(SmallVec::new())
    }
}

impl<K: Copy + PartialEq> Few<K> {
    /// The word for `key`, which `emit` puts somewhere if it is the first time.
    fn get_or(&mut self, key: K, emit: impl FnOnce() -> usize) -> usize {
        if let Some(&(_, word)) = self.0.iter().find(|(held, _)| *held == key) {
            return word;
        }
        let word = emit();
        self.0.push((key, word));
        word
    }
}

/// Whether `word` is a direct `b` or `bl`: the only branches whose destination
/// can be rewritten without changing what the branch does. Used where a branch
/// into a translation has to be repointable — see `Unit::cross_sites`.
fn unconditional(word: u32) -> bool {
    matches!(word >> 26, 0b000_101 | 0b100_101)
}

/// One of the lowerings an instruction is tried against, in the order
/// [`emit_unit`] picks for its encoding.
type Lowering = fn(&mut Emitter, &Instruction, LiveFlags) -> Result<(), TranslateError>;

/// Emit one unit, and say whether any of it had to be handed to the fallback.
fn emit_unit(
    discovered: &Discovered,
    liveness: &[u8],
    force_shadow: bool,
    spec: &Spec<'_>,
) -> Result<(Unit, bool), TranslateError> {
    let insns = &discovered.insns;
    let mut refused = false;
    let mut e = Emitter {
        code: Vec::with_capacity((insns.len() * 3).min(UNIT_WORDS + 128)),
        at: spec.at,
        fixups: SmallVec::new(),
        misses: SmallVec::new(),
        guards: SmallVec::new(),
        exits: SmallVec::new(),
        literals: SmallVec::new(),
        shadow_is_live: false,
        ip: spec.entry,
    };
    // The first word of each instruction emitted.
    let mut bodies: Vec<Option<u32>> = vec![None; insns.len()];
    // The bytes of the instructions emitted so far: wider than `bodies`' keys,
    // because an address's instruction runs past it, and a fused pair emits one
    // branch from two instructions' bytes.
    let mut span = (spec.entry, spec.entry);
    // The entry is the word the host jumps to, so its block is emitted first and
    // the rest follow in address order: a unit that runs out of its word budget
    // leaves later blocks to lookups, never the one it was asked to translate.
    let mut order = Vec::with_capacity(insns.len());
    let mut first = vec![false; insns.len()];
    let mut at = discovered.find(spec.entry);
    while let Some(idx) = at {
        order.push(idx);
        first[idx] = true;
        at = insns[idx]
            .facts
            .has(Facts::FALLS_THROUGH)
            .then(|| discovered.after(idx))
            .flatten();
    }
    for (idx, &in_first) in first.iter().enumerate() {
        if !in_first {
            order.push(idx);
        }
    }
    // Mark intra-unit branch targets so peephole fusion never skips an
    // instruction that another branch can jump to directly.
    let mut is_target = vec![false; insns.len()];
    for &target in &discovered.targets {
        if let Some(at) = discovered.find(target) {
            is_target[at] = true;
        }
    }
    let mut ordered = order.into_iter().peekable();
    while let Some(idx) = ordered.next() {
        let Insn { ref instr, facts } = insns[idx];
        let ip = instr.ip();
        if e.code.len() >= UNIT_WORDS {
            // Long enough: what is left is looked up when reached, like a
            // target this unit does not hold. It keeps every guard's `tbz`
            // within reach of the fault stubs at the end.
            e.branch(asm::B, ip);
            break;
        }
        bodies[idx] = Some(e.code.len() as u32);
        span = (span.0.min(ip), span.1.max(instr.next_ip()));
        // Peephole: fuse `cmp r, 0` / `test r, r` / `test r, #(1<<k)` + `je`/`jne`
        // into a single `cbz`/`cbnz`/`tbz`/`tbnz` when all flags are dead after `jcc`.
        if facts.has(Facts::COMPARES)
            && !force_shadow
            && let Some(&next_idx) = ordered.peek()
            && !is_target[next_idx]
            && liveness[next_idx] == 0
            && insns[next_idx].ip() == instr.next_ip()
            && let Some(fused) = fuse_branch(instr, &insns[next_idx].instr)
        {
            ordered.next();
            let jcc = &insns[next_idx].instr;
            span.1 = span.1.max(jcc.next_ip());
            e.branch(fused, jcc.near_branch_target());
            let next = jcc.next_ip();
            if ordered
                .peek()
                .is_none_or(|&following| insns[following].ip() != next)
            {
                e.branch(asm::B, next);
            }
            continue;
        }
        if let Some((push, reg)) = super::int::stack_move(instr) {
            let mut regs: SmallVec<[u32; STACK_RUN]> = smallvec![reg];
            let mut next = instr.next_ip();
            while regs.len() < STACK_RUN
                && let Some(&at) = ordered.peek()
                && !is_target[at]
                && insns[at].ip() == next
                && let Some((same, reg)) = super::int::stack_move(&insns[at].instr)
                && same == push
                // `ldp` cannot load one register twice.
                && (push || !regs.contains(&reg))
            {
                regs.push(reg);
                next = insns[at].instr.next_ip();
                ordered.next();
            }
            if regs.len() > 1 {
                span.1 = span.1.max(next);
                e.stack_run(push, &regs);
                if ordered
                    .peek()
                    .is_none_or(|&following| insns[following].ip() != next)
                {
                    e.branch(asm::B, next);
                }
                continue;
            }
        }
        let start = (
            e.code.len(),
            e.fixups.len(),
            e.misses.len(),
            e.guards.len(),
            e.exits.len(),
        );
        e.ip = ip;
        let packed = liveness[idx];
        e.shadow_is_live = force_shadow || (packed & SHADOW_BIT != 0);
        // The first lowering that takes the instruction wins; each is tried
        // from a clean slate, with whatever the last one half-emitted dropped.
        let live_flags = LiveFlags::from_packed(packed);
        let mut lowered = false;
        // `vex_forms` refuses everything that is not VEX-encoded, so only a VEX
        // instruction tries it first; the encoder tells us before anything is
        // emitted.
        let vex = instr.code().encoding() == EncodingKind::VEX;
        let order: [Lowering; 5] = if vex {
            [
                Emitter::vex_forms,
                Emitter::instruction,
                Emitter::vector_forms,
                Emitter::general_forms,
                Emitter::state_forms,
            ]
        } else {
            [
                Emitter::instruction,
                Emitter::vex_forms,
                Emitter::vector_forms,
                Emitter::general_forms,
                Emitter::state_forms,
            ]
        };
        for lower in order {
            if lower(&mut e, instr, live_flags).is_ok() {
                lowered = true;
                break;
            }
            e.code.truncate(start.0);
            e.fixups.truncate(start.1);
            e.misses.truncate(start.2);
            e.guards.truncate(start.3);
            e.exits.truncate(start.4);
            e.drop_literals(start.0);
        }
        if !lowered {
            refused = true;
            e.exit(EXIT_UNSUPPORTED, ip);
        } else if facts.has(Facts::FALLS_THROUGH) {
            // The fall-through is usually the next one emitted. It is not when
            // it was translated earlier or instructions overlap.
            let next = instr.next_ip();
            if ordered
                .peek()
                .is_none_or(|&following| insns[following].ip() != next)
            {
                e.branch(asm::B, next);
            }
        }
    }

    // Targets neither here nor translated earlier are looked up when reached.
    let mut stubs = Few::default();
    let mut cross_sites: SmallVec<[(u64, usize); 8]> = SmallVec::new();
    for (index, target) in std::mem::take(&mut e.fixups) {
        let mut earlier = false;
        let to = if let Some(body) = discovered.find(target).and_then(|at| bodies[at]) {
            i64::from(body)
        } else if let Some(cached) = (spec.known)(target) {
            earlier = true;
            cached as i64 - e.at as i64
        } else {
            let stub = stubs.get_or(target, || {
                let stub = e.code.len();
                if spec.shared {
                    // The word the engine turns into a `b`, while other vCPUs
                    // may be fetching it: the architecture allows that for a
                    // `nop` and not for a `movz`.
                    e.op(asm::NOP);
                }
                asm::mov_imm(&mut e.code, ADDR, target);
                if spec.shared {
                    // The engine links this stub as soon as the target has a
                    // translation, so the table never knows more than it does.
                    e.op(super::trap(EXIT_LOOKUP));
                } else {
                    e.lookup(false);
                }
                stub
            });
            stub as i64
        };
        let mut site = index;
        // A branch into an older part of the cache may not reach — go through a
        // `b`, which spans 128 MiB — and a conditional one has to, even when it
        // reaches: the engine repoints a site by overwriting it, and a
        // conditional branch may not lose its condition. So a site it is told
        // about is always an unconditional `b`/`bl`, with the condition, if any,
        // left on the branch into the veneer.
        let direct = !earlier || unconditional(e.code[index]);
        if !direct || e.patch(index, to, target).is_err() {
            let veneer = e.code.len();
            e.op(asm::B);
            e.patch(veneer, to, target)?;
            e.patch(index, veneer as i64, target)?;
            site = veneer;
        }
        if earlier {
            cross_sites.push((target, spec.at + site));
        }
    }
    // One fault stub per register and access it reports: the address goes in
    // `x16` there, so a guarded site is a single branch.
    let mut faults = Few::default();
    for (index, key) in std::mem::take(&mut e.guards) {
        let stub = faults.get_or(key, || {
            let stub = e.code.len();
            if let Some(reg) = key.0 {
                e.op(asm::mov(true, ADDR, reg));
            }
            e.op(super::trap(key.1));
            stub
        });
        e.patch(index, stub as i64, spec.entry)?;
    }
    let mut exits = Few::default();
    for (index, key) in std::mem::take(&mut e.exits) {
        let stub = exits.get_or(key, || {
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
        let mut pool = Few::default();
        for (site, value) in std::mem::take(&mut e.literals) {
            let slot = pool.get_or(value, || {
                let slot = e.code.len();
                e.op(value as u32);
                e.op((value >> 32) as u32);
                slot
            });
            e.patch(site, slot as i64, spec.entry)?;
        }
    }

    let mut entries = Vec::with_capacity(insns.len());
    for (insn, body) in insns.iter().zip(bodies) {
        if let Some(body) = body {
            entries.push((insn.ip(), spec.at + body as usize));
        }
    }

    let patch_sites: SmallVec<[(u64, usize); 8]> = stubs
        .0
        .into_iter()
        .map(|(target, stub)| (target, spec.at + stub))
        .collect();

    Ok((
        Unit {
            entries,
            span,
            code: e.code,
            cross_sites,
            patch_sites,
            source: Source::default(),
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
        translate(code, 0, 0, 0, &|_| None)
            .expect("translates")
            .code
    }

    #[test]
    fn unsupported_instructions_become_exits() {
        // `sysenter; ret`: nothing in user mode on Windows reaches it this way,
        // and no backend runs it.
        let code = unit(&[0x0f, 0x34, 0xc3]);
        assert!(code.contains(&crate::a64::trap(EXIT_UNSUPPORTED)));
    }

    /// `syscall` leaves for the host, on the fake-API slot the SSN in `eax`
    /// names, and records the following address in `rcx` on the way.
    #[test]
    fn syscall_exits_on_the_ssn_slot() {
        let code = unit(&[0x0f, 0x05]);
        assert!(!code.contains(&crate::a64::trap(EXIT_UNSUPPORTED)));
        assert!(code.contains(&crate::a64::trap(EXIT_LOOKUP)));
        // `mov x16, slot(0)` then `add x16, x16, x17`: the slot window's base.
        let mut base = Vec::new();
        asm::mov_imm(&mut base, ADDR, crate::syscall::syscall_slot_va(0));
        assert!(
            code.windows(base.len()).any(|w| w == base.as_slice()),
            "the slot window base is materialised in x16"
        );
        // `mov rcx, 2`: the next instruction, which is where the session
        // resumes (the stub's `ret` then returns to the caller).
        let mut resume = Vec::new();
        asm::mov_imm(&mut resume, RCX, 2);
        assert!(
            code.windows(resume.len()).any(|w| w == resume.as_slice()),
            "rcx carries the post-syscall address"
        );
    }

    #[test]
    fn cmpxchg16b_is_one_caspal_that_keeps_the_other_flags() {
        // `lock cmpxchg16b [rcx]; ret` — `ret` reads every flag, so N, C and V
        // are restored around the ZF computation.
        let code = unit(&[0xf0, 0x48, 0x0f, 0xc7, 0x09, 0xc3]);
        assert!(!code.contains(&crate::a64::trap(EXIT_UNSUPPORTED)));
        assert!(code.contains(&asm::compare_swap_pair(ADDR, TAIL, AUX)));
        assert!(code.contains(&asm::rmif(AUX, 28, 0b1011)));
    }

    #[test]
    fn cmpxchg8b_is_one_casal() {
        // `lock cmpxchg8b [rcx]; ret`
        let code = unit(&[0xf0, 0x0f, 0xc7, 0x09, 0xc3]);
        assert!(!code.contains(&crate::a64::trap(EXIT_UNSUPPORTED)));
        assert!(code.contains(&asm::compare_swap(Size::X, VALUE, TAIL, ADDR)));
    }

    #[test]
    fn ud2_raises_where_it_stands() {
        let code = unit(&[0x90, 0x0f, 0x0b]);
        assert!(code.contains(&crate::a64::trap(crate::a64::EXIT_TRAP)));
        assert!(!code.contains(&crate::a64::trap(EXIT_UNSUPPORTED)));
    }

    /// Only a direct `b`/`bl` may be recorded as a site the engine repoints by
    /// overwriting: a conditional branch there would lose its condition, so the
    /// encoder is asked and everything else goes through a veneer.
    #[test]
    fn only_a_direct_branch_is_a_repointable_site() {
        assert!(unconditional(asm::B));
        assert!(unconditional(asm::BL));
        assert!(unconditional(crate::a64::branch_word(-8).unwrap()));
        // The conditional kinds a fixup can hold: `b.cond`, `cbz`, `tbz`.
        assert!(!unconditional(asm::b_cond(asm::Cond::Eq)));
        assert!(!unconditional(asm::cbnz(asm::ZR)));
        assert!(!unconditional(asm::tbz(asm::ZR, 3)));
    }

    /// The three traps translate to a trap exit instad of the interpreter
    /// fallback, each with the exception the reference interpreter reports:
    /// `int 0x29` is `__fastfail` (what Audacity's Qt aborts through), `int3`
    /// is a breakpoint, and every other `int imm8` is `#UD`.
    #[test]
    fn traps_exit_with_the_reference_interpreter_exception() {
        let cases: [(&str, &[u8], u16); 4] = [
            ("int 0x29", &[0xcd, 0x29], TRAP_STACK_BUFFER_OVERRUN),
            ("int3", &[0xcc], TRAP_BREAKPOINT),
            // `cd 03` is `Mnemonic::Int`, not `Mnemonic::Int3`, which is why
            // `exec::execute_one` reports it as an illegal instruction too.
            ("int 3", &[0xcd, 0x03], TRAP_ILLEGAL_INSTRUCTION),
            ("int 0x2c", &[0xcd, 0x2c], TRAP_ILLEGAL_INSTRUCTION),
        ];
        for (name, bytes, reason) in cases {
            let code = unit(bytes);
            assert!(
                code.contains(&crate::a64::trap(trap_exit(reason))),
                "{name} must trap with reason {reason}"
            );
            assert!(
                !code.contains(&crate::a64::trap(EXIT_UNSUPPORTED)),
                "{name} must not fall back to the interpreter"
            );
        }
    }

    /// `pop qword [rsp+0xa0]` (`8f /0`): a memory destination takes the value
    /// off the stack and stores it at an address formed from the *incremented*
    /// `rsp`. It used to fall back to the interpreter on every hit.
    #[test]
    fn pop_to_memory_is_translated() {
        let code = unit(&[0x8f, 0x84, 0x24, 0xa0, 0x00, 0x00, 0x00, 0xc3]);
        assert!(!code.contains(&crate::a64::trap(EXIT_UNSUPPORTED)));
        // Load, store at the popped `rsp` (0xa0 + 8), and only then move `rsp`:
        // a faulting store is replayed from the load, so `rsp` must still be
        // where the instruction found it.
        let at = |w: u32| code.iter().position(|c| *c == w);
        let load = at(asm::mem_unscaled(Size::X, true, VALUE, RSP, 0));
        let store = at(asm::mem_scaled(Size::X, false, VALUE, RSP, 21));
        let bump = at(asm::add_sub_imm(true, false, false, RSP, RSP, 8));
        assert!(
            matches!((load, store, bump), (Some(l), Some(s), Some(b)) if l < s && s < b),
            "{load:?} {store:?} {bump:?}"
        );
    }

    /// A 16-bit `pop` has no lowering yet, so it still takes the interpreter:
    /// the point is that it is refused, not mis-translated.
    #[test]
    fn pop_word_to_memory_still_falls_back() {
        let code = unit(&[0x66, 0x8f, 0x84, 0x24, 0xa0, 0x00, 0x00, 0x00, 0xc3]);
        assert!(code.contains(&crate::a64::trap(EXIT_UNSUPPORTED)));
    }

    /// Pushes in a row store in pairs and move `rsp` once, at the end; the pops
    /// load the pairs that were stored, also when the number is odd.
    #[test]
    fn pushes_and_pops_in_a_row_are_paired() {
        use asm::{Pair, x_pair};
        const RBX: u32 = 3;
        const RSI: u32 = 6;
        const RDI: u32 = 7;
        // `push rbx; push rsi; push rdi; pop rdi; pop rsi; pop rbx; ret`
        let code = unit(&[0x53, 0x56, 0x57, 0x5f, 0x5e, 0x5b, 0xc3]);
        let expected = [
            asm::mem_unscaled(Size::X, false, RDI, RSP, -24),
            x_pair(Pair::Offset, false, RSI, RBX, RSP, -16),
            asm::add_sub_imm(true, true, false, RSP, RSP, 24),
            asm::mem_unscaled(Size::X, true, RDI, RSP, 0),
            x_pair(Pair::Offset, true, RSI, RBX, RSP, 8),
            asm::add_sub_imm(true, false, false, RSP, RSP, 24),
        ];
        assert_eq!(code[..expected.len()], expected);
        // `push rbx; push rsi; pop rsi; pop rbx; ret`
        let code = unit(&[0x53, 0x56, 0x5e, 0x5b, 0xc3]);
        let expected = [
            x_pair(Pair::Pre, false, RSI, RBX, RSP, -16),
            x_pair(Pair::Post, true, RSI, RBX, RSP, 16),
        ];
        assert_eq!(code[..expected.len()], expected);
    }

    /// What `ldp` cannot do, and an address something jumps to, end a run.
    #[test]
    fn a_run_of_pops_ends_where_it_must() {
        // `pop rcx; pop rcx; ret`
        let twice = unit(&[0x59, 0x59, 0xc3]);
        let pop = asm::mem_post(Size::X, true, RCX, RSP, 8);
        assert_eq!(twice[..2], [pop, pop]);
        // `test ecx,ecx; je +1; pop rbx; pop rsi; ret`: the branch goes to the
        // second pop, which needs an address of its own.
        let code = [0x85, 0xc9, 0x74, 0x01, 0x5b, 0x5e, 0xc3];
        let unit = translate(&code, 0, 0, 0, &|_| None).expect("translates");
        assert!(unit.entries.iter().any(|&(ip, _)| ip == 5));
    }

    #[test]
    fn rarer_integer_forms_are_translated() {
        for (name, bytes) in [
            ("lahf", &[0x9f, 0xc3][..]),
            ("sahf", &[0x9e, 0xc3]),
            ("xlat", &[0xd7, 0xc3]),
            ("enter 0x20,0", &[0xc8, 0x20, 0x00, 0x00, 0xc3]),
            ("enter 0x20,1", &[0xc8, 0x20, 0x00, 0x01, 0xc3]),
            ("mov eax,ds", &[0x8c, 0xd8, 0xc3]),
            ("mov word [rsi],cs", &[0x8c, 0x0e, 0xc3]),
            ("prefetch [rsi]", &[0x0f, 0x0d, 0x06, 0xc3]),
            ("loop", &[0xe2, 0xfe, 0xc3]),
            ("loope", &[0xe1, 0xfe, 0xc3]),
            ("loopne", &[0xe0, 0xfe, 0xc3]),
            ("jrcxz", &[0xe3, 0x00, 0xc3]),
            ("jecxz", &[0x67, 0xe3, 0x00, 0xc3]),
        ] {
            let code = unit(bytes);
            assert!(
                !code.contains(&crate::a64::trap(EXIT_UNSUPPORTED)),
                "{name}"
            );
        }
        // A 32-bit loop count is not.
        let code = unit(&[0x67, 0xe2, 0xfd, 0xc3]);
        assert!(code.contains(&crate::a64::trap(EXIT_UNSUPPORTED)));
    }

    #[test]
    fn parity_branches_are_translated() {
        // `cmp eax, eax; jp +0; ret`: `NZCV` has no parity, the record does.
        let code = unit(&[0x39, 0xc0, 0x7a, 0x00, 0xc3]);
        assert!(!code.contains(&crate::a64::trap(EXIT_UNSUPPORTED)));
    }

    #[test]
    fn vptest_of_either_width_is_translated() {
        // `ret` reads every flag, so a form that lowered nothing would show up
        // as a missing `CFINV` even before the trap check.
        for (name, bytes) in [
            ("vptest ymm0,ymm1", &[0xc4, 0xe2, 0x7d, 0x17, 0xc1][..]),
            ("vptest ymm0,[rcx]", &[0xc4, 0xe2, 0x7d, 0x17, 0x01]),
            ("vptest xmm0,xmm1", &[0xc4, 0xe2, 0x79, 0x17, 0xc1]),
            ("vptest xmm0,[rcx]", &[0xc4, 0xe2, 0x79, 0x17, 0x01]),
        ] {
            let code = unit(&[bytes, &[0xc3][..]].concat());
            assert!(
                !code.contains(&crate::a64::trap(EXIT_UNSUPPORTED)),
                "{name} falls back"
            );
            // One flag write for the whole instruction, both halves folded.
            assert_eq!(
                code.iter().filter(|&&word| word == asm::CFINV).count(),
                1,
                "{name} writes the flags more than once"
            );
        }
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
            translate(&code, 0, 0, 100, &|ip| (ip == 0x10).then_some(7)).expect("translates");
        assert!(unit.code.contains(&asm::CFINV));
        assert_eq!(unit.entries.len(), 2);
    }

    /// A conditional branch into an older unit goes through a `b`, wherever the
    /// unit is: out of the 1 MiB a `b.cond` reaches, and inside it because the
    /// engine repoints a site by overwriting the word — a site has to be a
    /// direct branch, so the condition stays on the branch into the veneer.
    #[test]
    fn a_conditional_branch_into_an_older_unit_goes_through_a_veneer() {
        // `jb 0x10; ret`, with 0x10 translated earlier in the cache.
        let mut code = vec![0x72, 0x0e];
        code.resize(0x11, 0xc3);
        // Counted, not measured as a length: the literal pool pads the unit to
        // an even word, so the total grows by two when the veneer makes it odd.
        let branches =
            |at| translate(&code, 0, 0, at, &|ip| (ip == 0x10).then_some(0)).expect("translates");
        for at in [16, 1 << 21] {
            let unit = branches(at);
            // The condition stays on the `b.cond`, and what it reaches is a
            // `b` of its own further down the unit.
            assert_eq!(unit.code[0] & 0xFF00_0000, 0x5400_0000, "at {at}");
            // The veneer is what the engine is told about, and repointing it
            // leaves the condition intact.
            assert_eq!(unit.cross_sites.len(), 1, "at {at}");
            let (target, site) = unit.cross_sites[0];
            assert_eq!(target, 0x10);
            assert_ne!(site - at, 0, "not the `b.cond` word, at {at}");
            assert!(unconditional(unit.code[site - at]), "the veneer at {at}");
        }
    }

    /// A direct `b` into an older unit is repointed in place: no veneer, and the
    /// site is the branch itself.
    #[test]
    fn a_direct_branch_into_an_older_unit_is_its_own_site() {
        // `jmp 0x10; ret`, with 0x10 translated earlier.
        let mut code = vec![0xeb, 0x0e];
        code.resize(0x11, 0xc3);
        let unit = translate(&code, 0, 0, 16, &|ip| (ip == 0x10).then_some(0)).expect("translates");
        assert_eq!(unit.cross_sites.len(), 1);
        let (target, site) = unit.cross_sites[0];
        assert_eq!(target, 0x10);
        assert_eq!(site - 16, 0, "the `jmp` word is the site");
        assert!(unconditional(unit.code[0]));
    }

    #[test]
    fn a_memory_operand_does_not_keep_a_record_nothing_reads() {
        // `add eax,ecx; mov rax,[rbx]; add ebx,edx; ret`: the first `add`'s
        // `PF`/`AF` are overwritten before anything reads them. The load can
        // fault, but only a handler that looks would see that they are old, as
        // it would for the other four flags.
        let code = [0x01, 0xc8, 0x48, 0x8b, 0x03, 0x01, 0xd3, 0xc3];
        let fetch = |ip: u64, out: &mut [u8; FETCH_BYTES]| {
            let from = &code[usize::try_from(ip).expect("fits").min(code.len())..];
            let got = from.len().min(out.len());
            out[..got].copy_from_slice(&from[..got]);
            got
        };
        let discovered = discover(&fetch, 0, false, &|_| None).expect("decodes");
        let live = live_shadow_flags(&discovered);
        assert!(!live.contains(&0));
        assert!(live.contains(&5), "the caller may read the second one's");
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
        let unit = translate(&code, 0, 0x800, 0, &|_| None).expect("translates");
        assert!(unit.entries.iter().any(|&(ip, _)| ip == 0x800));
    }

    /// A unit's span is the bytes its instructions were decoded from, not the
    /// addresses it holds: an instruction at the very end of a page is compiled
    /// from bytes on the next one, and a patch to those bytes reaches the same
    /// words. `entries` cannot say that — the instruction's address is on the
    /// first page, so the page the words came from has no entry at all.
    #[test]
    fn a_straddling_instruction_widens_the_span_past_the_entries() {
        const PAGE: u64 = 0x1000;
        // `mov eax, 0` at `0xffe`: its last byte is the first of the next page,
        // and the instruction after it is translated already, so this unit ends
        // with the straddle.
        let mut code = vec![0xcc_u8; 0x1010];
        code[0xffe..0x1003].copy_from_slice(&[0xb8, 0, 0, 0, 0]);
        let unit =
            translate(&code, 0, 0xffe, 0, &|ip| (ip == 0x1003).then_some(0)).expect("translates");
        assert_eq!(unit.entries.len(), 1, "the straddle is the whole unit");
        assert_eq!(unit.span, (0xffe, 0x1003));
        assert!(
            unit.span.1 > PAGE && unit.entries.iter().all(|&(ip, _)| ip < PAGE),
            "the unit read bytes on a page no entry of it names"
        );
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
        let unit = translate(&code, 0, 0, 0, &|_| None).expect("translates");
        assert_eq!(unit.entries.len(), UNIT_LIMIT);
    }

    /// `ret` peeks `[sp]` without post-incrementing and advances `sp` only
    /// after the guest return address matches. At the sentinel (`x17 = u64::MAX`),
    /// an unmatched `ret` branches to `lookup` without walking `sp` into the
    /// guard page.
    #[test]
    fn a_ret_peeks_the_shadow_stack_and_advances_sp_only_on_match() {
        let peek = asm::load_pair(LR, VALUE, asm::ZR);
        let pop_after_match = asm::add_sub_imm(true, false, false, asm::ZR, asm::ZR, 16);
        let unit = unit(&[0xc3]);
        assert!(
            unit.contains(&peek),
            "no `ldp x30, x17, [sp]` in {unit:08x?}"
        );
        assert!(
            unit.contains(&pop_after_match),
            "no `add sp, sp, #16` in {unit:08x?}"
        );
        assert!(
            !unit.contains(&asm::pop_pair(LR, VALUE)),
            "post-incrementing `ldp [sp], #16` must not be emitted in {unit:08x?}"
        );
    }

    /// Register 31 is `SP` in the `add`/`sub` immediate forms, and `sp` is the
    /// shadow return stack. A `cmp` whose flags are dead discards its result, and
    /// naming `ZR` for that discard built `sub wsp, w5, #imm` — a guest compare
    /// that overwrote the shadow stack and sent every later `ret` through
    /// garbage. Found as a real fault in `uv_async_send` under VSCodium.
    #[test]
    fn a_discarded_compare_against_a_constant_never_writes_sp() {
        // `cmp ebp, 0x1df; test al, 4; ret`: the `test` overwrites the flags the
        // `cmp` set, and the `ret` reads the `test`'s, so the `cmp`'s are dead.
        let small = unit(&[0x81, 0xfd, 0xdf, 0x01, 0x00, 0x00, 0xa8, 0x04, 0xc3]);
        assert!(!small.contains(&crate::a64::trap(EXIT_UNSUPPORTED)));
        assert!(
            small.contains(&asm::add_sub_imm(false, true, false, AUX, 5, 0x1df)),
            "no `sub w21, w5, #0x1df` in {small:08x?}"
        );
        assert!(
            !small.contains(&asm::add_sub_imm(false, true, false, asm::ZR, 5, 0x1df)),
            "`sub wsp, w5, #0x1df` writes the shadow return stack: {small:08x?}"
        );
        // The negated fold (`cmp r, -k` as `cmn r, #k`) takes the same path.
        // `cmp ebp, -1; test al, 4; ret`
        let negated = unit(&[0x83, 0xfd, 0xff, 0xa8, 0x04, 0xc3]);
        assert!(
            !negated.contains(&asm::add_sub_imm(false, false, false, asm::ZR, 5, 1)),
            "`add wsp, w5, #1` writes the shadow return stack: {negated:08x?}"
        );
        assert!(
            negated.contains(&asm::add_sub_imm(false, false, false, AUX, 5, 1)),
            "no `add w21, w5, #1` in {negated:08x?}"
        );
    }

    #[test]
    fn vpmaskmov_and_pcmpestri_translate_without_fallback() {
        for (name, bytes) in [
            (
                "vmaskmovps [rbx+r8*4], ymm8, ymm0",
                &[0xc4, 0xa2, 0x3d, 0x2e, 0x04, 0x83, 0xc3][..],
            ),
            (
                "vpmaskmovq [rcx], xmm2, xmm0",
                &[0xc4, 0xe2, 0xe9, 0x8e, 0x01, 0xc3],
            ),
            (
                "vpmaskmovd ymm0, ymm2, [rcx]",
                &[0xc4, 0xe2, 0x6d, 0x8c, 0x01, 0xc3],
            ),
            (
                "vpmaskmovd xmm0, xmm2, [rcx]",
                &[0xc4, 0xe2, 0x69, 0x8c, 0x01, 0xc3],
            ),
            (
                "vpmaskmovq ymm0, ymm2, [rcx]",
                &[0xc4, 0xe2, 0xed, 0x8c, 0x01, 0xc3],
            ),
            (
                "vpmaskmovq xmm0, xmm2, [rcx]",
                &[0xc4, 0xe2, 0xe9, 0x8c, 0x01, 0xc3],
            ),
            (
                "pcmpestri xmm6, xmm0, 0x0c",
                &[0x66, 0x0f, 0x3a, 0x61, 0xf0, 0x0c, 0xc3],
            ),
            (
                "pcmpestri xmm6, [rsi], 0x7f",
                &[0x66, 0x0f, 0x3a, 0x61, 0x36, 0x7f, 0xc3],
            ),
            (
                "vpcmpestri xmm6, xmm0, 0x0c",
                &[0xc4, 0xe3, 0x79, 0x61, 0xf0, 0x0c, 0xc3],
            ),
        ] {
            let code = unit(bytes);
            assert!(
                !code.contains(&crate::a64::trap(EXIT_UNSUPPORTED)),
                "{name} fell back to interpreter"
            );
        }
    }
}
