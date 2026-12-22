//! Which flags are needed where, and how x86 conditions map to AArch64.

use std::sync::LazyLock;
use std::sync::atomic::{AtomicU32, Ordering};

use iced_x86::{Code, ConditionCode, FlowControl, Instruction, Mnemonic, OpKind};

use super::asm::Cond;
use super::translate::Discovered;

/// Bit 4 in the packed liveness byte returned by [`analyze_flags`]: `PF`/`AF`
/// shadow flags are live out of this instruction.
pub(super) const SHADOW_BIT: u8 = 1 << 4;

/// Which of the four `NZCV` flags (`CF`, `ZF`, `SF`, `OF`) something later may read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct LiveFlags(u8);

impl LiveFlags {
    pub(super) const NONE: Self = Self(0);
    pub(super) const CF: Self = Self(1 << 0);
    pub(super) const ZF: Self = Self(1 << 1);
    pub(super) const SF: Self = Self(1 << 2);
    pub(super) const OF: Self = Self(1 << 3);
    pub(super) const ALL: Self = Self(0b1111);

    pub(super) fn from_packed(bits: u8) -> Self {
        Self(bits & Self::ALL.0)
    }

    pub(super) fn any(self) -> bool {
        self.0 != 0
    }

    pub(super) fn cf(self) -> bool {
        self.0 & Self::CF.0 != 0
    }

    pub(super) fn zf(self) -> bool {
        self.0 & Self::ZF.0 != 0
    }

    pub(super) fn sf(self) -> bool {
        self.0 & Self::SF.0 != 0
    }

    pub(super) fn of(self) -> bool {
        self.0 & Self::OF.0 != 0
    }

    pub(super) fn zf_only(self) -> bool {
        self.0 == Self::ZF.0
    }

    pub(super) fn cf_or_of(self) -> bool {
        self.0 & (Self::CF.0 | Self::OF.0) != 0
    }
}

/// Which `NZCV` flags `instr` reads.
fn reads_mask(instr: &Instruction) -> LiveFlags {
    let bits = instr.rflags_read();
    let mut out = 0_u8;
    if bits & iced_x86::RflagsBits::CF != 0
        || matches!(instr.mnemonic(), Mnemonic::Adc | Mnemonic::Sbb)
    {
        out |= LiveFlags::CF.0;
    }
    if bits & iced_x86::RflagsBits::ZF != 0 {
        out |= LiveFlags::ZF.0;
    }
    if bits & iced_x86::RflagsBits::SF != 0 {
        out |= LiveFlags::SF.0;
    }
    if bits & iced_x86::RflagsBits::OF != 0 {
        out |= LiveFlags::OF.0;
    }
    LiveFlags(out)
}

/// Which `NZCV` flags `instr` unconditionally overwrites, so no earlier value survives.
fn kills_mask(instr: &Instruction) -> LiveFlags {
    match instr.mnemonic() {
        Mnemonic::Add
        | Mnemonic::Sub
        | Mnemonic::Adc
        | Mnemonic::Sbb
        | Mnemonic::Neg
        | Mnemonic::Cmp
        | Mnemonic::And
        | Mnemonic::Or
        | Mnemonic::Xor
        | Mnemonic::Test
        | Mnemonic::Comisd
        | Mnemonic::Ucomisd
        | Mnemonic::Popcnt
        | Mnemonic::Andn
        | Mnemonic::Bextr
        | Mnemonic::Blsi
        | Mnemonic::Blsmsk
        | Mnemonic::Blsr
        | Mnemonic::Bzhi
        | Mnemonic::Ptest
        | Mnemonic::Pcmpistri
        | Mnemonic::Vpcmpistri
        | Mnemonic::Pcmpestri
        | Mnemonic::Vpcmpestri => LiveFlags::ALL,
        // `inc`/`dec` preserve `CF`.
        Mnemonic::Inc | Mnemonic::Dec => {
            LiveFlags(LiveFlags::ZF.0 | LiveFlags::SF.0 | LiveFlags::OF.0)
        }
        Mnemonic::Imul | Mnemonic::Mul => LiveFlags(LiveFlags::CF.0 | LiveFlags::OF.0),
        Mnemonic::Bt | Mnemonic::Bts | Mnemonic::Btr | Mnemonic::Btc => LiveFlags::CF,
        // A count of zero leaves the flags alone.
        Mnemonic::Shl | Mnemonic::Shr | Mnemonic::Sar => {
            if instr.op1_kind() == OpKind::Immediate8 && instr.immediate8() & 31 != 0 {
                LiveFlags::ALL
            } else {
                LiveFlags::NONE
            }
        }
        Mnemonic::Rol | Mnemonic::Ror => {
            if instr.op1_kind() == OpKind::Immediate8 {
                let n = instr.immediate8() & 31;
                if n == 1 {
                    LiveFlags(LiveFlags::CF.0 | LiveFlags::OF.0)
                } else if n != 0 {
                    LiveFlags::CF
                } else {
                    LiveFlags::NONE
                }
            } else {
                LiveFlags::NONE
            }
        }
        _ => LiveFlags::NONE,
    }
}

