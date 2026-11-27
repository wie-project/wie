//! Discover every instruction reachable from one entry point, then emit them in
//! address order with direct branches between them.
//!
//! Anything outside the supported subset is an error, never an approximation.

use std::collections::{BTreeMap, BTreeSet};

use iced_x86::{
    ConditionCode, Decoder, DecoderOptions, FlowControl, Instruction, Mnemonic, OpKind, Register,
};
use thiserror::Error;

use super::asm::{self, Cond, Logic, Size, ZR};
use super::{EXIT_DONE, EXIT_RETURN_MISMATCH};

const RSP: u32 = 4;
/// Scratch: effective address.
const ADDR: u32 = 16;
/// Scratch: value loaded from memory.
const VALUE: u32 = 17;
/// Scratch: materialised immediate.
const IMM: u32 = 19;

#[derive(Debug, Error)]
pub enum TranslateError {
    #[error("unsupported at {0:#x}: {1}")]
    Unsupported(u64, String),
    #[error("address {0:#x} is outside the code")]
    OutOfRange(u64),
    #[error("overlapping instructions at {0:#x}")]
    Overlap(u64),
}

/// AArch64 code for one entry point and everything it reaches.
pub struct Translation {
    /// Position independent. Execution starts at offset 0.
    pub code: Vec<u32>,
    /// Guest instructions translated.
    pub instructions: usize,
}

/// A branch whose offset is known only once everything is emitted.
#[derive(Clone, Copy)]
enum Target {
    /// The translation of the guest instruction at this address.
    Body(u64),
    /// The prologue that `call` enters this function through.
    CallEntry(u64),
    ReturnMismatch,
}

struct Emitter {
    code: Vec<u32>,
    fixups: Vec<(usize, Target)>,
}

impl Emitter {
    fn op(&mut self, word: u32) {
        self.code.push(word);
    }

    fn branch(&mut self, word: u32, target: Target) {
        self.fixups.push((self.code.len(), target));
        self.code.push(word);
    }
}

/// Decode what is reachable from `entry` by direct control flow.
fn discover(
    code: &[u8],
    base: u64,
    entry: u64,
) -> Result<(BTreeMap<u64, Instruction>, BTreeSet<u64>), TranslateError> {
    let mut found = BTreeMap::new();
    let mut calls = BTreeSet::from([entry]);
    let mut work = vec![entry];
    while let Some(ip) = work.pop() {
        if found.contains_key(&ip) {
            continue;
        }
        let bytes = ip
            .checked_sub(base)
            .and_then(|o| usize::try_from(o).ok())
            .and_then(|o| code.get(o..))
            .filter(|b| !b.is_empty())
            .ok_or(TranslateError::OutOfRange(ip))?;
        let instr = Decoder::with_ip(64, bytes, ip, DecoderOptions::NONE).decode();
        let next = instr.next_ip();
        match instr.flow_control() {
            FlowControl::Next => work.push(next),
            FlowControl::Return => {}
            FlowControl::UnconditionalBranch => work.push(instr.near_branch_target()),
            FlowControl::ConditionalBranch => {
                work.extend([instr.near_branch_target(), next]);
            }
            FlowControl::Call => {
                calls.insert(instr.near_branch_target());
                work.extend([instr.near_branch_target(), next]);
            }
            _ => return Err(unsupported(&instr)),
        }
        found.insert(ip, instr);
    }
    Ok((found, calls))
}

/// Which instructions leave flags that something later may read.
///
/// Backward dataflow to a fixed point. `call` and `ret` count as readers, so
/// flags stay correct across them at the price of an occasional `cfinv`.
fn live_flags(code: &BTreeMap<u64, Instruction>) -> BTreeSet<u64> {
    let mut live_in = BTreeSet::new();
    let mut live_out = BTreeSet::new();
    loop {
        let mut changed = false;
        for (&ip, instr) in code.iter().rev() {
            let next = instr.next_ip();
            let out = match instr.flow_control() {
                FlowControl::Next => live_in.contains(&next),
                FlowControl::UnconditionalBranch => live_in.contains(&instr.near_branch_target()),
                FlowControl::ConditionalBranch => {
                    live_in.contains(&next) || live_in.contains(&instr.near_branch_target())
                }
                _ => true,
            };
            let reads = !matches!(
                instr.flow_control(),
                FlowControl::Next | FlowControl::UnconditionalBranch
            ) || instr.rflags_read() != 0;
            // Every supported flag writer replaces all four tracked flags.
            let writes = matches!(
                instr.mnemonic(),
                Mnemonic::Add
                    | Mnemonic::Sub
                    | Mnemonic::Cmp
                    | Mnemonic::And
                    | Mnemonic::Or
                    | Mnemonic::Xor
                    | Mnemonic::Test
            );
            if out {
                changed |= live_out.insert(ip);
            }
            if reads || (out && !writes) {
                changed |= live_in.insert(ip);
            }
        }
        if !changed {
            return live_out;
        }
    }
}

