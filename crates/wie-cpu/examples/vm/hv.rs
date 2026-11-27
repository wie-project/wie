//! The smallest Hypervisor.framework machine that runs translated code at EL1:
//! identity-mapped 4 KiB pages, x86 memory ordering, and a vector table that
//! turns any fault into a reported exit. Setup follows `tools/hv-probe/probe.c`.

use std::ffi::c_void;

pub(crate) const MEM_SIZE: u64 = 128 << 20;
const VECTORS: u64 = 0x4000;
pub(crate) const CODE: u64 = 0x1_0000;
const CODE_END: u64 = 0x10_0000;
const TABLES: u64 = 0x20_0000;
/// Free for guest data from here up to [`MEM_SIZE`].
pub(crate) const DATA: u64 = 0x100_0000;
pub(crate) const GUEST_STACK_TOP: u64 = 0x90_0000;
const SHADOW_STACK_TOP: u64 = 0xB0_0000;
const FAULT_HVC: u64 = 0xfe;

#[repr(C)]
struct ExitInfo {
    reason: u32,
    syndrome: u64,
    virtual_address: u64,
    physical_address: u64,
}

const EXIT_REASON_EXCEPTION: u32 = 1;
const REG_PC: u32 = 31;
const REG_CPSR: u32 = 34;
const SCTLR_EL1: u16 = 0xc080;
const ACTLR_EL1: u16 = 0xc081;
const TTBR0_EL1: u16 = 0xc100;
const TCR_EL1: u16 = 0xc102;
const MAIR_EL1: u16 = 0xc510;
const VBAR_EL1: u16 = 0xc600;
const SP_EL1: u16 = 0xe208;

#[link(name = "Hypervisor", kind = "framework")]
unsafe extern "C" {
    fn hv_vm_create(config: *const c_void) -> i32;
    fn hv_vm_map(uva: *mut c_void, ipa: u64, size: usize, flags: u64) -> i32;
    fn hv_vcpu_create(vcpu: *mut u64, exit: *mut *const ExitInfo, config: *const c_void) -> i32;
    fn hv_vcpu_run(vcpu: u64) -> i32;
    fn hv_vcpu_set_reg(vcpu: u64, reg: u32, value: u64) -> i32;
    fn hv_vcpu_get_reg(vcpu: u64, reg: u32, value: *mut u64) -> i32;
    fn hv_vcpu_set_sys_reg(vcpu: u64, reg: u16, value: u64) -> i32;
    fn hv_vcpu_get_sys_reg(vcpu: u64, reg: u16, value: *mut u64) -> i32;
}

unsafe extern "C" {
    fn sys_icache_invalidate(start: *mut c_void, len: usize);
    fn pthread_set_qos_class_self_np(class: u32, priority: i32) -> i32;
}

fn check(code: i32, what: &str) -> Result<(), String> {
    if code == 0 {
        Ok(())
    } else {
        Err(format!("{what} failed: {code:#x}"))
    }
}

/// One VM with one vCPU, bound to the thread that created it. A process can
/// create only one.
pub(crate) struct Vm {
    mem: *mut u8,
    vcpu: u64,
    exit: *const ExitInfo,
}

pub(crate) struct Registers {
    /// `x0`..`x15`: the guest's `rax`..`r15`.
    pub gpr: [u64; 16],
    /// `N Z C V` in bits 31..28.
    pub nzcv: u64,
}

impl Vm {
    pub(crate) fn new() -> Result<Self, String> {
        // SAFETY: plain FFI; every pointer passed is a live local or the
        // mapping created here, which lives as long as the process.
        unsafe {
            // User-interactive: time a performance core, as Rosetta does.
            pthread_set_qos_class_self_np(0x21, 0);
            check(hv_vm_create(std::ptr::null()), "hv_vm_create (signed?)")?;
            let mem = libc::mmap(
                std::ptr::null_mut(),
                MEM_SIZE as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_ANON | libc::MAP_PRIVATE,
                -1,
                0,
            );
            if mem == libc::MAP_FAILED {
                return Err("mmap failed".into());
            }
            check(hv_vm_map(mem, 0, MEM_SIZE as usize, 7), "hv_vm_map")?;
            let mut vm = Self {
                mem: mem.cast(),
                vcpu: 0,
                exit: std::ptr::null(),
            };
            vm.build_tables();
            vm.build_vectors();
            check(
                hv_vcpu_create(&mut vm.vcpu, &mut vm.exit, std::ptr::null()),
                "hv_vcpu_create",
            )?;
            vm.set_sys(MAIR_EL1, 0xff)?;
            // 4 KiB granule, 48-bit VA, write-back inner shareable, no TTBR1.
            vm.set_sys(
                TCR_EL1,
                16 | (1 << 8) | (1 << 10) | (3 << 12) | (1 << 23) | (2 << 32),
            )?;
            vm.set_sys(TTBR0_EL1, TABLES)?;
            vm.set_sys(VBAR_EL1, VECTORS)?;
            // MMU, data cache, instruction cache.
            let sctlr = vm.sys(SCTLR_EL1)?;
            vm.set_sys(SCTLR_EL1, sctlr | 1 | (1 << 2) | (1 << 12))?;
            // EnTSO: x86 memory ordering.
            let actlr = vm.sys(ACTLR_EL1)?;
            vm.set_sys(ACTLR_EL1, actlr | 2)?;
            Ok(vm)
        }
    }

