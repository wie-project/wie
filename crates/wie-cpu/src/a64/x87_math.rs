//! A [`crate::x87_math`] program as AArch64: one scalar SIMD operation each.
//!
//! No guest memory is touched, no branch is taken and nothing sets `NZCV`.
//! Values that do not fit in the scratch registers wait in the vCPU's page,
//! behind the `ymm` upper halves.

use smallvec::SmallVec;

use super::asm;
use super::state::ST;
use super::translate::{ADDR, Emitter, TranslateError, unsupported};
use crate::x87_math::{Op, Program, V};

/// The vector registers a program may use. The guest's are never borrowed: a
/// time slice can end anywhere in here, with the vCPU's state visible.
const SCRATCH: [u32; 6] = [16, 17, 18, 19, 22, 23];
/// Where values that do not fit wait: the slots of the vCPU's page behind the
/// sixteen `ymm` upper halves.
const SPILL: u32 = 16;
/// How many of those the 4 KiB page has.
const SPILL_SLOTS: u32 = 240;
/// Scratch general register constants come through.
const T: u32 = 17;

const FADD: u32 = 0x1E60_2800;
const FSUB: u32 = 0x1E60_3800;
const FMUL: u32 = 0x1E60_0800;
const FDIV: u32 = 0x1E60_1800;
const FMADD: u32 = 0x1F40_0000;
const FRINTN: u32 = 0x1E64_4000;
const FCVTZS: u32 = 0x5EE1_B800;
const SCVTF: u32 = 0x5E61_D800;
const FCMEQ: u32 = 0x5E60_E400;
const FCMGT: u32 = 0x7EE0_E400;
const AND: u32 = 0x0E20_1C00;
const ORR: u32 = 0x0EA0_1C00;
const EOR: u32 = 0x2E20_1C00;
const BSL: u32 = 0x2E60_1C00;
const ADD: u32 = 0x5EE0_8400;
const SUB: u32 = 0x7EE0_8400;
const SHL: u32 = 0x5F40_5400;
const USHR: u32 = 0x7F00_0400;
const SSHR: u32 = 0x5F00_0400;
const FMOV_DX: u32 = 0x9E67_0000;

fn two(base: u32, rd: u32, rn: u32) -> u32 {
    base | (rn << 5) | rd
}

fn three(base: u32, rd: u32, rn: u32, rm: u32) -> u32 {
    base | (rm << 16) | (rn << 5) | rd
}

/// One instruction of a scheduled program.
#[derive(Clone, Copy, Debug)]
enum Step {
    Constant(u32, u64),
    Load(u32, u32),
    Store(u32, u32),
    /// The op, its destination and its operands' registers.
    Compute(Op, u32, [u32; 3]),
}

/// A program with every value assigned a register.
struct Schedule {
    steps: Vec<Step>,
    /// Page slots used, from [`SPILL`] on.
    slots: u32,
}

/// Register allocation over the straight line.
struct Allocator<'a> {
    program: &'a Program,
    steps: Vec<Step>,
    /// The register each value is in, if any.
    home: Vec<Option<u32>>,
    /// The page slot each value has been stored to, if any.
    slot: Vec<Option<u32>>,
    /// What each of [`SCRATCH`] holds.
    held: [Option<usize>; SCRATCH.len()],
    slots: u32,
}

impl Allocator<'_> {
    fn next_use(&self, value: usize, from: usize) -> usize {
        let later = self.program.ops.iter().enumerate().skip(from);
        for (at, op) in later {
            if op
                .operands()
                .into_iter()
                .flatten()
                .any(|v| v.index() == value)
            {
                return at;
            }
        }
        if self.program.outputs.iter().any(|v| v.index() == value) {
            self.program.ops.len()
        } else {
            usize::MAX
        }
    }

    /// A free register for `value`, evicting the one not in `keep` that is
    /// needed furthest ahead. A constant is dropped, to be made again.
    fn take(&mut self, value: usize, at: usize, keep: &[usize]) -> Option<u32> {
        let position = match self.held.iter().position(Option::is_none) {
            Some(free) => free,
            None => {
                let (position, victim) = self
                    .held
                    .iter()
                    .enumerate()
                    .filter_map(|(i, v)| v.filter(|v| !keep.contains(v)).map(|v| (i, v)))
                    .max_by_key(|&(_, v)| {
                        let constant = matches!(self.program.ops.get(v), Some(Op::Const(_)));
                        (self.next_use(v, at), constant)
                    })?;
                let register = *SCRATCH.get(position)?;
                let constant = matches!(self.program.ops.get(victim), Some(Op::Const(_)));
                if !constant && self.slot.get(victim)?.is_none() {
                    let slot = SPILL + self.slots;
                    self.slots += 1;
                    self.steps.push(Step::Store(register, slot));
                    *self.slot.get_mut(victim)? = Some(slot);
                }
                *self.home.get_mut(victim)? = None;
                position
            }
        };
        let register = *SCRATCH.get(position)?;
        *self.held.get_mut(position)? = Some(value);
        *self.home.get_mut(value)? = Some(register);
        Some(register)
    }

    /// `value` in a register.
    fn fetch(&mut self, value: usize, at: usize, keep: &[usize]) -> Option<u32> {
        if let Some(register) = *self.home.get(value)? {
            return Some(register);
        }
        match *self.program.ops.get(value)? {
            Op::Input(n) => Some(ST + u32::from(n)),
            Op::Const(bits) => {
                let register = self.take(value, at, keep)?;
                self.steps.push(Step::Constant(register, bits));
                Some(register)
            }
            _ => {
                let slot = (*self.slot.get(value)?)?;
                let register = self.take(value, at, keep)?;
                self.steps.push(Step::Load(register, slot));
                Some(register)
            }
        }
    }

    /// Free the register of a value nothing from `from` on reads.
    fn release(&mut self, value: usize, from: usize) {
        if self.next_use(value, from) == usize::MAX {
            for held in &mut self.held {
                if *held == Some(value) {
                    *held = None;
                }
            }
        }
    }
}