/// True when `instr` replaces every tracked flag, so no earlier value survives.
fn overwrites_all(instr: &Instruction) -> bool {
    kills_mask(instr) == LiveFlags::ALL
}

/// What the flag analysis and the lowering want to know about an instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Facts(u32);

impl Facts {
    const KILLS_SHIFT: u32 = 5;
    const MMX: u32 = 1 << 10;
    /// A branch or a call with its target in the instruction.
    pub(super) const DIRECT: u32 = 1 << 11;
    /// The ones of them that are no call.
    pub(super) const JUMPS: u32 = 1 << 12;
    /// Control can reach the next instruction without a branch.
    pub(super) const FALLS_THROUGH: u32 = 1 << 13;
    /// What follows is code: calls come back.
    pub(super) const DECODE_ON: u32 = 1 << 14;
    /// The next instruction follows, with nothing in between that sees flags.
    const FLOWS_ON: u32 = 1 << 15;
    /// `cmp` or `test`, which may make one branch with the next instruction.
    pub(super) const COMPARES: u32 = 1 << 16;
    /// Tells an opcode's facts from the zero of one nobody has asked about.
    const KNOWN: u32 = 1 << 31;

    pub(super) fn of(instr: &Instruction) -> Self {
        static FACTS: LazyLock<Box<[AtomicU32]>> =
            LazyLock::new(|| Code::values().map(|_| AtomicU32::new(0)).collect());
        // The answer is the opcode's, but for these: a count of zero writes no
        // flag, and a count of one others than a larger one does.
        let counted = matches!(
            instr.mnemonic(),
            Mnemonic::Shl
                | Mnemonic::Sal
                | Mnemonic::Shr
                | Mnemonic::Sar
                | Mnemonic::Rol
                | Mnemonic::Ror
                | Mnemonic::Rcl
                | Mnemonic::Rcr
                | Mnemonic::Shld
                | Mnemonic::Shrd
        );
        let cached = FACTS.get(instr.code() as usize).filter(|_| !counted);
        if let Some(cached) = cached {
            let facts = cached.load(Ordering::Relaxed);
            if facts & Self::KNOWN != 0 {
                return Self(facts);
            }
        }
        let facts = Self::work_out(instr);
        if let Some(cached) = cached {
            cached.store(facts.0, Ordering::Relaxed);
        }
        facts
    }

