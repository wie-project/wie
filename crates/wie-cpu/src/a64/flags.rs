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

/// Which instructions leave flags that something later may read.
///
/// Backward dataflow to a fixed point. Anything whose successor is not in
/// `code` (`call`, `ret`, indirect branches, an edge into another unit) counts
/// as a reader, so flags are correct at every unit boundary.
pub(super) fn live_flags(code: &BTreeMap<u64, Instruction>) -> BTreeSet<u64> {
    let mut live_in = BTreeSet::new();
    let mut live_out = BTreeSet::new();
    loop {
        let mut changed = false;
        for (&ip, instr) in code.iter().rev() {
            let live = |at: u64| !code.contains_key(&at) || live_in.contains(&at);
            let out = match instr.flow_control() {
                FlowControl::Next => live(instr.next_ip()),
                FlowControl::UnconditionalBranch => live(instr.near_branch_target()),
                FlowControl::ConditionalBranch => {
                    live(instr.next_ip()) || live(instr.near_branch_target())
                }
                _ => true,
            };
            // `adc`/`sbb` take CF as an *operand*, so the flag is live coming
            // in even when nothing reads flags coming out.
            let reads = instr.rflags_read() != 0
                || matches!(instr.mnemonic(), Mnemonic::Adc | Mnemonic::Sbb)
                || !matches!(
                    instr.flow_control(),
                    FlowControl::Next
                        | FlowControl::UnconditionalBranch
                        | FlowControl::ConditionalBranch
                );
            if out {
                changed |= live_out.insert(ip);
            }
            if reads || (out && !overwrites_all(instr)) {
                changed |= live_in.insert(ip);
            }
        }
        if !changed {
            return live_out;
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