    fn set_sys(&self, reg: u16, value: u64) -> Result<(), String> {
        // SAFETY: `vcpu` was created on this thread.
        check(
            unsafe { hv_vcpu_set_sys_reg(self.vcpu, reg, value) },
            "set_sys_reg",
        )
    }

    fn sys(&self, reg: u16) -> Result<u64, String> {
        let mut value = 0;
        // SAFETY: as above.
        check(
            unsafe { hv_vcpu_get_sys_reg(self.vcpu, reg, &mut value) },
            "get_sys_reg",
        )?;
        Ok(value)
    }

    fn set(&self, reg: u32, value: u64) -> Result<(), String> {
        // SAFETY: as above.
        check(unsafe { hv_vcpu_set_reg(self.vcpu, reg, value) }, "set_reg")
    }

    fn get(&self, reg: u32) -> Result<u64, String> {
        let mut value = 0;
        // SAFETY: as above.
        check(
            unsafe { hv_vcpu_get_reg(self.vcpu, reg, &mut value) },
            "get_reg",
        )?;
        Ok(value)
    }

    /// Guest memory at `[at, at + len)`. The vCPU is stopped whenever the host
    /// holds this borrow, because `run` takes `&mut self`.
    pub(crate) fn bytes(&mut self, at: u64, len: usize) -> &mut [u8] {
        assert!(
            at.checked_add(len as u64)
                .is_some_and(|end| end <= MEM_SIZE)
        );
        // SAFETY: inside the mapping, borrowed through `&mut self`.
        unsafe { std::slice::from_raw_parts_mut(self.mem.add(at as usize), len) }
    }

    pub(crate) fn write_u64(&mut self, at: u64, value: u64) {
        self.bytes(at, 8).copy_from_slice(&value.to_le_bytes());
    }

    fn write_words(&mut self, at: u64, words: &[u32]) {
        let slots = self.bytes(at, words.len() * 4).as_chunks_mut::<4>().0;
        for (slot, word) in slots.iter_mut().zip(words) {
            *slot = word.to_le_bytes();
        }
        // SAFETY: the range was just checked by `bytes`.
        unsafe { sys_icache_invalidate(self.mem.add(at as usize).cast(), words.len() * 4) }
    }

    pub(crate) fn load_code(&mut self, words: &[u32]) -> Result<(), String> {
        if CODE + words.len() as u64 * 4 > CODE_END {
            return Err("translated code does not fit".into());
        }
        self.write_words(CODE, words);
        Ok(())
    }

    /// Identity map of [`MEM_SIZE`] as 4 KiB pages through four levels.
    fn build_tables(&mut self) {
        let (l1, l2, l3) = (TABLES + 0x1000, TABLES + 0x2000, TABLES + 0x3000);
        self.write_u64(TABLES, l1 | 3);
        self.write_u64(l1, l2 | 3);
        for i in 0..MEM_SIZE >> 21 {
            self.write_u64(l2 + i * 8, (l3 + i * 0x1000) | 3);
        }
        for page in 0..MEM_SIZE >> 12 {
            // Page, inner shareable, access flag.
            self.write_u64(l3 + page * 8, (page << 12) | 3 | (3 << 8) | (1 << 10));
        }
    }

    fn build_vectors(&mut self) {
        // mrs x0, esr_el1; mrs x1, elr_el1; mrs x2, far_el1; hvc #FAULT
        let stub = [
            0xD538_5200,
            0xD538_4021,
            0xD538_6002,
            0xD400_0002 | (FAULT_HVC as u32) << 5,
        ];
        for entry in 0..16 {
            self.write_words(VECTORS + entry * 0x80, &stub);
        }
    }

    /// Run the loaded code from its start until it exits with an `hvc`, and
    /// return that immediate with the registers.
    pub(crate) fn run(&mut self, regs: &Registers) -> Result<(u16, Registers), String> {
        for (reg, &value) in (0_u32..).zip(regs.gpr.iter()) {
            self.set(reg, value)?;
        }
        self.set(REG_PC, CODE)?;
        // EL1h, interrupts masked, SSBS. Without SSBS loads wait for older
        // stores, and store/reload code runs 2x slower than outside the VM.
        self.set(REG_CPSR, 0x3c5 | (1 << 12) | regs.nzcv)?;
        self.set_sys(SP_EL1, SHADOW_STACK_TOP)?;
        let code = loop {
            // SAFETY: `vcpu` belongs to this thread; `exit` points at the
            // structure Hypervisor.framework fills for it.
            let info = unsafe {
                check(hv_vcpu_run(self.vcpu), "hv_vcpu_run")?;
                &*self.exit
            };
            if info.reason != EXIT_REASON_EXCEPTION {
                continue;
            }
            if info.syndrome >> 26 != 0x16 {
                return Err(format!(
                    "unexpected exit: syndrome {:#x} pc {:#x} ipa {:#x}",
                    info.syndrome,
                    self.get(REG_PC)?,
                    info.physical_address
                ));
            }
            break info.syndrome & 0xffff;
        };
        if code == FAULT_HVC {
            return Err(format!(
                "guest fault: esr {:#x} elr {:#x} far {:#x}",
                self.get(0)?,
                self.get(1)?,
                self.get(2)?
            ));
        }
        let mut gpr = [0; 16];
        for (reg, value) in (0_u32..).zip(gpr.iter_mut()) {
            *value = self.get(reg)?;
        }
        let nzcv = self.get(REG_CPSR)? & 0xF000_0000;
        Ok((code as u16, Registers { gpr, nzcv }))
    }
}