    fn work_out(instr: &Instruction) -> Self {
        // iced's `RflagsBits` are *not* `RFLAGS` bit positions: `PF` is 0x20 and
        // `AF` is 0x8 (0x4 is `ZF`).
        const PF_AF: u32 = 0x20 | 0x8;
        let mut reads = reads_mask(instr).0;
        if instr.rflags_read() & PF_AF != 0 {
            reads |= SHADOW_BIT;
        }
        let mut kills = kills_mask(instr).0;
        if overwrites_shadow(instr) {
            kills |= SHADOW_BIT;
        }
        let mmx = if super::mmx::is_mmx(instr) {
            Self::MMX
        } else {
            0
        };
        let flow = match instr.flow_control() {
            FlowControl::Next => Self::FALLS_THROUGH | Self::DECODE_ON | Self::FLOWS_ON,
            FlowControl::ConditionalBranch => {
                Self::DIRECT | Self::JUMPS | Self::FALLS_THROUGH | Self::DECODE_ON | Self::FLOWS_ON
            }
            FlowControl::UnconditionalBranch => Self::DIRECT | Self::JUMPS,
            FlowControl::Call => Self::DIRECT | Self::FALLS_THROUGH | Self::DECODE_ON,
            FlowControl::IndirectCall => Self::FALLS_THROUGH | Self::DECODE_ON,
            FlowControl::Return | FlowControl::IndirectBranch => 0,
            _ => Self::FALLS_THROUGH,
        };
        let kills = u32::from(kills) << Self::KILLS_SHIFT;
        let compares = match instr.mnemonic() {
            Mnemonic::Cmp | Mnemonic::Test => Self::COMPARES,
            _ => 0,
        };
        Self(Self::KNOWN | u32::from(reads) | kills | mmx | flow | compares)
    }

    pub(super) fn has(self, what: u32) -> bool {
        self.0 & what != 0
    }

    /// The flags it reads, packed as [`analyze_flags`] packs them.
    fn reads(self) -> u8 {
        self.0 as u8 & (LiveFlags::ALL.0 | SHADOW_BIT)
    }

    /// The flags it always overwrites, packed the same way.
    fn kills(self) -> u8 {
        (self.0 >> Self::KILLS_SHIFT) as u8 & (LiveFlags::ALL.0 | SHADOW_BIT)
    }

    /// See [`super::mmx::is_mmx`].
    pub(super) fn is_mmx(self) -> bool {
        self.has(Self::MMX)
    }
}

/// One instruction as the fixed point sees it.
struct Node {
    /// Successors as indices. Behind the last instruction come the outside of
    /// the unit and an absent successor, so that the walk asks nothing about one.
    next: [u32; 2],
    reads: u8,
    kills: u8,
}

/// Combined backward liveness for `NZCV` (bits 0..4) and shadow `PF`/`AF`
/// (bit 4) in one pass over the unit's CFG, returning a dense `Vec<u8>`
/// indexed by position in `code`.
///
/// Anything whose successor is not in `code` (`call`, `ret`, indirect
/// branches, an edge into another unit) counts as reading all five bits, so
/// flags are live at every unit boundary.
///
/// An access that may fault does not: the handler of the fault then sees a flag
/// as an earlier instruction left it, if and only if the guest never reads it
/// again.
pub(super) fn analyze_flags(unit: &Discovered) -> Vec<u8> {
    const EXIT_MASK: u8 = LiveFlags::ALL.0 | SHADOW_BIT;

    let count = unit.insns.len();
    let (outside, absent) = (count as u32, count as u32 + 1);
    let place = |at: Option<usize>| at.map_or(outside, |at| at as u32);
    let mut nodes = Vec::with_capacity(count);
    // Whether an instruction goes back in the list, which the pass below walks
    // from the end: without one, a single walk is enough.
    let mut loops = false;
    for (at, insn) in unit.insns.iter().enumerate() {
        let facts = insn.facts;
        let mut next = [absent, absent];
        if facts.has(Facts::FLOWS_ON) {
            next[0] = place(unit.after(at));
        }
        if facts.has(Facts::JUMPS) {
            next[1] = place(unit.find(insn.instr.near_branch_target()));
        }
        let leaves = next == [absent, absent];
        if leaves {
            next[0] = outside;
        }
        loops |= next.iter().any(|&to| to <= at as u32);
        nodes.push(Node {
            next,
            reads: if leaves { EXIT_MASK } else { facts.reads() },
            kills: facts.kills(),
        });
    }

    // In and out of each.
    let mut live = vec![[0_u8; 2]; count + 2];
    live[count][0] = EXIT_MASK;
    let mut changed = true;
    while changed {
        changed = false;
        for (i, node) in nodes.iter().enumerate().rev() {
            let [one, other] = node.next.map(|to| live[to as usize][0]);
            let out = one | other;
            let into = node.reads | (out & !node.kills);
            // They only ever grow.
            changed |= live[i] != [into, out];
            live[i] = [into, out];
        }
        changed &= loops;
    }

    live.truncate(count);
    live.into_iter().map(|[_, out]| out).collect()
}

