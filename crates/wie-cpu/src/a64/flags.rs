//! Which flags are needed where, and how x86 conditions map to AArch64.

use std::collections::BTreeMap;

use ahash::{AHashMap, AHashSet};
use iced_x86::{ConditionCode, FlowControl, Instruction, Mnemonic, OpKind};

use super::asm::Cond;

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

    pub(super) fn any(self) -> bool {
        self.0 != 0
    }

    pub(super) fn cf(self) -> bool {
        self.0 & Self::CF.0 != 0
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
        | Mnemonic::Ucomisd => LiveFlags::ALL,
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

/// One instruction as the fixed point sees it.
struct Node {
    ip: u64,
    /// Successors as indices; [`EXIT`] for one outside the unit, [`NONE`] for
    /// an absent second one.
    next: [u32; 2],
    reads: u8,
    kills: u8,
}

const EXIT: u32 = u32::MAX;
const NONE: u32 = u32::MAX - 1;

/// Combined backward liveness for `NZCV` (bits 0..4) and shadow `PF`/`AF`
/// (bit 4) in one pass over the unit's CFG.
///
/// Anything whose successor is not in `code` (`call`, `ret`, indirect
/// branches, an edge into another unit) counts as reading all five bits, so
/// flags are live at every unit boundary.
pub(super) fn analyze_flags(
    code: &BTreeMap<u64, Instruction>,
) -> (AHashMap<u64, LiveFlags>, AHashSet<u64>) {
    // iced's `RflagsBits` are *not* `RFLAGS` bit positions: `PF` is 0x20 and
    // `AF` is 0x8 (0x4 is `ZF`).
    const PF_AF: u32 = 0x20 | 0x8;
    const SHADOW_BIT: u8 = 1 << 4;
    const EXIT_MASK: u8 = LiveFlags::ALL.0 | SHADOW_BIT;

    let addresses: Vec<u64> = code.keys().copied().collect();
    let index = |at: u64| {
        addresses
            .binary_search(&at)
            .ok()
            .and_then(|i| u32::try_from(i).ok())
            .unwrap_or(EXIT)
    };
    let nodes: Vec<Node> = code
        .iter()
        .map(|(&ip, instr)| {
            let (next, straight) = match instr.flow_control() {
                FlowControl::Next => ([index(instr.next_ip()), NONE], true),
                FlowControl::UnconditionalBranch => {
                    ([index(instr.near_branch_target()), NONE], true)
                }
                FlowControl::ConditionalBranch => (
                    [index(instr.next_ip()), index(instr.near_branch_target())],
                    true,
                ),
                _ => ([EXIT, NONE], false),
            };
            let reads = if straight {
                let mut r = reads_mask(instr).0;
                if instr.rflags_read() & PF_AF != 0 || traps(instr) {
                    r |= SHADOW_BIT;
                }
                r
            } else {
                EXIT_MASK
            };
            let mut kills = kills_mask(instr).0;
            if overwrites_shadow(instr) {
                kills |= SHADOW_BIT;
            }
            Node {
                ip,
                next,
                reads,
                kills,
            }
        })
        .collect();

    let mut live_in = vec![0_u8; nodes.len()];
    let mut live_out = vec![0_u8; nodes.len()];
    let mut changed = true;
    while changed {
        changed = false;
        for (i, node) in nodes.iter().enumerate().rev() {
            let mut out = 0_u8;
            for &to in &node.next {
                if to == EXIT {
                    out |= EXIT_MASK;
                } else if let Some(&bits) = usize::try_from(to).ok().and_then(|t| live_in.get(t)) {
                    out |= bits;
                }
            }
            let into = node.reads | (out & !node.kills);
            if let (Some(was_in), Some(was_out)) = (live_in.get_mut(i), live_out.get_mut(i)) {
                let next_in = *was_in | into;
                let next_out = *was_out | out;
                changed |= next_in != *was_in || next_out != *was_out;
                *was_in = next_in;
                *was_out = next_out;
            }
        }
    }

    let mut live = AHashMap::with_capacity(nodes.len());
    let mut shadow = AHashSet::new();
    for (node, out) in nodes.iter().zip(live_out) {
        let nzcv = out & LiveFlags::ALL.0;
        if nzcv != 0 {
            live.insert(node.ip, LiveFlags(nzcv));
        }
        if out & SHADOW_BIT != 0 {
            shadow.insert(node.ip);
        }
    }
    (live, shadow)
}

#[cfg(test)]
pub(super) fn live_shadow_flags(code: &BTreeMap<u64, Instruction>) -> AHashSet<u64> {
    analyze_flags(code).1
}

/// True when the instruction can hand the guest to the host without a
/// flow-control change, so the host may read `FLAGS` in between.
///
/// The guard in front of every guest memory access makes a fault reachable from
/// any operand with memory, and division raises `#DE`. Nothing else in the
/// supported subset stops mid-unit; an instruction the translator *refuses*
/// does, and that one is handled by re-emitting the unit with every write live.
fn traps(instr: &Instruction) -> bool {
    let memory = (0..instr.op_count()).any(|index| instr.op_kind(index) == OpKind::Memory);
    memory || matches!(instr.mnemonic(), Mnemonic::Div | Mnemonic::Idiv)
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
