//! Translate on demand: run, and on every lookup miss translate the unit and
//! publish it in the table.

use std::collections::HashMap;

use wie_cpu::a64::{
    EXIT_DIVIDE, EXIT_INVALID_ACCESS, EXIT_LOOKUP, EXIT_TRAP, EXIT_UNSUPPORTED, TRAP_BREAKPOINT,
    TRAP_STACK_BUFFER_OVERRUN, decode_divide, decode_invalid_access, decode_trap, table_slot,
    translate,
};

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
    /// Shadow-stack guard faults the run loop resolved: the storm an inline
    /// sentinel test is supposed to keep at zero.
    pub shadow_faults: u64,
    /// Registers and shadow flags at the last guest access that faulted.
    pub at_fault: Option<(Registers, u64)>,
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
            shadow_faults: 0,
            at_fault: None,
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
                let ymm_hi = self.vm.ymm_hi_address();
                let translated = &self.translated;
                let unit = translate(
                    self.vm.bytes(base, len),
                    base,
                    guest,
                    self.words,
                    table,
                    ymm_hi,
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
    /// The translator's shadow-flags register: bit 0 odd parity, bit 1 `AF`,
    /// bit 2 `DF`. Read after a run, for the cases that compare those flags.
    pub(crate) fn shadow_flags(&self) -> Result<u64, String> {
        self.vm.gpr(SHADOW_FLAGS)
    }

    /// `PF`/`AF` from the record translated code keeps, into the shadow flags.
    fn settle_flags(&mut self) -> Result<(), String> {
        let pres = self.vm.gpr(wie_cpu::a64::PRES)?;
        let ptmp = self.vm.gpr(wie_cpu::a64::PTMP)?;
        let flags = self.vm.gpr(SHADOW_FLAGS)?;
        let settled = wie_cpu::a64::materialise_flags(flags, pres, ptmp);
        if settled != flags {
            self.vm.set_gpr(SHADOW_FLAGS, settled)?;
        }
        Ok(())
    }

    pub(crate) fn run(&mut self, entry: u64, regs: &Registers) -> Result<Registers, String> {
        let pc = self.host_address(entry)?;
        self.vm.enter(pc, regs)?;
        // The segment base the case buffer is reached through; `enter` leaves
        // registers above `x17` alone.
        self.vm.set_gpr(SEGMENT_REGISTER, SEGMENT_BASE)?;
        // Same for the shadow flags, whose direction bit a `std` case sets:
        // iced starts every round from `Rflags::DEFAULT`, where `DF` is clear.
        self.vm.set_gpr(SHADOW_FLAGS, 1)?;
        // `PF`/`AF` are materialised from this record when the guest stops, so it
        // has to start out describing the flags just written.
        let (pres, ptmp) = wie_cpu::a64::seed_record(1);
        self.vm.set_gpr(wie_cpu::a64::PRES, pres)?;
        self.vm.set_gpr(wie_cpu::a64::PTMP, ptmp)?;
        loop {
            match self.vm.resume()? {
                Exit::Call(EXIT_LOOKUP, guest) => {
                    if guest == EXIT_ADDRESS {
                        self.settle_flags()?;
                        return self.vm.registers();
                    }
                    self.lookups += 1;
                    let host = self.host_address(guest)?;
                    self.vm.set_table_slot(table_slot(guest), guest, host);
                }
                Exit::Call(EXIT_UNSUPPORTED, guest) => {
                    return Err(format!("unsupported instruction at {guest:#x}"));
                }
                // The address guard refused an access that names the
                // translator's own memory rather than the guest's.
                Exit::Call(code, address) if code & 0x0F == EXIT_INVALID_ACCESS => {
                    let (size, store) = decode_invalid_access(code);
                    return Err(format!(
                        "invalid memory access at {address:#x}: {} of {size} bytes",
                        if store { "store" } else { "load" }
                    ));
                }
                // `div`/`idiv` on the cases x86 faults on: the words are the
                // ones `exec::exec_div` uses for the same three, so the check
                // harness can compare the two engines by message.
                Exit::Call(code, ip) if code & 0x0F == EXIT_DIVIDE => {
                    return Err(match decode_divide(code) {
                        1 => format!("divide by zero at {ip:#x}"),
                        3 => "idiv overflow".to_string(),
                        _ => "div overflow".to_string(),
                    });
                }
                // The words are the ones `exec::execute_one` reports the same
                // three traps with, so the check harness can compare the two
                // engines by message.
                Exit::Call(code, ip) if code & 0x0F == EXIT_TRAP => {
                    let what = match decode_trap(code) {
                        TRAP_BREAKPOINT => "breakpoint",
                        TRAP_STACK_BUFFER_OVERRUN => "stack buffer overrun",
                        _ => "illegal instruction",
                    };
                    return Err(format!("{what} at {ip:#x}"));
                }
                Exit::Call(code, _) => return Err(format!("unknown exit {code}")),
                // The harness never arms a slice (the vtimer starts disabled),
                // and a kick needs a second vCPU to come from.
                Exit::Slice => return Err("slice without a timer".into()),
                Exit::Kicked => return Err("kick without a peer".into()),
                // The shadow stack over- or underflowed: its entries only
                // speed `ret` up, so drop them and go on.
                Exit::Fault { far, .. } if Vm::is_shadow_guard(far) => {
                    self.shadow_faults += 1;
                    self.vm.reset_shadow_stack()?;
                    self.vm.retry_fault()?;
                }
                // A fault at an address no guest can own is a return through a
                // forged shadow pair: the pages of the upper half but the cache
                // are `XN`, so `ret` no longer range-checks `x30` and this is
                // where a bad one lands. `x17` still holds the guest return
                // address the pair carried, so resolve it the way `ret`'s
                // mismatch path would.
                Exit::Fault { syndrome, pc, far }
                    if Vm::is_wild_return(syndrome, far, self.vm.gpr(30)?) =>
                {
                    // Above the guest window nothing is mapped except the
                    // translator's own half, and executing that is now blocked
                    // by `XN` — so this is a return through a forged shadow
                    // pair. `x17` still holds the guest return address the pair
                    // carried; resolve it the way `ret`'s mismatch path would.
                    let guest = self.vm.gpr(17)?;
                    if guest == 0 || guest >= crate::hv::MEM_SIZE {
                        return Err(format!(
                            "guest fault: esr {syndrome:#x} elr {pc:#x} far {far:#x}"
                        ));
                    }
                    self.vm.reset_shadow_stack()?;
                    let host = self.host_address(guest)?;
                    self.vm.set_table_slot(table_slot(guest), guest, host);
                    let regs = self.vm.registers()?;
                    self.vm.enter(host, &regs)?;
                }
                Exit::Fault { syndrome, pc, far } => {
                    self.vm.restore_fault_flags()?;
                    self.settle_flags()?;
                    let shadow = self.shadow_flags()?;
                    self.at_fault = Some((self.vm.registers()?, shadow));
                    return Err(format!(
                        "guest fault: esr {syndrome:#x} elr {pc:#x} far {far:#x}"
                    ));
                }
            }
        }
    }
}
