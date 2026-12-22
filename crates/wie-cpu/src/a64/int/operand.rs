//! Address computation and operand reads: `lea`, the load/store path and
//! the register/immediate readers every other integer lowering uses.

use iced_x86::{Instruction, OpKind};

use super::super::asm::{self, Size, ZR};
use super::super::translate::{ADDR, Emitter, IMM, SEG, TranslateError, VALUE, unsupported};
use super::{Address, access_size, address, gpr};
use crate::a64::invalid_access;

impl Emitter {
    /// Compute an effective address into `rd`. Never touches the flags.
    pub(in crate::a64) fn lea(&mut self, a: &Address, rd: u32) {
        self.sum(true, a, rd);
        if a.segment {
            self.op(asm::add_sub(true, false, false, rd, rd, SEG, 0));
        }
    }

    /// Compute the address of an access of `bytes` bytes into `ADDR`, but for
    /// what the access itself adds: the number of times `bytes` returned.
    pub(in crate::a64) fn lea_for(&mut self, a: &Address, bytes: i64) -> u32 {
        let times = a.disp / bytes;
        if a.disp % bytes != 0 || !(1..4096).contains(&times) {
            self.lea(a, ADDR);
            return 0;
        }
        self.lea(&Address { disp: 0, ..*a }, ADDR);
        times as u32
    }

    /// The sum without the segment base, as `lea` wants it, or its low half,
    /// which leaves the high one zero.
    pub(in crate::a64) fn sum(&mut self, wide: bool, a: &Address, rd: u32) {
        // `rd` is written last or from itself only, so it may alias base/index.
        let mut disp = a.disp;
        match (a.base, a.index) {
            (Some(b), Some((i, s))) => self.op(asm::add_sub(wide, false, false, rd, b, i, s)),
            (None, Some((i, s))) => self.op(asm::add_sub(wide, false, false, rd, ZR, i, s)),
            (Some(b), None) if disp == 0 => self.op(asm::mov(wide, rd, b)),
            (Some(b), None) if disp.unsigned_abs() < 4096 => {
                let imm = disp.unsigned_abs() as u32;
                self.op(asm::add_sub_imm(wide, disp < 0, false, rd, b, imm));
                return;
            }
            (Some(b), None) => {
                asm::mov_imm(&mut self.code, IMM, disp as u64);
                self.op(asm::add_sub(wide, false, false, rd, b, IMM, 0));
                return;
            }
            (None, None) => {
                let value = disp as u64;
                let value = if wide { value } else { value & 0xffff_ffff };
                asm::mov_imm(&mut self.code, rd, value);
                disp = 0;
            }
        }
        if disp == 0 {
        } else if disp.unsigned_abs() < 4096 {
            let imm = disp.unsigned_abs() as u32;
            self.op(asm::add_sub_imm(wide, disp < 0, false, rd, rd, imm));
        } else {
            asm::mov_imm(&mut self.code, IMM, disp as u64);
            self.op(asm::add_sub(wide, false, false, rd, rd, IMM, 0));
        }
    }

    /// Load or store `rt` at the memory operand, in one access where the
    /// addressing mode allows it. Clobbers `ADDR` and `IMM` only.
    pub(in crate::a64) fn access(&mut self, a: &Address, size: Size, load: bool, rt: u32) {
        if a.segment {
            // The base is a runtime value, so it goes through `ADDR` — which the
            // exit paths only use between instructions.
            asm::mov_imm(&mut self.code, ADDR, a.disp as u64);
            if let Some(base) = a.base {
                self.op(asm::add_sub(true, false, false, ADDR, ADDR, base, 0));
            }
            if let Some((index, shift)) = a.index {
                self.op(asm::add_sub(true, false, false, ADDR, ADDR, index, shift));
            }
            self.op(asm::add_sub(true, false, false, ADDR, ADDR, SEG, 0));
            self.guard(None, 1 << size as u32, load);
            self.op(asm::mem_unscaled(size, load, rt, ADDR, 0));
            return;
        }
        if a.base.is_none() && a.index.is_none() {
            asm::mov_imm(&mut self.code, ADDR, a.disp as u64);
            if a.disp as u64 >> 63 == 1 {
                // A fixed address in the translator's half: no test to emit,
                // this access can never be a guest one.
                self.op(super::super::trap(invalid_access(size as u32, !load)));
                return;
            }
            self.op(asm::mem_scaled(size, load, rt, ADDR, 0));
            return;
        }
        let bytes = 1_i64 << (size as u32);
        match (a.base, a.index) {
            (Some(b), None) if a.disp >= 0 && a.disp % bytes == 0 && a.disp / bytes < 4096 => {
                self.guard(Some(b), 1 << size as u32, load);
                let index = (a.disp / bytes) as u32;
                self.op(asm::mem_scaled(size, load, rt, b, index));
            }
            (Some(b), None) if (-256..256).contains(&a.disp) => {
                self.guard(Some(b), 1 << size as u32, load);
                self.op(asm::mem_unscaled(size, load, rt, b, a.disp as i32));
            }
            // Base and indexed register in one word, which the guard cannot
            // check: see `mem_indexed`. So this form survives only when there
            // is no guard to emit.
            (Some(b), Some((i, s)))
                if a.disp == 0
                    && (s == 0 || s == size as u32)
                    && !crate::a64::translate::guard_enabled() =>
            {
                self.op(asm::mem_indexed(size, load, rt, b, i, s != 0));
            }
            // The same, with a displacement: the displacement goes into a copy
            // of the base and the index into the access's register-offset
            // field, which is two words where folding the whole sum into `ADDR`
            // takes three. `add` immediate is in bytes, so the access's own
            // scale cancels out of the comparison.
            (Some(b), Some((i, s)))
                if (s == 0 || s == size as u32)
                    && a.disp != 0
                    && a.disp.unsigned_abs() < 4096
                    && !crate::a64::translate::guard_enabled() =>
            {
                let imm = a.disp.unsigned_abs() as u32;
                self.op(asm::add_sub_imm(true, a.disp < 0, false, ADDR, b, imm));
                self.op(asm::mem_indexed(size, load, rt, ADDR, i, s != 0));
            }
            _ => {
                // Base and index together, or a displacement no folded form
                // takes: the sum is the address, and it is the sum that must be
                // tested (a scaled index can carry a clear top bit into a set
                // one).
                let index = self.lea_for(a, bytes);
                self.guard(None, 1 << size as u32, load);
                self.op(asm::mem_scaled(size, load, rt, ADDR, index));
            }
        }
    }

    /// A register holding the source operand `op` of a 32/64-bit instruction.
    /// Memory sources are loaded into `VALUE`, immediates into `IMM`.
    pub(in crate::a64) fn source(
        &mut self,
        instr: &Instruction,
        op: u32,
    ) -> Result<u32, TranslateError> {
        match instr.op_kind(op) {
            OpKind::Register => Ok(gpr(instr, instr.op_register(op))?.0),
            OpKind::Memory => {
                let size = access_size(instr)?;
                self.access(&address(instr)?, size, true, VALUE);
                Ok(VALUE)
            }
            OpKind::Immediate8
            | OpKind::Immediate16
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
}