fn unsupported(instr: &Instruction) -> TranslateError {
    TranslateError::Unsupported(
        instr.ip(),
        format!("{:?} {:?}", instr.mnemonic(), instr.code()),
    )
}

/// Host register for a 32- or 64-bit guest register, and whether it is 64-bit.
fn gpr(instr: &Instruction, reg: Register) -> Result<(u32, bool), TranslateError> {
    if reg.is_gpr64() || reg.is_gpr32() {
        Ok((reg.full_register().number() as u32, reg.is_gpr64()))
    } else {
        Err(unsupported(instr))
    }
}

fn access_size(instr: &Instruction) -> Result<Size, TranslateError> {
    match instr.memory_size().size() {
        1 => Ok(Size::B),
        2 => Ok(Size::H),
        4 => Ok(Size::W),
        8 => Ok(Size::X),
        _ => Err(unsupported(instr)),
    }
}

/// The memory operand of `instr`, as base, index, shift and displacement.
struct Address {
    base: Option<u32>,
    index: Option<(u32, u32)>,
    disp: i64,
}

fn address(instr: &Instruction) -> Result<Address, TranslateError> {
    if instr.segment_prefix() == Register::FS || instr.segment_prefix() == Register::GS {
        return Err(unsupported(instr));
    }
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
    })
}