#[cfg(test)]
pub(super) fn live_shadow_flags(unit: &Discovered) -> foldhash::HashSet<u64> {
    let live_out = analyze_flags(unit);
    unit.insns
        .iter()
        .zip(live_out)
        .filter_map(|(insn, out)| (out & SHADOW_BIT != 0).then_some(insn.instr.ip()))
        .collect()
}

/// True when `instr` writes both `PF` and `AF`, so neither survives it.
///
/// x86 leaves `PF`/`AF` undefined after a multiply or a shift, which the
/// translator models by writing them, so those count as writers too.
fn overwrites_shadow(instr: &Instruction) -> bool {
    match instr.mnemonic() {
        Mnemonic::Inc | Mnemonic::Dec | Mnemonic::Not => false,
        // `lahf`/`sahf`/`pushf`/`popf` read or write the whole word.
        Mnemonic::Lahf | Mnemonic::Sahf | Mnemonic::Pushf | Mnemonic::Pushfd => true,
        _ => {
            overwrites_all(instr)
                || matches!(
                    instr.mnemonic(),
                    Mnemonic::Imul | Mnemonic::Mul | Mnemonic::Shl | Mnemonic::Shr | Mnemonic::Sar
                )
        }
    }
}

/// x86 condition → AArch64 condition, given the inverted carry. No parity.
pub(super) fn condition(code: ConditionCode) -> Option<Cond> {
    Some(match code {
        ConditionCode::o => Cond::Vs,
        ConditionCode::no => Cond::Vc,
        ConditionCode::b => Cond::Lo,
        ConditionCode::ae => Cond::Hs,
        ConditionCode::e => Cond::Eq,
        ConditionCode::ne => Cond::Ne,
        ConditionCode::be => Cond::Ls,
        ConditionCode::a => Cond::Hi,
        ConditionCode::s => Cond::Mi,
        ConditionCode::ns => Cond::Pl,
        ConditionCode::l => Cond::Lt,
        ConditionCode::ge => Cond::Ge,
        ConditionCode::le => Cond::Le,
        ConditionCode::g => Cond::Gt,
        ConditionCode::None | ConditionCode::p | ConditionCode::np => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced_x86::{Decoder, DecoderOptions};

    /// What is remembered for an opcode holds for every instruction with it.
    #[test]
    fn facts_are_the_same_for_every_instruction_of_an_opcode() {
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        const PREFIXES: [&[u8]; 8] = [
            &[],
            &[0x0f],
            &[0x66, 0x0f],
            &[0xf3, 0x0f],
            &[0x66],
            &[0x48],
            &[0x0f, 0x38],
            &[0xc5, 0xf9],
        ];
        for round in 0..200_000_usize {
            let mut bytes = PREFIXES[round % PREFIXES.len()].to_vec();
            bytes.push((round / PREFIXES.len()) as u8);
            bytes.extend(next().to_le_bytes());
            bytes.extend(next().to_le_bytes());
            let instr = Decoder::with_ip(64, &bytes, 0, DecoderOptions::NONE).decode();
            assert_eq!(Facts::of(&instr), Facts::work_out(&instr), "{bytes:x?}");
        }
    }
}
