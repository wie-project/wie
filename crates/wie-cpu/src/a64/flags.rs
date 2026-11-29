//! Which flags are needed where, and how x86 conditions map to AArch64.

use std::collections::{BTreeMap, BTreeSet};

use iced_x86::{ConditionCode, FlowControl, Instruction, Mnemonic, OpKind};

use super::asm::Cond;

/// True when `instr` replaces every tracked flag, so no earlier value survives.
fn overwrites_all(instr: &Instruction) -> bool {
    match instr.mnemonic() {
        Mnemonic::Add
        | Mnemonic::Sub
        | Mnemonic::Neg
        | Mnemonic::Cmp
        | Mnemonic::And
        | Mnemonic::Or
        | Mnemonic::Xor
        | Mnemonic::Test
        | Mnemonic::Comisd
        | Mnemonic::Ucomisd => true,
        // A count of zero leaves the flags alone.
        Mnemonic::Shl | Mnemonic::Shr | Mnemonic::Sar => {
            instr.op1_kind() == OpKind::Immediate8 && instr.immediate8() & 31 != 0
        }
        Mnemonic::Rol | Mnemonic::Ror => {
            instr.op1_kind() == OpKind::Immediate8 && instr.immediate8() & 63 != 0
        }
        _ => false,
    }
}

/// One instruction as the fixed point sees it.
struct Node {
    ip: u64,
    /// Successors as indices; [`EXIT`] for one outside the unit, [`NONE`] for
    /// an absent second one.
    next: [u32; 2],
    reads: bool,
    kills: bool,
}

const EXIT: u32 = u32::MAX;
const NONE: u32 = u32::MAX - 1;

/// Backward liveness to a fixed point: the instructions whose result something
/// later may read, given what each one reads and what it overwrites.
///
/// Anything whose successor is not in `code` (`call`, `ret`, indirect
/// branches, an edge into another unit) counts as a reader, so flags are true
/// at every unit boundary. `code` is resolved into a flat array first: this
/// runs on every translation, and a map lookup per instruction per pass was
/// 70 % of the translator's time.
fn backward(
    code: &BTreeMap<u64, Instruction>,
    reads: impl Fn(&Instruction) -> bool,
    kills: impl Fn(&Instruction) -> bool,
) -> BTreeSet<u64> {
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
            Node {
                ip,
                next,
                reads: !straight || reads(instr),
                kills: kills(instr),
            }
        })
        .collect();

    let mut live_in = vec![false; nodes.len()];
    let mut live_out = vec![false; nodes.len()];
    let mut changed = true;
    while changed {
        changed = false;
        for (i, node) in nodes.iter().enumerate().rev() {
            let out = node.next.iter().any(|&to| {
                to == EXIT || usize::try_from(to).ok().and_then(|t| live_in.get(t)) == Some(&true)
            });
            let into = node.reads || (out && !node.kills);
            if let (Some(was_in), Some(was_out)) = (live_in.get_mut(i), live_out.get_mut(i)) {
                changed |= (into && !*was_in) || (out && !*was_out);
                *was_in |= into;
                *was_out |= out;
            }
        }
    }
    nodes
        .iter()
        .zip(live_out)
        .filter_map(|(node, live)| live.then_some(node.ip))
        .collect()
}

/// Which instructions leave flags that something later may read.
pub(super) fn live_flags(code: &BTreeMap<u64, Instruction>) -> BTreeSet<u64> {
    backward(
        code,
        // `adc`/`sbb` take CF as an *operand*, so the flag is live coming in
        // even when nothing reads flags coming out.
        //
        // A possible fault is *not* a reader, unlike in [`live_shadow_flags`]:
        // a flag that every path overwrites before reading stays dead through a
        // handler that resumes, so only `CONTEXT.EFlags` could tell, and making
        // `imul` and `add` compute it in front of every access cost 30 % on an
        // indexed loop.
        |instr| {
            instr.rflags_read() != 0 || matches!(instr.mnemonic(), Mnemonic::Adc | Mnemonic::Sbb)
        },
        overwrites_all,
    )
}

/// Which instructions leave `PF` or `AF` that something later may read.
///
/// The same backward dataflow as [`live_flags`], narrowed to the two flags the
/// translator keeps in the record registers. Compiled code almost never reads
/// them — only a parity condition (`jp`/`setp`/`cmovp`) or a whole-`RFLAGS`
/// instruction (`lahf`, `pushf`) does, and every one of those is refused, so
/// the readers are the host boundaries — so writing the record on every flag
/// write costs two host instructions per arithmetic op for nothing. In 7za's
/// `b` kernels that was a third of the inner loop.
///
/// A reader is also anything that can leave translated code *without* changing
/// flow control, because the host may look at `FLAGS` there: a memory operand
/// (the guard can fault) and a divide (x86 faults on it). An instruction the
/// translator refuses is the third such case and the analysis cannot see it, so
/// [`super::translate`] re-emits a unit that contains one with everything live.
pub(super) fn live_shadow_flags(code: &BTreeMap<u64, Instruction>) -> BTreeSet<u64> {
    // iced's `RflagsBits` are *not* `RFLAGS` bit positions: `PF` is 0x20 and
    // `AF` is 0x8 (0x4 is `ZF`). Getting this wrong makes every conditional
    // branch look like a parity reader and the analysis never fires.
    const PF_AF: u32 = 0x20 | 0x8;
    backward(
        code,
        |instr| instr.rflags_read() & PF_AF != 0 || traps(instr),
        overwrites_shadow,
    )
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