/// Schedule `program`, leaving output `i` in `into[i]`. `None` if an op cannot
/// get its registers, which six leave room for.
fn schedule(program: &Program, into: &[u32]) -> Option<Schedule> {
    let count = program.ops.len();
    let mut allocator = Allocator {
        program,
        steps: Vec::new(),
        home: vec![None; count],
        slot: vec![None; count],
        held: [None; SCRATCH.len()],
        slots: 0,
    };
    for (at, &op) in program.ops.iter().enumerate() {
        // Inputs stay in the stack registers; constants are made where read.
        if matches!(op, Op::Input(_) | Op::Const(_)) {
            continue;
        }
        let operands: SmallVec<[usize; 3]> =
            op.operands().into_iter().flatten().map(V::index).collect();
        let mut registers = [0; 3];
        for (&value, register) in operands.iter().zip(&mut registers) {
            *register = allocator.fetch(value, at, &operands)?;
        }
        // The destination is none of the operands' registers: no instruction
        // writes one it still has to read.
        let destination = allocator.take(at, at, &operands)?;
        allocator
            .steps
            .push(Step::Compute(op, destination, registers));
        for &value in &operands {
            allocator.release(value, at + 1);
        }
    }
    // In order, and no target holds a later output: `into` names stack
    // registers first, then at most one scratch register.
    for (&output, &to) in program.outputs.iter().zip(into) {
        let from = allocator.fetch(output.index(), count, &[])?;
        allocator.steps.push(Step::Compute(
            Op::Or(output, output),
            to,
            [from, from, from],
        ));
    }
    Some(Schedule {
        steps: allocator.steps,
        slots: allocator.slots,
    })
}

impl Emitter {
    /// Run `program` on `st(0)`/`st(1)`, leaving output `i` in `into[i]`.
    pub(super) fn x87_program(
        &mut self,
        instr: &iced_x86::Instruction,
        program: &Program,
        into: &[u32],
    ) -> Result<(), TranslateError> {
        let schedule = schedule(program, into).ok_or_else(|| unsupported(instr))?;
        debug_assert!(schedule.slots <= SPILL_SLOTS);
        // Constants come through `T`, so the page address stays put.
        self.ymm_page();
        for step in schedule.steps {
            match step {
                Step::Constant(d, bits) => {
                    self.imm(T, bits);
                    self.op(two(FMOV_DX, d, T));
                }
                Step::Load(d, slot) => self.op(asm::vector_mem(true, true, d, ADDR, slot)),
                Step::Store(from, slot) => self.op(asm::vector_mem(true, false, from, ADDR, slot)),
                Step::Compute(op, d, [a, b, c]) => {
                    let word = match op {
                        Op::Input(_) | Op::Const(_) => continue,
                        Op::Add(..) => three(FADD, d, a, b),
                        Op::Sub(..) => three(FSUB, d, a, b),
                        Op::Mul(..) => three(FMUL, d, a, b),
                        Op::Div(..) => three(FDIV, d, a, b),
                        Op::Fma(..) => three(FMADD, d, a, b) | (c << 10),
                        Op::Round(_) => two(FRINTN, d, a),
                        Op::ToInt(_) => two(FCVTZS, d, a),
                        Op::FromInt(_) => two(SCVTF, d, a),
                        Op::Eq(..) => three(FCMEQ, d, a, b),
                        Op::Gt(..) => three(FCMGT, d, a, b),
                        Op::And(..) => three(AND, d, a, b),
                        Op::Or(..) => three(ORR, d, a, b),
                        Op::Xor(..) => three(EOR, d, a, b),
                        Op::Select(..) => {
                            self.op(three(ORR, d, a, a));
                            three(BSL, d, b, c)
                        }
                        Op::IntAdd(..) => three(ADD, d, a, b),
                        Op::IntSub(..) => three(SUB, d, a, b),
                        Op::Shl(_, n) => two(SHL | (n << 16), d, a),
                        Op::Shr(_, n) => two(USHR | ((128 - n) << 16), d, a),
                        Op::Sar(_, n) => two(SSHR | ((128 - n) << 16), d, a),
                    };
                    self.op(word);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::x87_math::{ARCTANGENT, COSINE, F2XM1, FYL2X, FYL2XP1, SINE, SINE_COSINE, TANGENT};

    #[test]
    fn every_program_schedules_without_guest_registers() {
        let stacked = [&*SINE, &*COSINE, &*TANGENT, &*F2XM1, &*FYL2X, &*FYL2XP1];
        let targets: &[u32] = &[ST, 16];
        let programs = stacked
            .into_iter()
            .chain([&*ARCTANGENT])
            .map(|program| (program, targets))
            .chain([(&*SINE_COSINE, &[ST, ST + 1, 16][..])]);
        for (program, targets) in programs {
            let schedule = schedule(program, targets).expect("six registers suffice");
            assert!(schedule.slots <= SPILL_SLOTS, "{} slots", schedule.slots);
            for step in schedule.steps {
                if let Step::Compute(_, destination, _) = step {
                    assert!(SCRATCH.contains(&destination) || targets.contains(&destination));
                }
            }
        }
    }
}
