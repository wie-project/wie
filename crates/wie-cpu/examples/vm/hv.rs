//! The smallest Hypervisor.framework machine that runs translated code at EL1.
//!
//! The lower half of the address space is the guest's: 128 MiB, identity
//! mapped with 4 KiB pages. The upper half holds what the translator owns
//! (vectors, lookup table, shadow return stack, code cache), clear of every
//! user-mode address. x86 memory ordering is on, and any fault is an exit.
//!
//! Guest code runs at EL1, so an access through an upper-half address is not
//! refused as Windows would: code and table are read-only, but reads succeed
//! and the shadow stack is writable.

use std::ffi::c_void;

pub(crate) const MEM_SIZE: u64 = 128 << 20;
/// Free for guest data from here up to [`MEM_SIZE`].
pub(crate) const DATA: u64 = 0x100_0000;
pub(crate) const GUEST_STACK_TOP: u64 = 0x90_0000;

/// Virtual base of the translator's half.
const UPPER: u64 = 0xFFFF_8000_0000_0000;
const UPPER_SIZE: u64 = 32 << 20;
const VECTORS: u64 = 0;
/// Stubs behind the vectors that move `v0`..`v15`, which FFI cannot pass.
const LOAD_VECTORS: u64 = 0x800;
const SAVE_VECTORS: u64 = 0x900;
const VECTORS_SAVED: u16 = 0x10;
/// Where they move them from and to.
const VECTOR_AREA: u64 = 0x30_0000;
pub(crate) const TABLE: u64 = 0x1_0000;
const SHADOW_LOW_GUARD: u64 = 0x11_0000;
const SHADOW_HIGH_GUARD: u64 = 0x21_1000;
/// The slot below the upper guard holds a pair no `ret` matches.
const SHADOW_SENTINEL: u64 = SHADOW_HIGH_GUARD - 16;
pub(crate) const CODE: u64 = 0x40_0000;
pub(crate) const CODE_END: u64 = 0x140_0000;
/// Page tables, beyond the virtual window: only the table walker reads them.
const UPPER_TABLES: u64 = UPPER_SIZE;
const LOWER_TABLES: u64 = UPPER_SIZE + (1 << 20);
const PHYSICAL_SIZE: u64 = UPPER_SIZE + (2 << 20);

#[repr(C)]
struct ExitInfo {
    reason: u32,
    syndrome: u64,
    virtual_address: u64,
    physical_address: u64,
}

const EXIT_REASON_EXCEPTION: u32 = 1;
const REG_PC: u32 = 31;
const REG_FPCR: u32 = 32;
const REG_CPSR: u32 = 34;
const SCTLR_EL1: u16 = 0xc080;
const ACTLR_EL1: u16 = 0xc081;
const CPACR_EL1: u16 = 0xc082;
const TTBR0_EL1: u16 = 0xc100;
const TTBR1_EL1: u16 = 0xc101;
const TCR_EL1: u16 = 0xc102;
const SPSR_EL1: u16 = 0xc200;
const ELR_EL1: u16 = 0xc201;
const ESR_EL1: u16 = 0xc290;
const FAR_EL1: u16 = 0xc300;
const MAIR_EL1: u16 = 0xc510;
const VBAR_EL1: u16 = 0xc600;
const SP_EL1: u16 = 0xe208;
const FAULT_HVC: u64 = 0xfe;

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

/// Guest-visible registers. `gpr` is `rax`..`r15`; `nzcv` is `N Z C V` in bits
/// 31..28.
#[derive(Clone, Copy, Default)]
pub(crate) struct Registers {
    pub gpr: [u64; 16],
    pub xmm: [u128; 16],
    pub nzcv: u64,
}

/// Why the vCPU stopped.
pub(crate) enum Exit {
    /// An `hvc` from translated code, with its immediate and `x16`.
    Call(u16, u64),
    /// A fault in the translated code, at virtual address `far`.
    Fault { syndrome: u64, pc: u64, far: u64 },
}