impl Emitter {
    /// Compute an effective address into `rd`. Never touches the flags.
    fn lea(&mut self, a: &Address, rd: u32) {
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
    fn access(&mut self, a: &Address, size: Size, load: bool, rt: u32) {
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
    fn source(&mut self, instr: &Instruction, op: u32) -> Result<u32, TranslateError> {
        match instr.op_kind(op) {
            OpKind::Register => Ok(gpr(instr, instr.op_register(op))?.0),
            OpKind::Memory => {
                let size = access_size(instr)?;
                self.access(&address(instr)?, size, true, VALUE);
                Ok(VALUE)
            }
            OpKind::Immediate8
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
    fn alu(&mut self, instr: &Instruction, flags_live: bool) -> Result<(), TranslateError> {
        let mnemonic = instr.mnemonic();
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
        // so `source` leaves `VALUE` alone.
        let rd = if discard { ZR } else { dst };

        let immediate = !matches!(instr.op1_kind(), OpKind::Register | OpKind::Memory);
        let small = immediate && instr.immediate(1) < 4096;
        let arithmetic = matches!(mnemonic, Mnemonic::Add | Mnemonic::Sub | Mnemonic::Cmp);
        let sub = mnemonic != Mnemonic::Add;
        if arithmetic && small {
            let imm = instr.immediate(1) as u32;
            self.op(asm::add_sub_imm(wide, sub, true, rd, dst, imm));
        } else {
            let src = self.source(instr, 1)?;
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
        if let Some((a, size)) = &memory
            && !discard
        {
            self.access(a, *size, false, VALUE);
        }
        Ok(())
    }

    fn mov(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        match instr.op0_kind() {
            OpKind::Memory => {
                let size = access_size(instr)?;
                let src = match instr.op1_kind() {
                    OpKind::Register => {
                        let reg = instr.op1_register();
                        // AH..BH are bits 8..16: not a plain low-byte store.
                        if matches!(
                            reg,
                            Register::AH | Register::CH | Register::DH | Register::BH
                        ) {
                            return Err(unsupported(instr));
                        }
                        reg.full_register().number() as u32
                    }
                    _ => self.source(instr, 1)?,
                };
                self.access(&address(instr)?, size, false, src);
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

    fn movzx(&mut self, instr: &Instruction) -> Result<(), TranslateError> {
        let (rd, _) = gpr(instr, instr.op0_register())?;
        if instr.op1_kind() == OpKind::Memory {
            let size = access_size(instr)?;
            self.access(&address(instr)?, size, true, rd);
        } else {
            let reg = instr.op1_register();
            if matches!(
                reg,
                Register::AH | Register::CH | Register::DH | Register::BH
            ) {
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
            Mnemonic::Mov => self.mov(instr)?,
            Mnemonic::Movzx => self.movzx(instr)?,
            Mnemonic::Lea => {
                let (rd, wide) = gpr(instr, instr.op0_register())?;
                let a = address(instr)?;
                self.lea(&a, rd);
                if !wide {
                    self.op(asm::mov(false, rd, rd));
                }
            }
            Mnemonic::Push => {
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
            }
            Mnemonic::Pop => match gpr(instr, instr.op0_register())? {
                (n, true) if n != RSP => self.op(asm::mem_post(Size::X, true, n, RSP, 8)),
                _ => return Err(unsupported(instr)),
            },
            Mnemonic::Jmp if instr.op0_kind() == OpKind::NearBranch64 => {
                self.branch(asm::B, Target::Body(instr.near_branch_target()));
            }
            Mnemonic::Call if instr.op0_kind() == OpKind::NearBranch64 => {
                asm::mov_imm(&mut self.code, ADDR, instr.next_ip());
                self.op(asm::mem_pre(Size::X, false, ADDR, RSP, -8));
                self.branch(asm::BL, Target::CallEntry(instr.near_branch_target()));
            }
            Mnemonic::Ret if instr.op_count() == 0 => {
                self.op(asm::mem_post(Size::X, true, VALUE, RSP, 8));
                self.op(asm::pop_link_pair(ADDR));
                // `eor` + `cbnz` compares without touching the guest flags.
                self.op(asm::logic(true, Logic::Eor, VALUE, VALUE, ADDR));
                self.branch(asm::cbnz(VALUE), Target::ReturnMismatch);
                self.op(asm::RET);
            }
            _ if instr.is_jcc_short_or_near() => {
                let cond = condition(instr.condition_code()).ok_or_else(|| unsupported(instr))?;
                self.branch(asm::b_cond(cond), Target::Body(instr.near_branch_target()));
            }
            _ => return Err(unsupported(instr)),
        }
        Ok(())
    }
}

/// x86 condition → AArch64 condition, given the inverted carry. No parity.
fn condition(code: ConditionCode) -> Option<Cond> {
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

/// Translate the function at `entry` and everything it reaches directly.
/// `code` holds the guest bytes starting at guest address `base`.
pub fn translate(code: &[u8], base: u64, entry: u64) -> Result<Translation, TranslateError> {
    let (instructions, calls) = discover(code, base, entry)?;
    let live = live_flags(&instructions);
    let mut e = Emitter {
        code: Vec::new(),
        fixups: Vec::new(),
    };

    // Offset 0: call the entry function, then report.
    e.branch(asm::BL, Target::CallEntry(entry));
    e.op(asm::hvc(u32::from(EXIT_DONE)));

    let mut bodies = BTreeMap::new();
    let mut expected = None;
    for (&ip, instr) in &instructions {
        // A fall-through must be physically next, or it would run into
        // whatever was emitted after it.
        if expected.is_some_and(|next| next != ip) {
            return Err(TranslateError::Overlap(ip));
        }
        expected = match instr.flow_control() {
            FlowControl::Return | FlowControl::UnconditionalBranch => None,
            _ => Some(instr.next_ip()),
        };
        bodies.insert(ip, e.code.len());
        e.instruction(instr, live.contains(&ip))?;
    }

    let mut call_entries = BTreeMap::new();
    for &target in &calls {
        call_entries.insert(target, e.code.len());
        // Remember both return addresses; `rsp` points at the guest one.
        e.op(asm::mem_scaled(Size::X, true, ADDR, RSP, 0));
        e.op(asm::push_link_pair(ADDR));
        e.branch(asm::B, Target::Body(target));
    }
    let mismatch = e.code.len();
    e.op(asm::hvc(u32::from(EXIT_RETURN_MISMATCH)));

    for &(at, target) in &e.fixups {
        let (to, guest) = match target {
            Target::Body(ip) => (bodies.get(&ip).copied(), ip),
            Target::CallEntry(ip) => (call_entries.get(&ip).copied(), ip),
            Target::ReturnMismatch => (Some(mismatch), entry),
        };
        let to = to.ok_or(TranslateError::OutOfRange(guest))?;
        let slot = e
            .code
            .get_mut(at)
            .ok_or(TranslateError::OutOfRange(guest))?;
        *slot =
            asm::patch(*slot, to as i64 - at as i64).ok_or(TranslateError::OutOfRange(guest))?;
    }

    Ok(Translation {
        code: e.code,
        instructions: instructions.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_instructions_are_errors() {
        // `cpuid; ret`
        let err = translate(&[0x0f, 0xa2, 0xc3], 0x1000, 0x1000);
        assert!(matches!(err, Err(TranslateError::Unsupported(0x1000, _))));
    }

    #[test]
    fn parity_branches_are_refused_not_guessed() {
        // `cmp eax, eax; jp +0; ret`
        let err = translate(&[0x39, 0xc0, 0x7a, 0x00, 0xc3], 0, 0);
        assert!(matches!(err, Err(TranslateError::Unsupported(2, _))));
    }

    #[test]
    fn cfinv_is_emitted_only_for_live_flags() {
        // `add eax, ecx; cmp eax, ecx; ret` — the add's flags are dead.
        let dead = translate(&[0x01, 0xc8, 0x39, 0xc8, 0xc3], 0, 0).expect("translates");
        assert!(!dead.code.contains(&asm::CFINV));
        // `add eax, ecx; ret` — a `ret` counts as a reader.
        let live = translate(&[0x01, 0xc8, 0xc3], 0, 0).expect("translates");
        assert!(live.code.contains(&asm::CFINV));
    }
}
