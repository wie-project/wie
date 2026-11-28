//! Translate on demand: run, and on every lookup miss translate the unit and
//! publish it in the table.

use std::collections::HashMap;

use wie_cpu::a64::{EXIT_LOOKUP, EXIT_UNSUPPORTED, table_slot, translate};

use crate::cases::{SEGMENT_BASE, SEGMENT_REGISTER, SHADOW_FLAGS};
use crate::hv::{Exit, Registers, Vm};

/// A `ret` to this address ends the run. No user-mode code can live there.
pub(crate) const EXIT_ADDRESS: u64 = 0xFFFF_FFFF_FFFF_0000;

pub(crate) struct Engine {
    pub vm: Vm,
    /// Guest address range holding x86 code.
    code: (u64, usize),
    /// Guest address → word offset in the code cache.
    translated: HashMap<u64, usize>,
    words: usize,
    pub units: usize,
    pub lookups: u64,
}

impl Engine {
    pub(crate) fn new(vm: Vm, code_at: u64, code_len: usize) -> Self {
        Self {
            vm,
            code: (code_at, code_len),
            translated: HashMap::new(),
            words: 0,
            units: 0,
            lookups: 0,
        }
    }

    pub(crate) fn host_words(&self) -> usize {
        self.words
    }

    /// The host address of the translation of `guest`, translating if needed.
    fn host_address(&mut self, guest: u64) -> Result<u64, String> {
        let at = match self.translated.get(&guest) {
            Some(&at) => at,
            None => {
                let (base, len) = self.code;
                let table = self.vm.table();
                let translated = &self.translated;
                let unit = translate(
                    self.vm.bytes(base, len),
                    base,
                    guest,
                    self.words,
                    table,
                    &|ip| translated.get(&ip).copied(),
                )
                .map_err(|e| e.to_string())?;
                let at = self.words;
                if at + unit.code.len() > self.vm.code_capacity() {
                    return Err("code cache is full".into());
                }
                self.vm.write_code(self.vm.code_offset(at), &unit.code);
                self.words += unit.code.len();
                self.units += 1;
                self.translated.extend(unit.entries);
                *self
                    .translated
                    .get(&guest)
                    .ok_or_else(|| format!("no translation for {guest:#x}"))?
            }
        };
        Ok(self.vm.code_address(at))
    }

    /// Run from `entry` until a `ret` or `jmp` reaches [`EXIT_ADDRESS`].
    pub(crate) fn run(&mut self, entry: u64, regs: &Registers) -> Result<Registers, String> {
        let pc = self.host_address(entry)?;
        self.vm.enter(pc, regs)?;
        // The segment base the case buffer is reached through; `enter` leaves
        // registers above `x17` alone.
        self.vm.set_gpr(SEGMENT_REGISTER, SEGMENT_BASE)?;
        // Same for the shadow flags, whose direction bit a `std` case sets:
        // iced starts every round from `Rflags::DEFAULT`, where `DF` is clear.
        self.vm.set_gpr(SHADOW_FLAGS, 0)?;
        loop {
            match self.vm.resume()? {
                Exit::Call(EXIT_LOOKUP, guest) => {
                    if guest == EXIT_ADDRESS {
                        return self.vm.registers();
                    }
                    self.lookups += 1;
                    let host = self.host_address(guest)?;
                    self.vm.set_table_slot(table_slot(guest), guest, host);
                }
                Exit::Call(EXIT_UNSUPPORTED, guest) => {
                    return Err(format!("unsupported instruction at {guest:#x}"));
                }
                Exit::Call(code, _) => return Err(format!("unknown exit {code}")),
                // The shadow stack over- or underflowed: its entries only
                // speed `ret` up, so drop them and go on.
                Exit::Fault { far, .. } if Vm::is_shadow_guard(far) => {
                    self.vm.reset_shadow_stack()?;
                    self.vm.retry_fault()?;
                }
                Exit::Fault { syndrome, pc, far } => {
                    return Err(format!(
                        "guest fault: esr {syndrome:#x} elr {pc:#x} far {far:#x}"
                    ));
                }
            }
        }
    }
}