/// One VM with one vCPU, bound to the thread that created it. A process can
/// create only one.
pub(crate) struct Vm {
    guest: *mut u8,
    upper: *mut u8,
    vcpu: u64,
    exit: *const ExitInfo,
}

fn map(ipa: u64, len: u64) -> Result<*mut u8, String> {
    // SAFETY: a fresh anonymous mapping, checked, that lives as long as the
    // process, then handed to the VM at an unused guest-physical range.
    unsafe {
        let mem = libc::mmap(
            std::ptr::null_mut(),
            len as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_ANON | libc::MAP_PRIVATE,
            -1,
            0,
        );
        if mem == libc::MAP_FAILED {
            return Err("mmap failed".into());
        }
        check(hv_vm_map(mem, ipa, len as usize, 7), "hv_vm_map")?;
        Ok(mem.cast())
    }
}

impl Vm {
    pub(crate) fn new() -> Result<Self, String> {
        // SAFETY: plain FFI with a null configuration.
        unsafe {
            // User-interactive: time a performance core, as Rosetta does.
            pthread_set_qos_class_self_np(0x21, 0);
            check(hv_vm_create(std::ptr::null()), "hv_vm_create (signed?)")?;
        }
        let mut vm = Self {
            guest: map(0, MEM_SIZE)?,
            upper: map(MEM_SIZE, PHYSICAL_SIZE)?,
            vcpu: 0,
            exit: std::ptr::null(),
        };
        vm.build_tables();
        vm.build_vectors();
        vm.build_vector_stubs();
        vm.reset_table();
        // SAFETY: out-pointers are fields of `vm`.
        check(
            unsafe { hv_vcpu_create(&mut vm.vcpu, &mut vm.exit, std::ptr::null()) },
            "hv_vcpu_create",
        )?;
        vm.set_sys(MAIR_EL1, 0xff)?;
        // Both halves: 48-bit, 4 KiB granule, write-back inner shareable,
        // 40-bit physical. TG1 encodes 4 KiB as 0b10, unlike TG0.
        let lower = 16 | (1 << 8) | (1 << 10) | (3 << 12);
        let upper = (16 << 16) | (1 << 24) | (1 << 26) | (3 << 28) | (2 << 30);
        vm.set_sys(TCR_EL1, lower | upper | (2 << 32))?;
        vm.set_sys(TTBR0_EL1, MEM_SIZE + LOWER_TABLES)?;
        vm.set_sys(TTBR1_EL1, MEM_SIZE + UPPER_TABLES)?;
        vm.set_sys(VBAR_EL1, UPPER + VECTORS)?;
        // FP and SIMD usable at EL1.
        vm.set_sys(CPACR_EL1, 3 << 20)?;
        // FPCR.AH and FPCR.NEP: x86 NaN rules, scalar ops keep upper bits.
        vm.set(REG_FPCR, 0b110)?;
        // MMU, data cache, instruction cache.
        let sctlr = vm.sys(SCTLR_EL1)?;
        vm.set_sys(SCTLR_EL1, sctlr | 1 | (1 << 2) | (1 << 12))?;
        // EnTSO: x86 memory ordering.
        let actlr = vm.sys(ACTLR_EL1)?;
        vm.set_sys(ACTLR_EL1, actlr | 2)?;
        Ok(vm)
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
    /// holds this borrow, because `resume` takes `&mut self`.
    pub(crate) fn bytes(&mut self, at: u64, len: usize) -> &mut [u8] {
        assert!(
            at.checked_add(len as u64)
                .is_some_and(|end| end <= MEM_SIZE)
        );
        // SAFETY: inside the mapping, borrowed through `&mut self`.
        unsafe { std::slice::from_raw_parts_mut(self.guest.add(at as usize), len) }
    }

    pub(crate) fn write_u64(&mut self, at: u64, value: u64) {
        self.bytes(at, 8).copy_from_slice(&value.to_le_bytes());
    }

    /// Translator memory at offset `at` of the upper half, or the page tables
    /// beyond it.
    fn upper_bytes(&mut self, at: u64, len: usize) -> &mut [u8] {
        assert!(at + len as u64 <= PHYSICAL_SIZE);
        // SAFETY: inside the mapping, borrowed through `&mut self`.
        unsafe { std::slice::from_raw_parts_mut(self.upper.add(at as usize), len) }
    }

    fn write_upper(&mut self, at: u64, value: u64) {
        self.upper_bytes(at, 8)
            .copy_from_slice(&value.to_le_bytes());
    }

    /// Copy instructions into translator memory and make them fetchable.
    pub(crate) fn write_code(&mut self, at: u64, words: &[u32]) {
        let slots = self.upper_bytes(at, words.len() * 4).as_chunks_mut::<4>().0;
        for (slot, word) in slots.iter_mut().zip(words) {
            *slot = word.to_le_bytes();
        }
        // SAFETY: the range was just checked by `upper_bytes`.
        unsafe { sys_icache_invalidate(self.upper.add(at as usize).cast(), words.len() * 4) }
    }

    /// Virtual address of offset `at` in the upper half.
    pub(crate) fn upper_address(at: u64) -> u64 {
        UPPER + at
    }

    pub(crate) fn set_table_slot(&mut self, slot: u64, guest: u64, host: u64) {
        self.write_upper(TABLE + slot * 16, guest);
        self.write_upper(TABLE + slot * 16 + 8, host);
    }

    fn reset_table(&mut self) {
        for slot in 0..1 << wie_cpu::a64::TABLE_BITS {
            self.set_table_slot(slot, u64::MAX, 0);
        }
    }

    /// Map `[va, va + len)` of the half rooted at `root` to `pa`, in 4 KiB
    /// pages. `next` is the next free table page.
    fn map_pages(
        &mut self,
        root: u64,
        next: &mut u64,
        va: u64,
        pa: u64,
        len: u64,
        read_only: bool,
    ) {
        for page in (0..len).step_by(0x1000) {
            let va = va + page;
            let mut table = root;
            for level in 0..3 {
                let slot = table + ((va >> (39 - 9 * level)) & 0x1ff) * 8;
                let mut entry = [0; 8];
                entry.copy_from_slice(self.upper_bytes(slot, 8));
                let mut entry = u64::from_le_bytes(entry);
                if entry == 0 {
                    entry = (MEM_SIZE + *next) | 3;
                    *next += 0x1000;
                    self.write_upper(slot, entry);
                }
                table = (entry & 0xffff_ffff_f000) - MEM_SIZE;
            }
            // Page, inner shareable, access flag; AP[2] for read-only.
            let attributes = 3 | (3 << 8) | (1 << 10) | (u64::from(read_only) << 7);
            self.write_upper(table + ((va >> 12) & 0x1ff) * 8, (pa + page) | attributes);
        }
    }

    fn build_tables(&mut self) {
        let mut next = LOWER_TABLES + 0x1000;
        self.map_pages(LOWER_TABLES, &mut next, 0, 0, MEM_SIZE, false);
        let mut next = UPPER_TABLES + 0x1000;
        // Everything but the shadow stack is read-only to the guest: a stray
        // store through an upper address faults instead of patching code. The
        // pages around the stack stay unmapped.
        for (from, to, read_only) in [
            (VECTORS, VECTORS + 0x1000, true),
            (TABLE, SHADOW_LOW_GUARD, true),
            (SHADOW_LOW_GUARD + 0x1000, SHADOW_HIGH_GUARD, false),
            (VECTOR_AREA, VECTOR_AREA + 0x1000, false),
            (CODE, CODE_END, true),
        ] {
            self.map_pages(
                UPPER_TABLES,
                &mut next,
                UPPER + from,
                MEM_SIZE + from,
                to - from,
                read_only,
            );
        }
    }

    fn build_vectors(&mut self) {
        let stub = [0xD400_0002 | (FAULT_HVC as u32) << 5];
        for entry in 0..16 {
            self.write_code(VECTORS + entry * 0x80, &stub);
        }
    }

    fn build_vector_stubs(&mut self) {
        // `ldr`/`str qN, [x17, #N * 16]`, then `br x16` or `hvc`.
        let moves = |base: u32| (0..16).map(move |n| base | (n << 10) | (17 << 5) | n);
        let mut load: Vec<u32> = moves(0x3DC0_0000).collect();
        load.push(0xD61F_0200);
        self.write_code(LOAD_VECTORS, &load);
        let mut save: Vec<u32> = moves(0x3D80_0000).collect();
        save.push(0xD400_0002 | u32::from(VECTORS_SAVED) << 5);
        self.write_code(SAVE_VECTORS, &save);
    }

    /// Empty the shadow return stack.
    pub(crate) fn reset_shadow_stack(&mut self) -> Result<(), String> {
        self.write_upper(SHADOW_SENTINEL, 0);
        self.write_upper(SHADOW_SENTINEL + 8, u64::MAX);
        self.set_sys(SP_EL1, UPPER + SHADOW_SENTINEL)
    }

    /// True when `far` is in a page around the shadow stack.
    pub(crate) fn is_shadow_guard(far: u64) -> bool {
        let at = far.wrapping_sub(UPPER);
        (SHADOW_LOW_GUARD..SHADOW_LOW_GUARD + 0x1000).contains(&at)
            || (SHADOW_HIGH_GUARD..SHADOW_HIGH_GUARD + 0x1000).contains(&at)
    }

    /// Load the registers and arrange to start at `pc`.
    pub(crate) fn enter(&mut self, pc: u64, regs: &Registers) -> Result<(), String> {
        for (reg, &value) in (0_u32..).zip(regs.gpr.iter()) {
            self.set(reg, value)?;
        }
        for (i, value) in (0..).zip(regs.xmm) {
            self.upper_bytes(VECTOR_AREA + i * 16, 16)
                .copy_from_slice(&value.to_le_bytes());
        }
        self.set(16, pc)?;
        self.set(17, UPPER + VECTOR_AREA)?;
        self.set(REG_PC, UPPER + LOAD_VECTORS)?;
        // EL1h, interrupts masked, SSBS. Without SSBS loads wait for older
        // stores, and store/reload code runs 2x slower than outside the VM.
        self.set(REG_CPSR, 0x3c5 | (1 << 12) | regs.nzcv)?;
        self.reset_shadow_stack()
    }

    /// The guest registers. Runs a stub, so call it only when execution is
    /// not going to continue.
    pub(crate) fn registers(&mut self) -> Result<Registers, String> {
        let mut regs = Registers {
            nzcv: self.get(REG_CPSR)? & 0xF000_0000,
            ..Registers::default()
        };
        for (reg, value) in (0_u32..).zip(regs.gpr.iter_mut()) {
            *value = self.get(reg)?;
        }
        self.set(17, UPPER + VECTOR_AREA)?;
        self.set(REG_PC, UPPER + SAVE_VECTORS)?;
        match self.resume()? {
            Exit::Call(VECTORS_SAVED, _) => {}
            _ => return Err("could not save the vector registers".into()),
        }
        for (i, value) in (0..).zip(regs.xmm.iter_mut()) {
            let mut bytes = [0; 16];
            bytes.copy_from_slice(self.upper_bytes(VECTOR_AREA + i * 16, 16));
            *value = u128::from_le_bytes(bytes);
        }
        Ok(regs)
    }

    /// Run until the next exit. After [`Exit::Call`] the next `resume`
    /// continues behind the `hvc`.
    pub(crate) fn resume(&mut self) -> Result<Exit, String> {
        let syndrome = loop {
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
        if syndrome == FAULT_HVC {
            return Ok(Exit::Fault {
                syndrome: self.sys(ESR_EL1)?,
                pc: self.sys(ELR_EL1)?,
                far: self.sys(FAR_EL1)?,
            });
        }
        Ok(Exit::Call(syndrome as u16, self.get(16)?))
    }

    /// Leave the exception taken for [`Exit::Fault`] and run the faulting
    /// instruction again.
    pub(crate) fn retry_fault(&mut self) -> Result<(), String> {
        self.set(REG_PC, self.sys(ELR_EL1)?)?;
        self.set(REG_CPSR, self.sys(SPSR_EL1)?)
    }
}
