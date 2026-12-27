//! The smallest Hypervisor.framework machine that runs translated code at EL1.
//!
//! One [`Vm`] is one vCPU: a session opens with [`Vm::new`] (which shares the
//! process's single hypervisor VM — see [`crate::vm::space`]) and its guest
//! threads join it with [`Vm::attach`]. What the vCPUs of one session share is
//! [`VmShared`], the per-session half of the machine: its arenas, its stage-1
//! tables, its vCPU slots and its translation-drop log.
//!
//! The lower half of the address space is the guest's, in 4 KiB pages: a
//! [`crate::vm::Mirror`] fills it for an engine, [`Vm::map_flat`] and
//! [`Vm::map_guest`] for the harness. The upper half holds what the translator owns
//! (vectors, lookup table, shadow return stack, code cache), clear of every
//! user-mode address. x86 memory ordering is on, and any fault is an exit.
//!
//! Guest code runs at EL1, so an access through an upper-half address is not
//! refused as Windows would: code and table are read-only, but reads succeed
//! and the shadow stack is writable.
//!
//! # Two ways to map guest memory
//!
//! [`Vm::map_guest`] gives a page in this module's own window — what the
//! `examples/vm` harness uses, because it owns its guest code and nothing else.
//! [`crate::vm::Mirror`] instead points stage-1 entries at pages that belong to
//! [`crate::GuestMemory`], which is where a real engine's memory lives.

#![allow(unsafe_code)] // Hypervisor.framework and `mmap` FFI, like `mem/`.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::counters::TranslationCounters;
use super::mirror::Mirror;
use super::space;
use super::store::TranslationStore;

pub const MEM_SIZE: u64 = 128 << 20;
/// Free for guest data from here up to [`MEM_SIZE`].
pub const DATA: u64 = 0x100_0000;
pub const GUEST_STACK_TOP: u64 = 0x90_0000;

/// Guest-physical window for [`Vm::map_guest`]'s pages. Outside the
/// identity-mapped arena on purpose: a VA mapped here has no second, writable
/// name through the flat window, so a page's protection is the only way in.
///
/// An offset into a session's span, like [`MEM_SIZE`] and [`PHYSICAL_SIZE`]: the
/// session's own start is added by [`VmShared::ipa`].
pub(crate) const IMAGE_IPA: u64 = 2304 << 20;
pub(crate) const IMAGE_WINDOW: u64 = 64 << 20;

/// Where guest pages that belong to a [`crate::GuestMemory`] get their
/// guest-physical addresses. One window for the whole process, shared by every
/// session: a page belongs to one session's memory, so only the addresses are
/// shared, never the bytes. `TCR_EL1.IPS` is 40-bit (1 TiB), so 64 GiB fits with
/// room to spare and costs nothing until attached.
pub(crate) const HOST_IPA: u64 = 3 << 30;
pub(crate) const HOST_WINDOW: u64 = 64 << 30;

/// Virtual base of the translator's half.
const UPPER: u64 = 0xFFFF_8000_0000_0000;
/// Room for every slot's regions: the per-slot areas below the code cache, then
/// a code cache for every slot. Anonymous memory, so an unused slot costs
/// address space only — a slot maps its cache when its vCPU comes up, and never
/// touches the words of one that did not.
const UPPER_SIZE: u64 = (CODE_BASE + SLOTS as u64 * CODE_STRIDE).next_multiple_of(1 << 20);
const VECTORS: u64 = 0;
/// vCPUs the machine can host, one per thread: each has its own code cache,
/// lookup table, vector area and shadow stack, because all four hold addresses
/// that belong to that vCPU's translations.
/// 64 is what Hypervisor.framework allows on current Apple cores; a guest thread
/// past that, or past what the host allows, runs interpreted.
pub const SLOTS: u32 = 64;

/// Per-slot strides. The lookup table is fixed at `2^TABLE_BITS` 16-byte slots
/// by the emitted lookup, so it cannot be shrunk per vCPU; a shadow frame is 16
/// bytes, so 256 KiB less its guard page is a deep stack.
const TABLE_STRIDE: u64 = 1 << 20;
const SHADOW_STRIDE: u64 = 0x4_0000;
/// The unmapped bottom of each shadow stack. A push past the end faults there
/// instead of landing in the next slot's live pairs, and so does a `ret` past
/// the sentinel of the slot below.
const SHADOW_GUARD: u64 = 0x1000;
/// One vCPU's code cache. Sized for a working set that does not have to be
/// flushed at every overflow: a segment is a 64th of it, so a recycle costs
/// what fits in L2 rather than the whole cache. A VSCodium renderer translated
/// its units five times over in half of this; twice this saved it little more.
const CODE_STRIDE: u64 = 32 << 20;

/// Where each per-slot region starts, in the upper window. The vectors page
/// stays shared: it is read-only and identical for every vCPU.
const VECTOR_BASE: u64 = 0x1000;
const TABLE_BASE: u64 = 0x10_0000;
const SHADOW_BASE: u64 = TABLE_BASE + SLOTS as u64 * TABLE_STRIDE;
/// One unmapped page before the code cache: a `ret` past the last slot's
/// sentinel walks *up*, and without it that walk reads instruction words as
/// saved pairs (`recursion past the shadow stack` caught it).
const CODE_BASE: u64 = SHADOW_BASE + SLOTS as u64 * SHADOW_STRIDE + 0x1000;
/// One page per slot holding the upper 128 bits of `ymm0`..`ymm15` (16 bytes
/// each, in register order). Unlike the vector area it is mapped EL0 read-write:
/// translated code loads and stores it directly, because NEON registers are 128
/// bits wide and `v16`..`v31` are all taken (`a64` register map).
const YMM_BASE: u64 = VECTOR_BASE + SLOTS as u64 * 0x1000;
const YMM_STRIDE: u64 = 0x1000;
const _: () = assert!(YMM_BASE + SLOTS as u64 * YMM_STRIDE <= TABLE_BASE);
const _: () = assert!(CODE_BASE + SLOTS as u64 * CODE_STRIDE <= UPPER_SIZE);
const _: () = assert!(MEM_SIZE + PHYSICAL_SIZE <= IMAGE_IPA);
const _: () = assert!(IMAGE_IPA + IMAGE_WINDOW <= HOST_IPA);
const _: () = assert!(HOST_IPA + HOST_WINDOW <= 1 << 40);
// Apple Silicon `hv_vm_map` requires host-page (16 KiB) alignment on size.
const _: () = assert!(PHYSICAL_SIZE.is_multiple_of(0x4000));

/// The registers a translated guest instruction's lowering keeps its own values
/// in, from `ADDR` to `PTMP` (`a64::translate`): no guest register is among
/// them, and the `hvc` convention spends `x16`/`x17` on top.
///
/// They are what a [`Exit::Slice`] park has to carry, because a guest
/// instruction is several host words and the timer cuts between host words: the
/// host work between two legs — the register-file read, the vector loads — runs
/// stubs that use `x17` as the address of the vector area and `x16` as a branch
/// target. Restoring only `pc`/`PSTATE` there resumes the rest of the lowering
/// with a table index, a store address or a branch target made of the vector
/// area's address.
const SCRATCH_FIRST: u32 = 16;
const SCRATCH_LAST: u32 = 25;
const SCRATCH_REGS: usize = (SCRATCH_LAST - SCRATCH_FIRST + 1) as usize;

/// Where a [`Exit::Slice`] cut the vCPU, whole enough to resume: see
/// [`Vm::park_slice`] and [`Vm::resume_slice`].
#[derive(Clone, Copy)]
pub struct Parked {
    pc: u64,
    pstate: u64,
    scratch: [u64; SCRATCH_REGS],
}

impl Parked {
    /// The host address the run was cut at, for the engine's
    /// guest-instruction attribution.
    #[must_use]
    pub fn pc(&self) -> u64 {
        self.pc
    }
}

/// Stubs behind the vectors that move `v0`..`v15`, which FFI cannot pass.
const LOAD_VECTORS: u64 = 0x800;
const SAVE_VECTORS: u64 = 0x900;
const VECTORS_SAVED: u16 = 0x10;
/// Loads `v0`..`v15` from a slot's vector area and stops, without branching.
///
/// Distinct from every other stub: this one and [`Vm::TLBI_STUB`] must not share
/// an address *or* an `hvc` immediate, because both are entered by setting `PC`
/// rather than by branching, so a collision is a silent no-op that still looks
/// like success.
const LOAD_ONLY_VECTORS: u64 = 0xb00;
const VECTORS_LOADED: u16 = 0x12;
const LOAD_V0: u64 = 0xc00;
const V0_LOADED: u16 = 0x13;
/// Page tables, beyond the virtual window: only the table walker reads them.
const UPPER_TABLES: u64 = UPPER_SIZE;
const LOWER_TABLES: u64 = UPPER_SIZE + (1 << 20);
/// Table pages come from one pool, which a large sparse guest draws on.
pub(crate) const PHYSICAL_SIZE: u64 = UPPER_SIZE + (35 << 20);

/// `hvc` immediate of the stub that flushes the TLB.
const TLBI_HVC: u16 = 0x11;

#[repr(C)]
struct ExitInfo {
    reason: u32,
    syndrome: u64,
    virtual_address: u64,
    physical_address: u64,
}

const EXIT_REASON_EXCEPTION: u32 = 1;
/// The vtimer armed by [`Vm::arm_slice`] became pending; the exit masks it.
const EXIT_REASON_VTIMER: u32 = 2;
/// An empty [`VmShared`] vCPU slot; see its `vcpus` field.
const NO_VCPU: u64 = u64::MAX;
/// A [`VmShared`] `running` word for a vCPU outside a guest run.
const NOT_RUNNING: u64 = u64::MAX;
/// How long [`Vm::shoot_down_peers`] waits for peers before it gives up, and
/// how often it kicks the ones it is still waiting for. Long, because giving up
/// is a correctness hole, not a slowdown: a kicked peer answers as soon as its
/// host thread is scheduled, which a loaded host can delay by many slices.
const SHOOT_DOWN_WAIT: Duration = Duration::from_secs(1);
const SHOOT_DOWN_REKICK: Duration = Duration::from_micros(200);
/// A peer thread called `hv_vcpus_exit` on this vCPU: it stopped at an
/// instruction boundary, mid-unit, so its owner can apply the invalidation the
/// kick is about ([`Vm::kick_peers`]).
const EXIT_REASON_CANCELED: u32 = 0;
/// How many `hv_vcpus_exit` handles one kick can carry.
const KICK_BATCH: usize = SLOTS as usize;
const REG_PC: u32 = 31;
const REG_FPCR: u32 = 32;
const REG_FPSR: u32 = 33;
const REG_CPSR: u32 = 34;
const SCTLR_EL1: u16 = 0xc080;
const ACTLR_EL1: u16 = 0xc081;
const CPACR_EL1: u16 = 0xc082;
const CNTKCTL_EL1: u16 = 0xc708;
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
const SP_EL0: u16 = 0xc208;
const FAULT_HVC: u64 = 0xfe;

/// Guest code runs at EL0 (`WIE_VM_EL0=1`), which is the only free form of the
/// upper-half guard: with `AP[1]` clear on the translator's pages and set on the
/// guest's, the hardware refuses a translated access to the code cache, the
/// lookup table or the shadow stack, for every access size and for SIMD as well,
/// at no cost in the translation. The three things translated code must still
/// reach are mapped EL0 too — the table read-only, the cache read-only and
/// executable, the shadow stack and the `ymm` upper-half page read-write — so what this takes away from a guest
/// is exactly the addresses it has no business naming: the vectors and the
/// per-vCPU vector area stay EL1.
#[must_use]
pub fn el0() -> bool {
    crate::a64::el0_guest()
}

/// `PSTATE` for translated code: EL0t (or EL1h) with interrupts masked and
/// `SSBS`, carrying the guest's condition flags.
#[must_use]
fn pstate(nzcv: u64) -> u64 {
    (if el0() { 0x3c0 } else { 0x3c5 }) | (1 << 12) | (nzcv & 0xF000_0000)
}
/// The intermediate-physical granule `hv_vm_map` works in: the default 16 KiB,
/// kept on purpose — see [`Vm::attach_host`].
pub const IPA_GRANULE: u64 = 0x4000;

#[link(name = "Hypervisor", kind = "framework")]
unsafe extern "C" {
    fn hv_vm_create(config: *const c_void) -> i32;
    fn hv_vm_map(uva: *mut c_void, ipa: u64, size: usize, flags: u64) -> i32;
    fn hv_vm_unmap(ipa: u64, size: usize) -> i32;
    fn hv_vcpu_create(vcpu: *mut u64, exit: *mut *const ExitInfo, config: *const c_void) -> i32;
    fn hv_vcpu_run(vcpu: u64) -> i32;
    fn hv_vcpus_exit(vcpus: *mut u64, count: u32) -> i32;
    fn hv_vcpu_set_reg(vcpu: u64, reg: u32, value: u64) -> i32;
    fn hv_vcpu_get_reg(vcpu: u64, reg: u32, value: *mut u64) -> i32;
    fn hv_vcpu_set_sys_reg(vcpu: u64, reg: u16, value: u64) -> i32;
    fn hv_vcpu_get_sys_reg(vcpu: u64, reg: u16, value: *mut u64) -> i32;
    fn hv_vcpu_get_simd_fp_reg(vcpu: u64, reg: u32, value: *mut u128) -> i32;
    fn hv_vcpu_set_vtimer_mask(vcpu: u64, vtimer_is_masked: bool) -> i32;
    fn hv_vcpu_get_vtimer_offset(vcpu: u64, vtimer_offset: *mut u64) -> i32;
    fn hv_vcpu_destroy(vcpu: u64) -> i32;
    fn hv_vm_get_max_vcpu_count(max_vcpu_count: *mut u32) -> i32;
}

/// `CNTV_CTL_EL0` and its compare, in Hypervisor.framework's sysreg encoding
/// (`op0 << 14 | op1 << 11 | CRn << 7 | CRm << 3 | op2`). The compare is the
/// *absolute* `CNTV_CVAL_EL0`: the relative `CNTV_TVAL_EL0` and the counter
/// itself are both rejected with `HV_BAD_ARGUMENT`.
const CNTV_CVAL: u16 = 0xdf1a;
const CNTV_CTL: u16 = 0xdf19;
/// The virtual timer's interrupt enable bit of `CNTV_CTL`.
const CNTV_CTL_ENABLE: u64 = 1;

#[repr(C)]
struct MachTimebaseInfo {
    numer: u32,
    denom: u32,
}

unsafe extern "C" {
    fn sys_icache_invalidate(start: *mut c_void, len: usize);
    fn pthread_set_qos_class_self_np(class: u32, priority: i32) -> i32;
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut MachTimebaseInfo) -> i32;
}

/// Let every other thread go before this one.
pub(super) fn run_in_background() {
    // SAFETY: FFI to libSystem. Utility: the efficiency cores, throttled disk.
    let _status = unsafe { pthread_set_qos_class_self_np(0x11, 0) };
}

/// Counter ticks for `ns` nanoseconds.
///
/// The virtual counter runs at exactly the `mach_absolute_time` rate — only the
/// offset differs (`hv_vcpu.h`: `CNTVCT_EL0 = mach_absolute_time() -
/// vtimer_offset`), so one timebase conversion covers both the clock and the
/// deadline.
fn counter_ticks(ns: u64) -> u64 {
    static RATIO: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
    // `ns = ticks * numer / denom`, so `ticks = ns * denom / numer`.
    let (numer, denom) = *RATIO.get_or_init(|| {
        let mut info = MachTimebaseInfo { numer: 1, denom: 1 };
        // SAFETY: `info` is a live out-parameter of the documented C layout.
        let rc = unsafe { mach_timebase_info(&mut info) };
        if rc == 0 && info.numer != 0 && info.denom != 0 {
            (u64::from(info.numer), u64::from(info.denom))
        } else {
            (1, 1)
        }
    });
    ns.saturating_mul(denom) / numer
}

fn check(code: i32, what: &str) -> Result<(), String> {
    if code == 0 {
        Ok(())
    } else {
        Err(format!("{what} failed: {code:#x}"))
    }
}

/// vCPUs the framework says one VM may hold (`hv_vm_get_max_vcpu_count`), or 0
/// before the VM exists. Read once, at [`create_vm`].
static MAX_VCPUS: AtomicU32 = AtomicU32::new(0);

/// Live vCPUs in this process, across every session.
///
/// The only resource a guest thread needs and cannot share: one per guest
/// thread, on the thread that runs it. When this reaches [`max_vcpus`] every
/// further engine falls back to the interpreter, so it is the number that
/// explains `HV_NO_RESOURCES` (`0xfae94005`) and the number the reuse policies
/// are judged by.
static LIVE_VCPUS: AtomicU32 = AtomicU32::new(0);

/// How many vCPUs one VM may hold, or 0 when that is still unknown (no VM has
/// been created, or the framework refused to say).
#[must_use]
pub fn max_vcpus() -> u32 {
    MAX_VCPUS.load(Ordering::Acquire)
}

/// How many vCPUs are live in this process right now, across every session.
#[must_use]
pub fn live_vcpus() -> u32 {
    LIVE_VCPUS.load(Ordering::Acquire)
}

/// The vCPU budget as one line, for a log that has to explain a fallback.
#[must_use]
pub fn vcpu_budget() -> String {
    format!("{}/{} vCPUs", live_vcpus(), max_vcpus())
}

/// `hv_vcpu_create`'s answer (`0xfae94005`) when the VM has no vCPU left to give
/// this process.
const HV_NO_RESOURCES: i32 = -85_377_019;

/// How long a thread the framework refused waits for a peer to give a vCPU back
/// before it settles for the interpreter.
///
/// A vCPU is the one per-guest-thread resource Hypervisor.framework will not
/// share, and the limit is real: `hv_vm_get_max_vcpu_count` reports 64 on this
/// host, while one Chromium browser process and its children hold ~47 between
/// them (measured, see `child_spawn`'s `vcpus=` lines). So a refusal is usually
/// TRANSIENT — a guest thread that just ran `ExitThread` has not destroyed its
/// vCPU yet, and the caller is a `CreateThread` (or a guest child) that only
/// needs the slot that thread is about to release. Waiting a moment for it is
/// strictly better than the alternative: the interpreter, which runs a Chromium
/// child's boot in seconds instead of milliseconds and never recovers for the
/// life of that thread.
///
/// It is deliberately a wait, not a pool: a vCPU cannot be handed between host
/// threads (the framework binds one to the thread that created it), so the only
/// reuse available is "the thread that owned it destroyed it".
const VCPU_WAIT: Duration = Duration::from_millis(2_000);

/// Bumped whenever a vCPU is destroyed, so a refused thread can wait for one
/// instead of polling.
static VCPU_FREED: Mutex<u64> = Mutex::new(0);
static VCPU_FREED_CV: Condvar = Condvar::new();

/// Guest threads the framework refused that are waiting in [`create_vcpu`]
/// for a peer to give a vCPU back.
static VCPU_WAITERS: AtomicU32 = AtomicU32::new(0);

/// vCPUs kept free for a thread that starts or wakes: once fewer remain, a
/// blocked thread gives its vCPU back ([`vcpu_pressure`]).
///
/// Sized for a burst: one message through a Chromium session wakes several
/// threads of several processes at once, and each that finds no vCPU free waits
/// for a parked one to notice.
const VCPU_RESERVE: u32 = 16;

/// Whether a blocked guest thread should give its vCPU back: a thread
/// is waiting for one, or the VM is within [`VCPU_RESERVE`] of its limit.
///
/// One Chromium session (browser, GPU, network, renderer, utilities sharing
/// the VM) runs more guest threads than Hypervisor.framework has vCPUs, and
/// almost all of them are blocked at any moment; under pressure a blocked
/// thread holds none, so the ones running always have one.
#[must_use]
pub fn vcpu_pressure() -> bool {
    let max = max_vcpus();
    max != 0
        && (VCPU_WAITERS.load(Ordering::Acquire) > 0
            || live_vcpus().saturating_add(VCPU_RESERVE) >= max)
}

/// Counts one thread in [`VCPU_WAITERS`] for as long as it waits.
struct Waiting;

impl Waiting {
    fn enter() -> Self {
        VCPU_WAITERS.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        VCPU_WAITERS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Tell every refused thread that a vCPU was just destroyed.
fn announce_vcpu_freed() {
    match VCPU_FREED.lock() {
        Ok(mut generation) => *generation = generation.wrapping_add(1),
        Err(poisoned) => {
            let mut generation = poisoned.into_inner();
            *generation = generation.wrapping_add(1);
        }
    }
    VCPU_FREED_CV.notify_all();
}

/// What `hv_vm_create` is reported as when it refuses, including the code a
/// missing entitlement produces, which the tests and the CLI both key on.
const CREATE_FAILED: &str =
    "hv_vm_create (0xfae94007: no hypervisor entitlement; `cargo build` adds it)";

/// The framework's default intermediate-physical address size, in bits: 64 GiB
/// of IPA space, which the layout below does not fit in.
const DEFAULT_IPA_BITS: u32 = 36;

/// The macOS-13 entry points that size the IPA space, if this host exports them.
///
/// Resolved with `dlsym` rather than linked: a strong reference to a symbol the
/// running system does not have kills the process the first time it is called,
/// and on an older host the default 36-bit space still hosts a single guest
/// perfectly well — only a second session would not fit.
#[derive(Clone, Copy)]
struct IpaConfig {
    create: unsafe extern "C" fn() -> *mut c_void,
    max_size: unsafe extern "C" fn(*mut u32) -> i32,
    set_size: unsafe extern "C" fn(*mut c_void, u32) -> i32,
    /// `os_release`, which every `OS_OBJECT_RETURNS_RETAINED` result of the
    /// framework is freed with.
    release: unsafe extern "C" fn(*mut c_void),
}

fn ipa_config() -> Option<IpaConfig> {
    static RESOLVED: std::sync::OnceLock<Option<IpaConfig>> = std::sync::OnceLock::new();
    *RESOLVED.get_or_init(|| {
        // SAFETY: `dlsym` lookups only; each signature is the documented
        // prototype of the symbol it is bound to, and a symbol that is absent
        // (an older macOS) yields `None` instead of a call through a dangling
        // pointer.
        unsafe {
            let symbol = |name: &std::ffi::CStr| libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr());
            let create = symbol(c"hv_vm_config_create");
            let max_size = symbol(c"hv_vm_config_get_max_ipa_size");
            let set_size = symbol(c"hv_vm_config_set_ipa_size");
            let release = symbol(c"os_release");
            if [create, max_size, set_size, release].contains(&std::ptr::null_mut()) {
                return None;
            }
            Some(IpaConfig {
                create: std::mem::transmute::<*mut c_void, unsafe extern "C" fn() -> *mut c_void>(
                    create,
                ),
                max_size: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut u32) -> i32>(
                    max_size,
                ),
                set_size: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(*mut c_void, u32) -> i32,
                >(set_size),
                release: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void)>(
                    release,
                ),
            })
        }
    })
}

/// Create the process's one hypervisor VM, with the largest intermediate
/// physical address space the host offers.
///
/// Called once, by [`space::machine`], which caches the answer: a second
/// `hv_vm_create` in one process fails with `HV_BUSY` (`0xfae94002`) however
/// soon the first one succeeded.
///
/// # Why the IPA size is set, not defaulted
///
/// `hv_vm_create` with no configuration sizes the IPA space to the framework's
/// *default* — 36 bits, 64 GiB — where [`Vm::bring_up`]'s `TCR_EL1.IPS` says 40
/// and the layouts here assume it. Two things need the room: a 64 GiB
/// `GuestMemory` window ([`HOST_IPA`]), and one 2.3 GiB span per guest session
/// ([`space`]). A map above the configured size is refused with
/// `HV_BAD_ARGUMENT`, which is how a guest child came to fall back to the
/// interpreter under the *default* configuration.
pub(super) fn create_vm() -> Result<(), String> {
    // SAFETY: FFI. A null configuration selects the default 16 KiB
    // intermediate-physical granule (see `attach_host`); a real one is released
    // with `os_release` once `hv_vm_create` has copied it, which is what the
    // framework documents.
    unsafe {
        let Some(api) = ipa_config() else {
            return check(hv_vm_create(std::ptr::null()), CREATE_FAILED);
        };
        let config = (api.create)();
        if config.is_null() {
            return check(hv_vm_create(std::ptr::null()), CREATE_FAILED);
        }
        let mut bits = 0_u32;
        let sized = (api.max_size)(&mut bits) == 0
            && bits > DEFAULT_IPA_BITS
            && (api.set_size)(config, bits) == 0;
        let code = if sized {
            hv_vm_create(config)
        } else {
            // A host that will not size it keeps the default, and the layout's
            // own bounds report what does not fit.
            hv_vm_create(std::ptr::null())
        };
        (api.release)(config);
        if sized && code != 0 {
            tracing::debug!(bits, code = %format!("{code:#x}"), "sized IPA space refused");
        }
        check(code, CREATE_FAILED)?;
        // The one number that bounds how many guest threads can run translated:
        // a guest child that cannot get a vCPU falls back to the interpreter,
        // which is 100x slower, so the budget is recorded once and logged with
        // every failure it explains.
        let mut max = 0_u32;
        if hv_vm_get_max_vcpu_count(&mut max) == 0 {
            MAX_VCPUS.store(max, Ordering::Release);
            tracing::info!(
                max_vcpus = max,
                slots = SLOTS,
                "hypervisor VM created: vCPU budget"
            );
        }
        Ok(())
    }
}

/// Guest-visible registers. `gpr` is `rax`..`r15`; `nzcv` is `N Z C V` in bits
/// 31..28.
#[derive(Clone, Copy, Default)]
pub struct Registers {
    pub gpr: [u64; 16],
    pub xmm: [u128; 16],
    pub nzcv: u64,
    pub x87: [f64; 8],
    pub x87_sw: u16,
    pub x87_cw: u16,
    pub mxcsr: u32,
}

/// Why the vCPU stopped.
pub enum Exit {
    /// An `hvc` from translated code, with its immediate and `x16`.
    Call(u16, u64),
    /// A fault in the translated code, at virtual address `far`.
    Fault { syndrome: u64, pc: u64, far: u64 },
    /// The slice deadline [`Vm::arm_slice`] set ran out mid-run. The vCPU is
    /// parked on the next instruction of translated code, its state intact;
    /// [`Vm::pstate`] and [`Vm::pc`] say where, so the caller can end the
    /// slice and resume it later.
    Slice,
    /// A peer thread invalidated guest code and kicked this vCPU out of its run
    /// ([`Vm::kick_peers`]). Parked on the next instruction of translated code,
    /// like [`Exit::Slice`], but the point is the invalidation: the owner drops
    /// what the kick is about before it runs anything else.
    Kicked,
}

/// What a vCPU told its peers about guest code bytes that may have changed.
#[derive(Clone)]
pub(crate) enum CodeDrop {
    /// Every translation: the whole cache went.
    All,
    /// The bytes of each guest range may have changed.
    Ranges(Vec<(u64, u64)>),
}

/// Events a peer that last saw generation `seen` applies, or `None` when its
/// cache cannot be brought up to date from the log and it has to drop
/// everything.
pub(crate) type CodeDrops = Vec<(u64, CodeDrop)>;

/// How many invalidation events the log keeps. A peer that falls further
/// behind than this — it would have to stall across this many drops — gives
/// up the log and drops its whole cache, which is what it did before the log
/// existed. VSCodium's renderer makes about a thousand in half a minute, in
/// bursts, and a thread asleep through one falls far behind.
const CODE_DROP_LOG: usize = 1024;

/// The parts of the machine that belong to the process rather than to a thread:
/// the stage-2 mappings, the stage-1 tables inside them, the per-slot regions,
/// and the bookkeeping that says what those tables currently point at. Every
/// vCPU of the machine holds this behind one [`Arc`], so a second vCPU on
/// another thread shares the tables and the guest's bytes — which *are*
/// `GuestMemory`'s own pages — and owns only its slot.
pub struct VmShared {
    /// The process's one VM, which this session has a span of.
    machine: Arc<space::Machine>,
    /// Start of this session's guest-physical span. Every address this type
    /// maps into the VM is `ipa_base + offset`, where the offset is
    /// [`MEM_SIZE`], [`IMAGE_IPA`] and friends: the layout inside a span is the
    /// same for every session, so guest *virtual* addresses are too (stage 1,
    /// and therefore `TTBR0_EL1`/`TTBR1_EL1`, is per session).
    ipa_base: u64,
    /// The guest arena, the translator's half, and the image window, each
    /// unmapped from the VM and released to the host when the session goes.
    guest: Region,
    upper: Region,
    image: Region,
    /// Next unused 4 KiB page of the lower root's tables and next unused page
    /// of the flat window. Both only ever grow, so an `AtomicU64` per counter is
    /// enough: two threads racing for a page get different pages, and which one
    /// wins does not matter.
    next_lower_table: AtomicU64,
    next_image_page: AtomicU64,
    /// `(va, pa, len)` of everything [`Vm::map_guest`] mapped, for the host
    /// to write an image through.
    mapped: Mutex<Vec<(u64, u64, u64)>>,
    /// What stage 1 currently points at. One per session, not per vCPU: two
    /// engines syncing the same tables against their own idea of them would
    /// each skip updates the other made, and a page left writable after a
    /// `VirtualProtect` is how a guest stumbles into its own code.
    mirror: Mutex<Mirror>,
    /// Bit `n` set: slot `n` has a live vCPU.
    slots: AtomicU64,
    /// Slot `n`'s `hv_vcpu_t`, so any thread can kick it out of its run
    /// ([`Vm::kick_peers`]): a vCPU's translations are its own thread's to drop,
    /// and nothing else can make that thread notice a peer's invalidation
    /// before the end of the run it is in. A kick stays inside the session: a
    /// child guest's code never translates into its parent's caches.
    ///
    /// [`NO_VCPU`] marks an empty slot, not 0: the framework numbers vCPUs from
    /// 0, so the first one created — the main guest thread's — is handle 0, and
    /// a 0 sentinel left it the one vCPU no peer's code drop ever kicked.
    vcpus: [AtomicU64; SLOTS as usize],
    /// Bumped whenever a stage-1 descriptor changes. The TLB is per-vCPU and
    /// only its own thread may flush it, so the vCPU that moved a page cannot
    /// shoot down its peers: each of them compares this against what it last
    /// flushed and does its own flush at its next resume.
    stage1: AtomicU64,
    /// Slot `n`'s vCPU, while it runs guest code: the `stage1` generation its
    /// TLB was last flushed for. [`NOT_RUNNING`] outside a run — such a vCPU
    /// flushes at its next [`Vm::resume`] before running anything, so only
    /// the running ones hold a stale entry a shoot-down has to wait out.
    running: [AtomicU64; SLOTS as usize],
    /// Slot `n`'s vCPU, while it runs guest code: the code generation it had
    /// caught up with when it entered the run, or `u64::MAX` for a stub run,
    /// which executes no guest code. Read beside `running` by
    /// [`Vm::wait_code_drop`].
    code_entered: [AtomicU64; SLOTS as usize],
    /// Bumped whenever a vCPU drops the translations of a guest address range.
    ///
    /// Translated code is per-vCPU and only its own thread may touch it, so a
    /// `VirtualFree`/`VirtualProtect`/`FlushInstructionCache` on one thread
    /// cannot reach a peer's copy — the same shoot-down `stage1` carries, kept
    /// separate because `stage1` moves on every demand fault and a translation
    /// drop for each of those would throw a thread's whole cache away for a
    /// page that only just appeared. Per session (and per process for the
    /// single-guest case, which is every run without guest children): two guest
    /// processes have disjoint address spaces, so a drop in one names code the
    /// other never held.
    code: AtomicU64,
    /// One [`CodeDrop`] per generation of `code`: what changed, so a peer can
    /// drop only the translations the change names instead of everything it
    /// holds. Appended under the lock before the bump, so a peer that observes
    /// the bump observes the event that goes with it.
    drops: Mutex<Vec<(u64, CodeDrop)>>,
    /// What translating costs this session; `None` without a profile.
    pub(super) counters: Option<Arc<TranslationCounters>>,
    /// The units the process's vCPUs translated, for each other to place.
    pub(super) store: &'static TranslationStore,
}

/// One region of a session's guest-physical span: the host mapping, which the
/// VM sees at `[ipa, ipa + len)`.
///
/// Owns both halves of the mapping — `hv_vm_map` of the host bytes and the
/// `mmap` itself — so a session that fails halfway through opening, or that is
/// dropped, leaves nothing mapped and nothing allocated behind.
struct Region {
    host: *mut u8,
    ipa: u64,
    len: u64,
}

impl Region {
    /// Map `len` fresh anonymous bytes into the VM at the guest-physical range
    /// starting at `ipa`.
    fn map(ipa: u64, len: u64) -> Result<Self, String> {
        // SAFETY: a fresh anonymous mapping, checked, handed to the VM at an
        // unused guest-physical range; `release` is its only unmap.
        let host = unsafe {
            let host = anon(len)?;
            check(hv_vm_map(host.cast(), ipa, len as usize, 7), "hv_vm_map")?;
            host
        };
        Ok(Self { host, ipa, len })
    }

    fn bytes(&self) -> *mut u8 {
        self.host
    }

    /// Drop the mapping, both halves. Idempotent, so `Drop` and an explicit
    /// teardown can both call it.
    fn release(&mut self) {
        if self.len == 0 {
            return;
        }
        // SAFETY: `ipa`/`len` are the range `Region::map` created, and `host`
        // is its mapping, which nothing else frees.
        unsafe {
            check(hv_vm_unmap(self.ipa, self.len as usize), "hv_vm_unmap").ok();
            libc::munmap(self.host.cast(), self.len as usize);
        }
        self.len = 0;
    }
}

impl Drop for Region {
    fn drop(&mut self) {
        self.release();
    }
}

impl VmShared {
    /// Open a guest session: reserve a guest-physical span of the process's VM
    /// and map this session's arenas into it.
    fn open() -> Result<Arc<Self>, String> {
        let machine = space::machine()?;
        let ipa_base = machine.alloc_span()?;
        match Self::map_arenas(Arc::clone(&machine), ipa_base) {
            Ok(shared) => Ok(Arc::new(shared)),
            Err(e) => {
                machine.free_span(ipa_base);
                Err(e)
            }
        }
    }

    fn map_arenas(machine: Arc<space::Machine>, ipa_base: u64) -> Result<Self, String> {
        let ipa = |at: u64| ipa_base + at;
        Ok(Self {
            machine,
            ipa_base,
            guest: Region::map(ipa(0), MEM_SIZE)?,
            upper: Region::map(ipa(MEM_SIZE), PHYSICAL_SIZE)?,
            image: Region::map(ipa(IMAGE_IPA), IMAGE_WINDOW)?,
            next_lower_table: AtomicU64::new(LOWER_TABLES + 0x1000),
            next_image_page: AtomicU64::new(0),
            mapped: Mutex::new(Vec::new()),
            mirror: Mutex::new(Mirror::new()),
            slots: AtomicU64::new(0),
            vcpus: std::array::from_fn(|_| AtomicU64::new(NO_VCPU)),
            stage1: AtomicU64::new(0),
            running: std::array::from_fn(|_| AtomicU64::new(NOT_RUNNING)),
            code_entered: std::array::from_fn(|_| AtomicU64::new(u64::MAX)),
            code: AtomicU64::new(0),
            drops: Mutex::new(Vec::new()),
            counters: TranslationCounters::open(),
            store: TranslationStore::shared(),
        })
    }

    /// Guest-physical address of offset `at` of this session's span, where `at`
    /// is an offset of the guest arena, the image window or anything else
    /// mapped at its span offset.
    fn ipa(&self, at: u64) -> u64 {
        self.ipa_base + at
    }

    /// Guest-physical address of offset `at` of the translator's half — the
    /// region that starts at [`MEM_SIZE`] of the span: the vectors, a vCPU's
    /// slot, and the stage-1 tables at [`LOWER_TABLES`]/[`UPPER_TABLES`].
    fn upper_ipa(&self, at: u64) -> u64 {
        self.ipa_base + MEM_SIZE + at
    }

    /// Arena offset of the translator's half for guest-physical `pa`: the
    /// inverse of [`VmShared::upper_ipa`], for the offsets [`Vm::page_table`]
    /// records in the level tables.
    fn upper_offset(ipa_base: u64, pa: u64) -> u64 {
        pa - ipa_base - MEM_SIZE
    }

    /// Publish a translation drop and kick `kick_mask`'s vCPUs out of their run.
    ///
    /// The event joins the log before the generation bump, both under the log
    /// lock, so a peer that observes the bump also observes the event the bump
    /// is about. Release on the bump pairs with the Acquire in
    /// [`Vm::code_generation`]: a thread that observes it must also observe the
    /// bytes the event is about.
    fn publish_drop(&self, drop: CodeDrop, kick_mask: u64) -> u64 {
        if let Some(counters) = &self.counters {
            counters.code_drop();
        }
        let generation = {
            let mut log = crate::lock::lock_unpoisoned(&self.drops);
            let generation = self.code.load(Ordering::Relaxed) + 1;
            log.push((generation, drop));
            let stale = log.len().saturating_sub(CODE_DROP_LOG);
            log.drain(..stale);
            // SeqCst: the store half of the pair `Vm::resume` loads after it
            // publishes `running` ([`Vm::wait_code_drop`]).
            self.code.fetch_add(1, Ordering::SeqCst);
            generation
        };
        // A peer inside one run of translated code would otherwise keep running
        // what this drop names until the run ends, which is a slice deadline
        // away — or never, on a host whose timer registers are missing.
        self.kick_slots(kick_mask);
        generation
    }

    /// Publish that the guest bytes of `[start, end)` may have changed, from a
    /// thread that owns no vCPU of this session.
    ///
    /// A cross-process `WriteProcessMemory`/`VirtualProtectEx` runs on the
    /// caller's thread against the target's [`crate::GuestMemory`], so the
    /// target's own engines never see the write go past them: without this the
    /// page's translations keep running the bytes that were replaced, which for
    /// a sandbox patching its child's `ntdll` stub means the interceptor is
    /// never entered. The caller cannot drop a translation — that is each
    /// vCPU's own thread — so it publishes the range and kicks every live vCPU,
    /// and each of them applies the drop through its own `catch_up` before it
    /// runs another unit.
    ///
    /// A writer that names an empty range has nothing to invalidate.
    pub fn publish_code_written(&self, start: u64, end: u64) -> u64 {
        if end <= start {
            return self.code.load(Ordering::Acquire);
        }
        self.publish_drop(CodeDrop::Ranges(vec![(start, end)]), !0)
    }

    /// Stop every vCPU whose slot bit is set in `kick_mask` at its next
    /// instruction boundary, so its owner applies a translation drop before it
    /// runs any more of what the drop names ([`Exit::Kicked`]).
    ///
    /// An unresponsive handle (the vCPU went away under us) is not an error:
    /// the slot bit is what says it was alive, and the translation drop is
    /// correct without it.
    fn kick_slots(&self, kick_mask: u64) {
        let mut handles = [0_u64; KICK_BATCH];
        let mut count = 0_usize;
        let live = self.slots.load(Ordering::Acquire) & kick_mask;
        for (slot, handle) in self.vcpus.iter().enumerate() {
            if live & (1 << slot) == 0 {
                continue;
            }
            let handle = handle.load(Ordering::Acquire);
            if handle != NO_VCPU {
                handles[count] = handle;
                count += 1;
            }
        }
        if count == 0 {
            return;
        }
        let count = u32::try_from(count).unwrap_or(u32::MAX);
        // SAFETY: `handles` is `count` handles this machine published, and one
        // that a peer released under us is answered with an error, not a fault.
        if let Err(e) = check(
            unsafe { hv_vcpus_exit(handles.as_mut_ptr(), count) },
            "hv_vcpus_exit",
        ) {
            // A vCPU that went away under us is not this drop's problem: its
            // translations went with its slot.
            tracing::debug!(error = %e, "hv_vcpus_exit on a dead vCPU");
        }
    }

    /// What stage 1 currently points at, for an engine about to sync it.
    pub(crate) fn mirror(&self) -> std::sync::MutexGuard<'_, Mirror> {
        crate::lock::lock_unpoisoned(&self.mirror)
    }
}

impl Drop for VmShared {
    fn drop(&mut self) {
        // Order matters: everything this session mapped has to leave the VM
        // before its span is offered to another session, or that session's
        // `hv_vm_map` lands on top of these pages.
        self.guest.release();
        self.upper.release();
        self.image.release();
        let (mapped, released): (Vec<(u64, u64)>, Vec<(u64, u64)>) = {
            let mirror = crate::lock::lock_unpoisoned(&self.mirror);
            (
                mirror.attached_runs().collect(),
                mirror.released_runs().collect(),
            )
        };
        for (ipa, len) in mapped {
            // SAFETY: names guest-physical ranges this session's mirror mapped
            // and no other session holds.
            unsafe {
                check(hv_vm_unmap(ipa, len as usize), "hv_vm_unmap").ok();
            }
            self.machine.free_host(ipa, len);
        }
        // Windows of dead arenas are already unmapped; only their addresses go
        // back.
        for (ipa, len) in released {
            self.machine.free_host(ipa, len);
        }
        self.machine.free_span(self.ipa_base);
    }
}

// SAFETY: the three [`Region`]s are anonymous mappings this session made once
// in [`VmShared::open`] and that only its own `Drop` frees; everything mutable
// behind them is either write-once or reached through an atomic or a mutex.
// Sharing them across threads is the point of the type: the guest's threads run
// on one memory.
unsafe impl Send for VmShared {}
unsafe impl Sync for VmShared {}

/// Take a free slot, or `None` when the machine is full.
fn take_slot(slots: &AtomicU64) -> Option<u32> {
    let mut current = slots.load(Ordering::Acquire);
    loop {
        if current.count_ones() >= SLOTS {
            return None;
        }
        let slot = (!current).trailing_zeros();
        match slots.compare_exchange_weak(
            current,
            current | 1 << slot,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return Some(slot),
            Err(now) => current = now,
        }
    }
}

fn release_slot(slots: &AtomicU64, slot: u32) {
    slots.fetch_and(!(1 << slot), Ordering::Release);
}

/// Where the host side of the boundary spends its time, for `WIE_VM_STATS`.
#[derive(Default)]
pub struct Cost {
    pub open_ns: u64,
    pub runs: u64,
    pub run_ns: u64,
}

/// One vCPU on top of the shared machine, bound to the thread that created it.
pub struct Vm {
    shared: Arc<VmShared>,
    /// Which of the [`SLOTS`] this vCPU is: it owns that slot's code cache,
    /// lookup table, vector area and shadow stack.
    slot: u32,
    vcpu: u64,
    exit: *const ExitInfo,
    /// The [`VmShared::stage1`] generation this vCPU's TLB is up to date with.
    stage1_seen: u64,
    /// Whether [`Vm::resume`] reports a vtimer activation as [`Exit::Slice`].
    /// Guest code runs report it; the register-file and TLB stubs absorb it,
    /// because their caller expects its own exit and the auto-set mask keeps
    /// the rest of the run uncut either way.
    slice_reports: bool,
    /// True while the vtimer is already armed and unmasked. Avoids re-writing
    /// `CNTV_CVAL`/`CNTV_CTL` and unmasking on every short WinAPI leg; cleared
    /// when `EXIT_REASON_VTIMER` fires (which auto-masks the timer).
    slice_armed: bool,
    /// A slice expired inside a stub run, which absorbed it. Reported by the
    /// next [`Vm::resume`] of guest code: the timer stays masked until the
    /// runtime's next leg re-arms it, and a guest thread spinning without an
    /// API call has no next leg — dropping the expiry left it in the guest for
    /// good, past `ExitProcess` and every termination check.
    slice_pending: bool,
    /// A peer's kick landed in a stub run, which restarts on it instead of
    /// reporting it. Reported by the next [`Vm::resume`] of guest code: the
    /// flush stub `resume` runs when stage 1 moved is exactly where a code
    /// drop's kick arrives (the store fault that published the drop moved
    /// stage 1 first), and absorbing it there let the vCPU run on into the
    /// translation the drop named.
    kick_pending: bool,
    /// Set by [`Vm::enter_stub`]: the next [`Vm::resume`] runs a stub, not
    /// guest code, and reports no pending kick or slice into it.
    stub_run: bool,
    /// The code generation the engine's translations are up to date with
    /// ([`Vm::set_code_seen`]). A guest run never starts behind it.
    code_seen: u64,
    /// The last [`Exit::Kicked`] came from [`Vm::resume`] itself, before any
    /// guest code ran ([`Vm::take_unentered_kick`]).
    unentered_kick: bool,
    /// `CNTVCT_EL0`'s origin on this vCPU (`CNTVCT = mach_absolute_time -
    /// vtimer_offset`), so a slice deadline can be armed from the host clock.
    vtimer_offset: u64,
    pub cost: Cost,
    /// `WIE_VM_STATS` is set: only then is the clock read around every run.
    timed: bool,
    /// `hv_vcpu_create` succeeded and [`LIVE_VCPUS`] counts this vCPU. A refused
    /// attach drops a `Vm` that never had one: `vcpu` is then 0, a valid id of
    /// some other thread's vCPU, so [`Drop`] must not destroy or uncount it.
    created: bool,
    /// The vCPU's state while [`Vm::release_vcpu`] has given the vCPU back;
    /// `None` while one is held. The slot (code cache, lookup table, shadow
    /// stack) stays this `Vm`'s throughout.
    released: Option<Box<ReleasedVcpu>>,
}

/// Everything a guest thread's vCPU holds across a host stop, saved so the
/// vCPU can be destroyed while the thread blocks and recreated after.
///
/// The system registers `bring_up` sets are fixed and reapplied by
/// [`Vm::configure`]; what varies is the general registers (`x16`..`x25` carry
/// translator scratch, the others guest state and pinned bases), the vector
/// registers the translator keeps live (the 26 [`SAVE_VECTORS`] slots, stored
/// raw), the FP control/status words, and the EL1 stack and return state.
struct ReleasedVcpu {
    x: [u64; 31],
    pc: u64,
    cpsr: u64,
    fpcr: u64,
    fpsr: u64,
    sp_el0: u64,
    sp_el1: u64,
    elr_el1: u64,
    spsr_el1: u64,
    /// In [`Vm::vector_area`] slot order: `v0..v15`, `v24..v31`, `v20`, `v21`.
    vectors: [u128; 26],
}

/// The vector register held in each [`Vm::vector_area`] slot.
const VECTOR_SLOT_REGS: [u32; 26] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 24, 25, 26, 27, 28, 29, 30, 31, 20, 21,
];

unsafe fn anon(len: u64) -> Result<*mut u8, String> {
    let mem = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_ANON | libc::MAP_PRIVATE,
            -1,
            0,
        )
    };
    if mem == libc::MAP_FAILED {
        return Err("mmap failed".into());
    }
    Ok(mem.cast())
}

/// The three permission bits a page descriptor carries, named because the
/// mapping helpers take all three and a swapped pair of bare `bool`s still
/// reads as correct at every call site.
#[derive(Clone, Copy)]
struct PagePerm {
    /// `AP[2]`: the page refuses stores, at EL1 as well as at EL0.
    read_only: bool,
    /// `XN` clear: the page may be fetched as code.
    exec: bool,
    /// `AP[1]`: reachable at EL0, where translated code runs.
    el0: bool,
}

impl Vm {
    /// Open a guest *session* on the process's one VM, and bring its first vCPU
    /// up on the calling thread.
    ///
    /// A session is a span of guest-physical addresses plus its own stage-1
    /// tables; the VM itself is shared with every other session in the process
    /// ([`space`]). The first session of a process gets span 0, so a run without
    /// guest children maps exactly what it did before the VM was shared.
    ///
    /// # Errors
    /// Hypervisor.framework refused the VM, a mapping, or a vCPU — the binary is
    /// most likely missing the `com.apple.security.hypervisor` entitlement — or
    /// every guest-physical span is in use. A second session on the same thread
    /// is refused too (`HV_BUSY`): a vCPU belongs to the thread that made it, so
    /// a session is built on the thread that will run it.
    pub fn new() -> Result<Self, String> {
        let begun = std::time::Instant::now();
        // SAFETY: FFI to libSystem. User-interactive: time a performance core,
        // as Rosetta does. Per thread, which is where a guest session runs.
        unsafe { pthread_set_qos_class_self_np(0x21, 0) };
        let shared = VmShared::open()?;
        let mut vm = Self::attach(&shared)?;
        vm.build_tables();
        vm.build_vectors();
        vm.build_vector_stubs();
        vm.cost.open_ns = u64::try_from(begun.elapsed().as_nanos()).unwrap_or(u64::MAX);
        Ok(vm)
    }

    /// Bring up another vCPU of the *session* `shared` belongs to, on the
    /// calling thread, in a slot of its own.
    ///
    /// The session itself — its span of stage 2, its stage 1, its per-slot
    /// regions — already exists: what is per-vCPU is the vCPU, its system
    /// registers and its slot's lookup table.
    ///
    /// # Errors
    /// All [`SLOTS`] are taken, or this thread already has a vCPU
    /// (`HV_BUSY`): Hypervisor.framework allows one vCPU per thread.
    pub fn attach(shared: &Arc<VmShared>) -> Result<Self, String> {
        let Some(slot) = take_slot(&shared.slots) else {
            return Err(format!("all {SLOTS} vCPU slots are in use"));
        };
        let mut vm = Self {
            shared: Arc::clone(shared),
            slot,
            vcpu: 0,
            exit: std::ptr::null(),
            stage1_seen: shared.stage1.load(Ordering::Acquire),
            slice_reports: false,
            slice_armed: false,
            slice_pending: false,
            kick_pending: false,
            stub_run: false,
            code_seen: shared.code.load(Ordering::Acquire),
            unentered_kick: false,
            vtimer_offset: 0,
            cost: Cost::default(),
            timed: false,
            created: false,
            released: None,
        };
        // On failure `vm` drops here, and `Drop` releases the slot: releasing
        // it here as well freed it twice, which can hand one slot's cache and
        // shadow stack to two live vCPUs.
        vm.bring_up()?;
        Ok(vm)
    }

    /// The session this vCPU runs in, for a second vCPU on another thread.
    #[must_use]
    pub fn shared_arc(&self) -> Arc<VmShared> {
        Arc::clone(&self.shared)
    }

    /// Start of this session's guest-physical span: 0 for the first session of
    /// a process, a span from [`space::Machine`] for every guest child after
    /// it. For diagnostics, and to tell two sessions apart in a test.
    #[must_use]
    pub fn ipa_base(&self) -> u64 {
        self.shared.ipa_base
    }

    fn bring_up(&mut self) -> Result<(), String> {
        let created = create_vcpu(&mut self.vcpu, &mut self.exit, VCPU_WAIT);
        if created != 0 {
            // The failure that sends a whole guest session — or one guest
            // thread of one — to the interpreter, so it carries the budget that
            // explains it: this process's live vCPUs against the VM's limit.
            tracing::warn!(
                code = %format!("{created:#x}"),
                budget = %vcpu_budget(),
                session_vcpus = self.shared.vcpus.iter().filter(|h| h.load(Ordering::Acquire) != NO_VCPU).count(),
                "the framework refused a vCPU for this guest thread"
            );
            return Err(format!(
                "hv_vcpu_create failed: {created:#x} ({})",
                vcpu_budget()
            ));
        }
        self.adopt_vcpu()?;
        self.configure()?;
        self.map_slot();
        // This slot's lookup table and shadow stack start empty.
        self.reset_table();
        self.reset_shadow_stack()?;
        Ok(())
    }

    /// Count the vCPU `hv_vcpu_create` just made and publish it to peers.
    fn adopt_vcpu(&mut self) -> Result<(), String> {
        LIVE_VCPUS.fetch_add(1, Ordering::AcqRel);
        self.created = true;
        // Published last, before any code runs on it: see [`Vm::kick_peers`].
        self.shared
            .vcpus
            .get(self.slot as usize)
            .ok_or_else(|| format!("no slot for {}", self.slot))?
            .store(self.vcpu, Ordering::Release);
        Ok(())
    }

    /// The fixed system-register setup of a new vCPU, its vtimer origin and a
    /// TLB flush. Session memory (page tables, this slot's code cache, table
    /// and shadow stack) is not touched, so a reclaimed vCPU keeps all of it.
    fn configure(&mut self) -> Result<(), String> {
        self.set_sys(MAIR_EL1, 0xff)?;
        // Both halves: 48-bit, 4 KiB granule, write-back inner shareable,
        // 40-bit physical. TG1 encodes 4 KiB as 0b10, unlike TG0.
        let lower = 16 | (1 << 8) | (1 << 10) | (3 << 12);
        let upper = (16 << 16) | (1 << 24) | (1 << 26) | (3 << 28) | (2 << 30);
        self.set_sys(TCR_EL1, lower | upper | (2 << 32))?;
        self.set_sys(TTBR0_EL1, self.shared.upper_ipa(LOWER_TABLES))?;
        self.set_sys(TTBR1_EL1, self.shared.upper_ipa(UPPER_TABLES))?;
        self.set_sys(VBAR_EL1, UPPER + VECTORS)?;
        // `rdtsc` reads the virtual counter from translated code at EL0.
        self.set_sys(CNTKCTL_EL1, 0b11)?;
        // FP and SIMD usable at EL1.
        self.set_sys(CPACR_EL1, 3 << 20)?;
        // FPCR.AH and FPCR.NEP: x86 NaN rules, scalar ops keep upper bits.
        self.set(REG_FPCR, 0b110)?;
        // MMU, data cache, instruction cache.
        let sctlr = self.sys(SCTLR_EL1)?;
        self.set_sys(SCTLR_EL1, sctlr | 1 | (1 << 2) | (1 << 12))?;
        // EnTSO: x86 memory ordering.
        let actlr = self.sys(ACTLR_EL1)?;
        self.set_sys(ACTLR_EL1, actlr | 2)?;
        // `PSTATE.SSBS`, or the store/reload of guest flags in the
        // translator's slow paths runs at half speed.
        let cpsr = self.get(REG_CPSR)?;
        self.set(REG_CPSR, cpsr | (1 << 12))?;
        // The virtual timer stays off unless [`Vm::arm_slice`] arms it: a
        // pending one would cut every run with an [`Exit::Slice`] the caller
        // did not ask for.
        self.set_sys(CNTV_CTL, 0)?;
        // Where this vCPU's virtual counter starts relative to the host clock,
        // for the slice deadlines [`Vm::arm_slice`] sets.
        let mut offset = 0_u64;
        check(
            unsafe { hv_vcpu_get_vtimer_offset(self.vcpu, &mut offset) },
            "vtimer offset",
        )?;
        self.vtimer_offset = offset;
        // A new vCPU's timer is off: the next leg re-arms the slice.
        self.slice_armed = false;
        self.tlbi_stub()
    }

    /// Give this thread's vCPU back while it blocks, keeping its slot.
    ///
    /// Only between runs (the guest is stopped at a host call), on the thread
    /// that created the vCPU — the framework binds one to its thread, which is
    /// also why [`Vm::reclaim_vcpu`] must run on this thread. `Ok(false)` when
    /// there is no vCPU to give.
    ///
    /// # Errors
    /// A register read failed; the vCPU is then kept.
    pub fn release_vcpu(&mut self) -> Result<bool, String> {
        if !self.created || self.released.is_some() {
            return Ok(false);
        }
        let mut x = [0_u64; 31];
        for (reg, value) in (0_u32..).zip(x.iter_mut()) {
            *value = self.get(reg)?;
        }
        let mut vectors = [0_u128; 26];
        for (value, &reg) in vectors.iter_mut().zip(&VECTOR_SLOT_REGS) {
            *value = self.xmm(reg)?;
        }
        let saved = ReleasedVcpu {
            x,
            pc: self.get(REG_PC)?,
            cpsr: self.get(REG_CPSR)?,
            fpcr: self.get(REG_FPCR)?,
            fpsr: self.get(REG_FPSR)?,
            sp_el0: self.sys(SP_EL0)?,
            sp_el1: self.sys(SP_EL1)?,
            elr_el1: self.sys(ELR_EL1)?,
            spsr_el1: self.sys(SPSR_EL1)?,
            vectors,
        };
        // Unpublished first, so no peer kicks an id that is being destroyed.
        if let Some(handle) = self.shared.vcpus.get(self.slot as usize) {
            handle.store(NO_VCPU, Ordering::Release);
        }
        // SAFETY: the vCPU was created on this thread (see the method doc).
        unsafe { hv_vcpu_destroy(self.vcpu) };
        self.created = false;
        self.released = Some(Box::new(saved));
        LIVE_VCPUS.fetch_sub(1, Ordering::AcqRel);
        announce_vcpu_freed();
        tracing::debug!(slot = self.slot, "parked guest thread lent its vCPU");
        Ok(true)
    }

    /// Whether [`Vm::release_vcpu`] gave the vCPU back and it is not reclaimed.
    #[must_use]
    pub fn is_released(&self) -> bool {
        self.released.is_some()
    }

    /// Recreate the vCPU [`Vm::release_vcpu`] gave back and restore its state,
    /// waiting up to `wait` for the framework to have one. `Ok(false)` when it
    /// still has none: the state stays saved and the caller tries again.
    ///
    /// # Errors
    /// The framework failed for another reason, or the state did not load.
    pub fn reclaim_vcpu(&mut self, wait: Duration) -> Result<bool, String> {
        let Some(saved) = self.released.take() else {
            return Ok(true);
        };
        let code = create_vcpu(&mut self.vcpu, &mut self.exit, wait);
        if code == HV_NO_RESOURCES {
            self.released = Some(saved);
            return Ok(false);
        }
        check(code, "hv_vcpu_create (reclaim)")?;
        self.adopt_vcpu()?;
        self.configure()?;
        // The vectors go through the load stub, which spends `x16`/`x17`,
        // `PC` and `CPSR`: every general register is written after it.
        let base = self.vector_area();
        for (i, value) in (0_u64..).zip(&saved.vectors) {
            self.upper_bytes(base + i * 16, 16)
                .copy_from_slice(&value.to_le_bytes());
        }
        self.set(17, UPPER + base)?;
        let reported = self.slice_reports;
        let loaded = self.run_stub(LOAD_ONLY_VECTORS, VECTORS_LOADED)?;
        self.slice_reports = reported;
        if !loaded {
            return Err("could not reload the vector registers of a reclaimed vCPU".into());
        }
        for (reg, &value) in (0_u32..).zip(&saved.x) {
            self.set(reg, value)?;
        }
        self.set(REG_PC, saved.pc)?;
        self.set(REG_CPSR, saved.cpsr)?;
        self.set(REG_FPCR, saved.fpcr)?;
        self.set(REG_FPSR, saved.fpsr)?;
        self.set_sys(SP_EL0, saved.sp_el0)?;
        self.set_sys(SP_EL1, saved.sp_el1)?;
        self.set_sys(ELR_EL1, saved.elr_el1)?;
        self.set_sys(SPSR_EL1, saved.spsr_el1)?;
        self.stub_run = false;
        Ok(true)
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

    /// Guest memory at `[at, at + len)` of the flat arena. The vCPU is stopped
    /// whenever the host holds this borrow, because `resume` takes `&mut self`.
    pub fn bytes(&mut self, at: u64, len: usize) -> &mut [u8] {
        assert!(
            at.checked_add(len as u64)
                .is_some_and(|end| end <= MEM_SIZE)
        );
        // SAFETY: inside the mapping, borrowed through `&mut self`.
        unsafe { std::slice::from_raw_parts_mut(self.shared.guest.bytes().add(at as usize), len) }
    }

    pub fn write_u64(&mut self, at: u64, value: u64) {
        self.bytes(at, 8).copy_from_slice(&value.to_le_bytes());
    }

    /// Translator memory at offset `at` of the upper half, or the page tables
    /// beyond it.
    fn upper_bytes(&mut self, at: u64, len: usize) -> &mut [u8] {
        assert!(at + len as u64 <= PHYSICAL_SIZE);
        // SAFETY: inside the mapping, borrowed through `&mut self`.
        unsafe { std::slice::from_raw_parts_mut(self.shared.upper.bytes().add(at as usize), len) }
    }

    fn write_upper(&mut self, at: u64, value: u64) {
        self.upper_bytes(at, 8)
            .copy_from_slice(&value.to_le_bytes());
    }

    /// Copy instructions into translator memory and make them fetchable.
    pub fn write_code(&mut self, at: u64, words: &[u32]) {
        let slots = self.upper_bytes(at, words.len() * 4).as_chunks_mut::<4>().0;
        for (slot, word) in slots.iter_mut().zip(words) {
            *slot = word.to_le_bytes();
        }
        // SAFETY: the range was just checked by `upper_bytes`.
        unsafe {
            sys_icache_invalidate(
                self.shared.upper.bytes().add(at as usize).cast(),
                words.len() * 4,
            )
        }
    }

    /// [`Self::write_code`], with other values for the 64-bit `constants` at
    /// these words of it.
    pub(super) fn write_unit(
        &mut self,
        at: u64,
        words: &[u32],
        constants: impl Iterator<Item = (usize, u64)>,
    ) {
        self.write_code(at, words);
        // Data, so the instruction cache does not have them.
        for (word, value) in constants {
            self.upper_bytes(at + word as u64 * 4, 8)
                .copy_from_slice(&value.to_le_bytes());
        }
    }

    /// Virtual address of offset `at` in the upper half.
    pub fn upper_address(at: u64) -> u64 {
        UPPER + at
    }

    /// The base of this vCPU's region of a per-slot area.
    const fn slot_base(base: u64, stride: u64, slot: u32) -> u64 {
        base + slot as u64 * stride
    }

    /// This vCPU's slot, for diagnostics and for a second vCPU's arguments.
    pub fn slot(&self) -> u32 {
        self.slot
    }

    /// Window offset of word `at` of this vCPU's code cache.
    pub fn code_offset(&self, at: usize) -> u64 {
        Self::slot_base(CODE_BASE, CODE_STRIDE, self.slot) + at as u64 * 4
    }

    /// Guest-side address of word `at` of this vCPU's code cache.
    pub fn code_address(&self, at: usize) -> u64 {
        UPPER + self.code_offset(at)
    }

    /// Words this vCPU's code cache holds.
    pub fn code_capacity(&self) -> usize {
        (CODE_STRIDE / 4) as usize
    }

    /// Guest-side address of this vCPU's lookup table.
    pub fn table(&self) -> u64 {
        UPPER + Self::slot_base(TABLE_BASE, TABLE_STRIDE, self.slot)
    }

    /// Guest-side address of this vCPU's `ymm` upper-half page.
    pub fn ymm_hi_address(&self) -> u64 {
        UPPER + Self::slot_base(YMM_BASE, YMM_STRIDE, self.slot)
    }

    /// The upper 128 bits of `ymm0`..`ymm15`.
    pub fn ymm_hi(&mut self) -> [u128; 16] {
        let at = Self::slot_base(YMM_BASE, YMM_STRIDE, self.slot);
        let bytes = self.upper_bytes(at, 256);
        let mut out = [0_u128; 16];
        for (value, chunk) in out.iter_mut().zip(bytes.as_chunks::<16>().0) {
            *value = u128::from_le_bytes(*chunk);
        }
        out
    }

    /// Replace the upper 128 bits of `ymm0`..`ymm15`. The guest is stopped.
    pub fn set_ymm_hi(&mut self, value: &[u128; 16]) {
        let at = Self::slot_base(YMM_BASE, YMM_STRIDE, self.slot);
        let bytes = self.upper_bytes(at, 256);
        for (chunk, v) in bytes.as_chunks_mut::<16>().0.iter_mut().zip(value) {
            chunk.copy_from_slice(&v.to_le_bytes());
        }
    }

    fn vector_area(&self) -> u64 {
        Self::slot_base(VECTOR_BASE, 0x1000, self.slot)
    }

    fn shadow_sentinel(&self) -> u64 {
        Self::slot_base(SHADOW_BASE, SHADOW_STRIDE, self.slot) + SHADOW_STRIDE - 16
    }

    /// The words of a translation, for diagnostics.
    pub fn read_code(&mut self, at: u64, out: &mut [u32]) {
        let slots = self.upper_bytes(at, out.len() * 4).as_chunks_mut::<4>().0;
        for (slot, word) in slots.iter().zip(out.iter_mut()) {
            *word = u32::from_le_bytes(*slot);
        }
    }

    /// `ELR_EL1`: the instruction the last exit was taken from.
    pub fn last_exit_pc(&self) -> u64 {
        self.sys(ELR_EL1).unwrap_or(0)
    }

    pub fn set_table_slot(&mut self, slot: u64, guest: u64, host: u64) {
        let at = Self::slot_base(TABLE_BASE, TABLE_STRIDE, self.slot) + slot * 16;
        self.write_upper(at, guest);
        self.write_upper(at + 8, host);
    }

    pub fn reset_table(&mut self) {
        let at = Self::slot_base(TABLE_BASE, TABLE_STRIDE, self.slot);
        let bytes = 16 << crate::a64::TABLE_BITS;
        let (entries, _) = self.upper_bytes(at, bytes).as_chunks_mut::<16>();
        let mut empty = [0; 16];
        empty[..8].copy_from_slice(&u64::MAX.to_le_bytes());
        entries.fill(empty);
    }

    /// The last-level (page) table covering `va`, creating the levels above it
    /// as needed.
    fn page_table(&mut self, root: u64, va: u64) -> u64 {
        let mut table = root;
        for level in 0..3 {
            let slot = table + ((va >> (39 - 9 * level)) & 0x1ff) * 8;
            let mut entry = [0; 8];
            entry.copy_from_slice(self.upper_bytes(slot, 8));
            let mut entry = u64::from_le_bytes(entry);
            if entry == 0 {
                let at = self
                    .shared
                    .next_lower_table
                    .fetch_add(0x1000, Ordering::Relaxed);
                entry = self.shared.upper_ipa(at) | 3;
                self.write_upper(slot, entry);
            }
            table = VmShared::upper_offset(self.shared.ipa_base, entry & 0xffff_ffff_f000);
        }
        table
    }

    /// Write a page descriptor: 4 KiB page, inner shareable, access flag set,
    /// AP[2] when the page is read-only (which applies at EL1 too, so a guest
    /// store there faults) and `XN` when it must not be executed.
    ///
    /// `XN` is what confines execution to the code cache: a forged `x30` — the
    /// guest *can* write the shadow stack — then faults instead of running
    /// whatever lives at that address, which is why `ret` no longer pays for an
    /// explicit range check.
    fn set_page(&mut self, table: u64, va: u64, pa: u64, perm: PagePerm) {
        // `AP[1]` is the EL0 permission: clear means EL1-only, which is what
        // refuses a translated access to the translator's own memory (see
        // [`el0`]).
        let attributes = 3
            | (3 << 8)
            | (1 << 10)
            | (u64::from(perm.read_only) << 7)
            | (u64::from(perm.el0) << 6)
            | (u64::from(!perm.exec) << 54);
        self.write_upper(table + ((va >> 12) & 0x1ff) * 8, pa | attributes);
    }

    /// Map one guest page at `va` onto guest-physical `pa`, or unmap it.
    pub fn set_page_pa(&mut self, va: u64, pa: Option<u64>, read_only: bool) {
        let table = self.page_table(LOWER_TABLES, va);
        let perm = PagePerm {
            read_only,
            exec: true,
            el0: el0(),
        };
        match pa {
            Some(pa) => self.set_page(table, va, pa, perm),
            None => self.write_upper(table + ((va >> 12) & 0x1ff) * 8, 0),
        }
    }

    /// Unmap every page of `[from, to)`, walking the descriptor tables once per
    /// 2 MiB block instead of once per page.
    ///
    /// A descriptor that was already invalid is written again as invalid, so the
    /// range may be wider than the pages that were mapped. Clearing is all this
    /// does: a page that keeps its host storage but loses its rights goes
    /// through [`Vm::set_page_pa`] instead.
    pub fn clear_pages(&mut self, from: u64, to: u64) {
        let mut at = from & !0xfff;
        while at < to {
            let block_end = ((at | 0x1f_ffff) + 1).min(to);
            let table = self.page_table(LOWER_TABLES, at);
            for page in (at..block_end).step_by(0x1000) {
                self.write_upper(table + ((page >> 12) & 0x1ff) * 8, 0);
            }
            at = block_end;
        }
    }

    /// Take `[ipa, ipa + len)` back out of the `GuestMemory` physical window.
    pub fn detach_host(&mut self, ipa: u64, len: u64) -> Result<(), String> {
        // SAFETY: only names guest-physical addresses.
        check(
            unsafe { hv_vm_unmap(ipa, len as usize) },
            "hv_vm_unmap (GuestMemory arena)",
        )
    }

    /// Map host memory at a guest-physical range [`Vm::detach_host`] freed.
    ///
    /// `ipa` here is an absolute guest-physical address from
    /// [`Vm::attach_host`], not an offset into this session's span.
    pub fn attach_host_at(&mut self, host: *mut u8, ipa: u64, len: u64) -> Result<(), String> {
        // SAFETY: `host` is a live mapping of `len` bytes owned by the caller.
        check(
            unsafe { hv_vm_map(host.cast(), ipa, len as usize, 7) },
            "hv_vm_map (GuestMemory arena)",
        )
    }

    /// Attach a host run to the `GuestMemory` physical window and return the
    /// IPA of its first page.
    ///
    /// The length is rounded up to [`IPA_GRANULE`]: `hv_vm_map` works in
    /// granules, and the kernel already rounded the host mapping up to a page,
    /// so the slack belongs to the same mapping. The alternative — asking for a
    /// 4 KiB granule with `hv_vm_config_set_ipa_granule` — was measured and
    /// rejected: the guest's own EL1 faults then cost **150–160 ns** instead of
    /// **36–39 ns** (`./scripts/vm.sh pe`, 65 536 store faults), four times the
    /// price of the fault path §3 gate 4 exists to make cheap.
    pub fn attach_host(&mut self, host: *mut u8, len: u64) -> Result<u64, String> {
        let len = (len + IPA_GRANULE - 1) & !(IPA_GRANULE - 1);
        // One window for the whole process: a `GuestMemory` page belongs to one
        // session, so the runs are shared only as addresses.
        let machine = Arc::clone(&self.shared.machine);
        let ipa = machine
            .alloc_host(len)
            .ok_or_else(|| "the GuestMemory physical window is full".to_owned())?;
        // SAFETY: `host` is a live mapping of `len` bytes owned by the caller.
        let flags = 7;
        if let Err(e) = check(
            unsafe { hv_vm_map(host.cast(), ipa, len as usize, flags) },
            "hv_vm_map (GuestMemory arena)",
        ) {
            machine.free_host(ipa, len);
            return Err(e);
        }
        Ok(ipa)
    }

    /// Map `[va, va + len)` of the half rooted at `root` to `pa`, in 4 KiB
    /// pages.
    fn map_pages(&mut self, root: u64, va: u64, pa: u64, len: u64, read_only: bool) {
        // Every caller maps guest memory, which translated code reaches at EL0.
        let perm = PagePerm {
            read_only,
            exec: true,
            el0: el0(),
        };
        self.map_pages_attr(root, va, pa, len, perm);
    }

    /// [`Self::map_pages`] with the execute permission spelled out.
    fn map_pages_attr(&mut self, root: u64, va: u64, pa: u64, len: u64, perm: PagePerm) {
        for page in (0..len).step_by(0x1000) {
            let table = self.page_table(root, va + page);
            self.set_page(table, va + page, pa + page, perm);
        }
    }

    /// Map `len` bytes of fresh pages of the flat window at `va` — any
    /// page-aligned address in the lower half. The host fills them through
    /// [`Vm::bytes_at`], so an image is written before any of its pages loses
    /// write permission.
    pub fn map_guest(&mut self, va: u64, len: u64) -> Result<(), String> {
        if !va.is_multiple_of(0x1000) || !len.is_multiple_of(0x1000) {
            return Err(format!("map_guest: {va:#x}+{len:#x} is not page aligned"));
        }
        let at = self
            .shared
            .next_image_page
            .fetch_add(len, Ordering::Relaxed);
        if at + len > IMAGE_WINDOW {
            return Err("map_guest: image window is full".into());
        }
        let pa = self.shared.ipa(IMAGE_IPA + at);
        self.map_pages(LOWER_TABLES, va, pa, len, false);
        crate::lock::lock_unpoisoned(&self.shared.mapped).push((va, pa, len));
        Ok(())
    }

    /// Set or clear write permission on pages [`Vm::map_guest`] mapped. The
    /// unit is one 4 KiB page: this is the point of the page size.
    pub fn protect_guest(&mut self, va: u64, len: u64, writable: bool) -> Result<(), String> {
        for page in (0..len).step_by(0x1000) {
            let at = va + page;
            let pa = {
                let mapped = crate::lock::lock_unpoisoned(&self.shared.mapped);
                mapped
                    .iter()
                    .find(|(from, _, len)| (from..&(from + len)).contains(&&at))
                    .map(|(from, pa, _)| pa + (at - from))
            }
            .ok_or_else(|| format!("protect_guest: {at:#x} is not mapped"))?;
            let table = self.page_table(LOWER_TABLES, at);
            let perm = PagePerm {
                read_only: !writable,
                exec: true,
                el0: el0(),
            };
            self.set_page(table, at, pa, perm);
        }
        Ok(())
    }

    /// Host bytes of memory [`Vm::map_guest`] mapped at `va`.
    pub fn bytes_at(&mut self, va: u64, len: usize) -> &mut [u8] {
        let (from, pa, _) = {
            let mapped = crate::lock::lock_unpoisoned(&self.shared.mapped);
            *mapped
                .iter()
                .find(|(from, _, len)| (from..&(from + len)).contains(&&va))
                .expect("bytes_at: not mapped")
        };
        let at = pa - self.shared.ipa(IMAGE_IPA) + (va - from);
        // SAFETY: inside the image mapping, borrowed through `&mut self`.
        unsafe { std::slice::from_raw_parts_mut(self.shared.image.bytes().add(at as usize), len) }
    }

    /// Identity-map the flat arena at guest address 0, for the harness, which
    /// owns all its guest memory. An engine must not: its guest addresses are
    /// [`crate::GuestMemory`]'s, and one that is not mapped has to fault rather
    /// than read this arena's zeroes.
    pub fn map_flat(&mut self) {
        let base = self.shared.ipa_base;
        self.map_pages(LOWER_TABLES, 0, base, MEM_SIZE, false);
    }

    fn build_tables(&mut self) {
        // The vectors must execute: the host runs its register stubs there.
        self.map_pages_attr(
            UPPER_TABLES,
            UPPER + VECTORS,
            self.shared.upper_ipa(VECTORS),
            0x1000,
            PagePerm {
                read_only: true,
                exec: true,
                el0: false,
            },
        );
    }

    /// Map this vCPU's own regions, when it comes up rather than for all slots
    /// at once.
    ///
    /// Everything but the shadow stack is read-only to the guest: a stray store
    /// through an upper address faults instead of patching code. Nothing but
    /// the cache may be entered, so `XN` keeps a forged `x30` from running code
    /// or data outside it.
    fn map_slot(&mut self) {
        // The table pages are shared between slots and with the mirror, whose
        // lock is what orders their writers.
        let shared = Arc::clone(&self.shared);
        let _tables = shared.mirror();
        let slot = self.slot;
        let shadow = Self::slot_base(SHADOW_BASE, SHADOW_STRIDE, slot);
        for (from, len, perm) in [
            (
                Self::slot_base(TABLE_BASE, TABLE_STRIDE, slot),
                TABLE_STRIDE,
                PagePerm {
                    read_only: true,
                    exec: false,
                    el0: el0(),
                },
            ),
            (
                shadow + SHADOW_GUARD,
                SHADOW_STRIDE - SHADOW_GUARD,
                PagePerm {
                    read_only: false,
                    exec: false,
                    el0: el0(),
                },
            ),
            (
                self.vector_area(),
                0x1000,
                PagePerm {
                    read_only: false,
                    exec: false,
                    el0: false,
                },
            ),
            (
                Self::slot_base(YMM_BASE, YMM_STRIDE, slot),
                YMM_STRIDE,
                PagePerm {
                    read_only: false,
                    exec: false,
                    el0: el0(),
                },
            ),
            (
                Self::slot_base(CODE_BASE, CODE_STRIDE, slot),
                CODE_STRIDE,
                PagePerm {
                    read_only: true,
                    exec: true,
                    el0: el0(),
                },
            ),
        ] {
            self.map_pages_attr(
                UPPER_TABLES,
                UPPER + from,
                self.shared.upper_ipa(from),
                len,
                perm,
            );
        }
    }

    fn build_vectors(&mut self) {
        let stub = [0xD400_0002 | (FAULT_HVC as u32) << 5];
        for entry in 0..16 {
            self.write_code(VECTORS + entry * 0x80, &stub);
        }
        if el0() {
            // Every exception from translated code arrives here (EL0 -> EL1),
            // and the host has to both see it and be able to resume *in* the
            // guest: the `hvc` leaves to the hypervisor with the syndrome still
            // in `ESR_EL1`, and the `eret` that follows returns to the
            // instruction after the guest's `svc` when the host resumes.
            let relay = [0xD400_0002 | (FAULT_HVC as u32) << 5, Self::ERET];
            self.write_code(VECTORS + 0x400, &relay);
        }
    }

    fn build_vector_stubs(&mut self) {
        // `ldr`/`str qN, [x17, #slot * 16]`, then `br x16` or `hvc`.
        let q_at = |base: u32, reg: u32, slot: u32| base | (slot << 10) | (17 << 5) | reg;
        let moves = |base: u32| (0..16_u32).map(move |n| q_at(base, n, n));
        let mut load: Vec<u32> = moves(0x3DC0_0000).collect();
        // `br x16` runs the unit at this stub's own EL; `eret` drops to EL0.
        load.push(if el0() { Self::ERET } else { 0xD61F_0200 });
        self.write_code(LOAD_VECTORS, &load);

        // Save/restore `v0..v15` (slots 0..16), `v24..v31` (x87 st0..st7, slots 16..24),
        // `v20` (x87 SW/CW, slot 24), and `v21` (MXCSR, slot 25).
        let mut save: Vec<u32> = moves(0x3D80_0000).collect();
        for i in 0..8_u32 {
            save.push(q_at(0x3D80_0000, 24 + i, 16 + i));
        }
        save.push(q_at(0x3D80_0000, 20, 24));
        save.push(q_at(0x3D80_0000, 21, 25));
        save.push(0xD400_0002 | u32::from(VECTORS_SAVED) << 5);
        self.write_code(SAVE_VECTORS, &save);

        let mut load_only: Vec<u32> = moves(0x3DC0_0000).collect();
        for i in 0..8_u32 {
            load_only.push(q_at(0x3DC0_0000, 24 + i, 16 + i));
        }
        load_only.push(q_at(0x3DC0_0000, 20, 24));
        load_only.push(q_at(0x3DC0_0000, 21, 25));
        load_only.push(0xD400_0002 | u32::from(VECTORS_LOADED) << 5);
        self.write_code(LOAD_ONLY_VECTORS, &load_only);
        // `ldr q0, [x17]; hvc #V0_LOADED` — writes `v0` alone without reading
        // `v1..v15` back first.
        let load_v0 = [
            0x3DC0_0000 | (17 << 5),
            0xD400_0002 | u32::from(V0_LOADED) << 5,
        ];
        self.write_code(LOAD_V0, &load_v0);
    }

    /// Where the TLB-flush stub lives, so a caller knows what it runs.
    ///
    /// Stub map of the vectors page: `0x000` the 16 exception entries,
    /// `0x800` load `v0`..`v15` then `br x16`, `0x900` save `v0`..`v15`,
    /// `0xa00` flush the TLB, `0xb00` load `v0`..`v15` and stop.
    const TLBI_STUB: u64 = 0xA00;

    /// `eret`: return to `ELR_EL1` with `SPSR_EL1`, i.e. into the guest at EL0.
    const ERET: u32 = 0xD69F_03E0;

    /// `dsb ishst; tlbi vmalle1is; dsb ish; isb; hvc #TLBI_HVC`, assembled with
    /// `clang -arch arm64`.
    const TLBI_WORDS: [u32; 5] = [
        0xd503_3a9f,
        0xd508_831f,
        0xd503_3b9f,
        0xd503_3fdf,
        0xd400_0222,
    ];

    fn tlbi_stub(&mut self) -> Result<(), String> {
        self.write_code(Self::TLBI_STUB, &Self::TLBI_WORDS);
        Ok(())
    }

    /// Publish that stage 1 changed and flush this vCPU's own TLB.
    ///
    /// The peers cannot be flushed from here — a vCPU belongs to its thread —
    /// so they see the new generation and flush themselves at their next
    /// [`Vm::resume`]. That bounds how long a remapped page stays stale in
    /// another guest thread's TLB by that thread's next exit.
    pub fn invalidate_stage1(&mut self) -> Result<(), String> {
        self.publish_stage1();
        if self.is_released() {
            // No vCPU to flush while it is lent. `stage1_seen` stays behind, so
            // the reclaimed one flushes at its first [`Vm::resume`].
            return Ok(());
        }
        self.stage1_seen = self.shared.stage1.load(Ordering::Acquire);
        // Not `tlbi_all`: a demand fault gets here between the abort and the
        // retry, and the address being retried is in `x16`.
        self.flush_tlb_here()
    }

    /// Publish that a page descriptor changed, without flushing this vCPU —
    /// what a change made by a peer thread looks like from here. Every vCPU,
    /// this one included, then flushes at its next [`Vm::resume`].
    pub fn publish_stage1(&self) {
        // SeqCst: one side of the store-then-load pair with `resume`'s
        // `running` publication ([`Vm::shoot_down_peers`]).
        self.shared.stage1.fetch_add(1, Ordering::SeqCst);
    }

    /// Wait until no peer vCPU can still use a TLB entry from before this
    /// vCPU's last [`Vm::invalidate_stage1`].
    ///
    /// A peer flushes only at its own next [`Vm::resume`], so one that stays
    /// inside guest code keeps a page writable after it was made read-only —
    /// which for a page just protected so its bytes can be translated means a
    /// store lands after the read without faulting, and the translation is
    /// stale with nothing left to drop it. Each peer is kicked and waited for
    /// until it is out of the guest or re-entered with the new generation.
    ///
    /// Bounded: a peer that does not answer within [`SHOOT_DOWN_WAIT`] is left
    /// to flush at its next exit — what every stage-1 change outside this path
    /// settles for — with a warning, because that reopens the race.
    pub fn shoot_down_peers(&self) {
        let generation = self.stage1_seen;
        self.wait_for_peers("stage-1 shoot-down", |slot| {
            // SeqCst: the load half of the pair `publish_stage1` stores.
            let at = self.running_word(slot);
            at != NOT_RUNNING && at < generation
        });
    }

    /// Wait until no peer vCPU can still run a translation the code drop
    /// `generation` named.
    ///
    /// A drop's kick is asynchronous, and the writer that published it goes on
    /// running: a JIT that patches code and then publishes "ready" through
    /// ordinary memory lets a peer still inside the guest read the flag and
    /// enter its stale translation of the address before the kick lands. So
    /// the publisher waits, as for [`Vm::shoot_down_peers`], until each peer is
    /// out of the guest or has entered it again having applied the drop.
    /// Bounded by [`SHOOT_DOWN_WAIT`] the same way.
    pub fn wait_code_drop(&self, generation: u64) {
        self.wait_for_peers("code drop", |slot| {
            self.running_word(slot) != NOT_RUNNING
                && self
                    .shared
                    .code_entered
                    .get(slot)
                    .is_some_and(|entered| entered.load(Ordering::SeqCst) < generation)
        });
    }

    fn running_word(&self, slot: usize) -> u64 {
        self.shared
            .running
            .get(slot)
            .map_or(NOT_RUNNING, |running| running.load(Ordering::SeqCst))
    }

    /// Kick and wait out every other live slot `pending` holds for, re-kicking
    /// every [`SHOOT_DOWN_REKICK`] and giving up after [`SHOOT_DOWN_WAIT`].
    fn wait_for_peers(&self, what: &str, pending: impl Fn(usize) -> bool) {
        let others = !(1_u64 << self.slot);
        let waiting = || {
            let live = self.shared.slots.load(Ordering::Acquire) & others;
            (0..SLOTS as usize)
                .filter(|&slot| live & (1 << slot) != 0 && pending(slot))
                .fold(0_u64, |mask, slot| mask | (1 << slot))
        };
        let begun = Instant::now();
        let mut kicked_at: Option<Instant> = None;
        loop {
            let mask = waiting();
            if mask == 0 {
                return;
            }
            let now = Instant::now();
            if now.duration_since(begun) >= SHOOT_DOWN_WAIT {
                tracing::warn!(mask = %format!("{mask:#x}"), "vm: {what} timed out");
                return;
            }
            if kicked_at.is_none_or(|at| now.duration_since(at) >= SHOOT_DOWN_REKICK) {
                self.shared.kick_slots(mask);
                kicked_at = Some(now);
            }
            // The peer needs a core to take the kick on.
            std::thread::yield_now();
        }
    }

    /// Stop every other vCPU of the machine at its next instruction boundary,
    /// so its owner applies a translation drop before it runs any more of what
    /// the drop names ([`Exit::Kicked`]).
    ///
    /// Translations are per-vCPU and only their owner may drop them, so a peer
    /// cannot be made to notice a drop any other way: a `catch_up` at its next
    /// unit entry is one run too late whenever a unit it is inside chains into
    /// what changed, and a guest that patches code another thread is executing
    /// — a JIT rewriting a page from a different thread — has no other
    /// synchronisation to fall back on. An unresponsive handle (the vCPU went
    /// away under us) is not an error: the slot bit is what says it was alive,
    /// and the translation drop is correct without it.
    pub fn kick_peers(&self) {
        self.shared.kick_slots(!(1 << self.slot));
    }

    /// The generation of translation drops, for an engine that keeps its own
    /// translations and has to notice a peer's.
    pub fn code_generation(&self) -> u64 {
        self.shared.code.load(Ordering::Acquire)
    }

    /// Publish that guest code bytes changed, naming what changed so peers can
    /// drop only that ([`Vm::code_drops_since`]).
    ///
    /// The event joins the log before the generation bump, both under the log
    /// lock, so a peer that observes the bump also observes the event the bump
    /// is about. Release on the bump pairs with the Acquire in
    /// [`Vm::code_generation`]: a thread that observes it must also observe
    /// the bytes the event is about.
    pub(crate) fn publish_code_drop(&self, drop: CodeDrop) -> u64 {
        self.shared.publish_drop(drop, !(1 << self.slot))
    }

    /// The invalidation events a peer that last saw generation `seen` has
    /// missed, in generation order, or `None` when it has fallen past the
    /// oldest event the log kept and has to drop everything it holds.
    pub(crate) fn code_drops_since(&self, seen: u64) -> Option<CodeDrops> {
        let log = crate::lock::lock_unpoisoned(&self.shared.drops);
        match log.first() {
            Some(&(oldest, _)) if oldest > seen + 1 => None,
            Some(_) => Some(
                log.iter()
                    .filter(|(generation, _)| *generation > seen)
                    .map(|(generation, drop)| (*generation, drop.clone()))
                    .collect(),
            ),
            // An empty log has no bump behind it; a peer that disagrees drops
            // everything, which is never wrong.
            None => None,
        }
    }

    /// [`Vm::tlbi_all`] without disturbing what this vCPU was about to do.
    ///
    /// The flush runs a stub, which moves `PC` and spends `x16`, so a caller
    /// between exits has to put those back: the point of flushing here is that
    /// the next thing the vCPU executes is unchanged.
    fn flush_tlb_here(&mut self) -> Result<(), String> {
        let pc = self.get(REG_PC)?;
        let cpsr = self.get(REG_CPSR)?;
        let x16 = self.get(16)?;
        self.tlbi_all()?;
        self.set(REG_PC, pc)?;
        self.set(REG_CPSR, cpsr)?;
        self.set(16, x16)
    }

    /// Flush the vCPU's stage-1 TLB. Every change to a page descriptor while
    /// the vCPU is stopped has to be followed by this, or the guest keeps
    /// using the old translation.
    pub fn tlbi_all(&mut self) -> Result<(), String> {
        let reported = self.slice_reports;
        let out = loop {
            self.set(16, 0)?;
            self.enter_stub(Self::TLBI_STUB)?;
            match self.resume()? {
                Exit::Call(TLBI_HVC, _) => break Ok(()),
                // A peer's invalidation landed on this vCPU between the stub's
                // entry and its trap: the flush did not run, so run it again
                // rather than leave the TLB holding what the caller changed —
                // and keep the kick for the guest run that follows.
                Exit::Kicked => {
                    self.kick_pending = true;
                    continue;
                }
                Exit::Call(code, _) => break Err(format!("TLB flush: unexpected exit {code}")),
                Exit::Fault { syndrome, pc, far } => {
                    break Err(format!(
                        "TLB flush faulted: esr {syndrome:#x} elr {pc:#x} far {far:#x}"
                    ));
                }
                Exit::Slice => break Err("TLB flush: unexpected slice".into()),
            }
        };
        self.slice_reports = reported;
        out
    }

    /// This vCPU's shadow stack, as the guest sees it: the pages are writable
    /// from translated code, which is why `ret` checks where a pair points.
    pub fn shadow_stack_range(&self) -> (u64, u64) {
        let low = Self::slot_base(SHADOW_BASE, SHADOW_STRIDE, self.slot);
        (UPPER + low + SHADOW_GUARD, UPPER + low + SHADOW_STRIDE)
    }

    /// Empty the shadow return stack.
    pub fn reset_shadow_stack(&mut self) -> Result<(), String> {
        let sentinel = self.shadow_sentinel();
        self.write_upper(sentinel, 0);
        self.write_upper(sentinel + 8, u64::MAX);
        self.set_sys(if el0() { SP_EL0 } else { SP_EL1 }, UPPER + sentinel)
    }

    /// Make every pair on the shadow return stack mismatch, so each pending
    /// `ret` looks its target up.
    ///
    /// The stack keeps its depth, unlike in [`Self::reset_shadow_stack`]: the
    /// vCPU may stand inside a unit, between reading a pair and popping it.
    pub fn void_shadow_pairs(&mut self) -> Result<(), String> {
        let (low, _) = self.shadow_stack_range();
        let sentinel = UPPER + self.shadow_sentinel();
        let sp = self.shadow_pointer()?.max(low);
        for pair in (sp..sentinel).step_by(16) {
            self.write_upper(pair - UPPER + 8, u64::MAX);
        }
        Ok(())
    }

    /// Pop the top shadow return pair if its guest address equals
    /// `expected_guest`, preserving all outer caller frames across a WinAPI
    /// stop. Returns `true` if a matching pair was popped.
    pub fn pop_shadow_if_matching(&mut self, expected_guest: u64) -> Result<bool, String> {
        let sp = self.shadow_pointer()?;
        let (low, _) = self.shadow_stack_range();
        let sentinel = UPPER + self.shadow_sentinel();
        if sp < low || sp >= sentinel || (sp - low) % 16 != 0 {
            return Ok(false);
        }
        let off = sp - UPPER + 8;
        let mut bytes = [0_u8; 8];
        bytes.copy_from_slice(self.upper_bytes(off, 8));
        if u64::from_le_bytes(bytes) != expected_guest {
            return Ok(false);
        }
        self.set_sys(if el0() { SP_EL0 } else { SP_EL1 }, sp + 16)?;
        Ok(true)
    }

    /// The shadow return stack pointer, for diagnostics.
    pub fn shadow_pointer(&self) -> Result<u64, String> {
        self.sys(if el0() { SP_EL0 } else { SP_EL1 })
    }

    /// True when a fault is a `ret` through a forged shadow pair: an
    /// instruction abort (ESR `EC` = 0x21) at the very address that was in
    /// `x30`, i.e. at the value the `ret` jumped to.
    ///
    /// This is what replaced the range check `ret` used to pay for. Every page of
    /// the upper half but the code cache is mapped `XN` (see [`Vm::set_page`]), so
    /// a forged return address faults here instead of running, and the caller
    /// recovers by looking up the guest address the pair carried in `x17` — the
    /// same resolution `ret`'s mismatch path does.
    #[must_use]
    pub fn is_wild_return(syndrome: u64, far: u64, lr: u64) -> bool {
        matches!(syndrome >> 26, 0x20 | 0x21) && far == lr
    }

    /// True when `far` is in a guard page of a shadow stack: the bottom of a
    /// slot's, or the page past the last.
    #[must_use]
    pub fn is_shadow_guard(far: u64) -> bool {
        let at = far.wrapping_sub(UPPER).wrapping_sub(SHADOW_BASE);
        let block = SLOTS as u64 * SHADOW_STRIDE;
        (at < block && at % SHADOW_STRIDE < SHADOW_GUARD) || (block..block + 0x1000).contains(&at)
    }

    /// Load the registers and arrange to start at `pc`.
    pub fn enter(&mut self, pc: u64, regs: &Registers) -> Result<(), String> {
        for (reg, &value) in (0_u32..).zip(regs.gpr.iter()) {
            self.set(reg, value)?;
        }
        for (i, value) in (0..).zip(regs.xmm) {
            self.upper_bytes(self.vector_area() + i * 16, 16)
                .copy_from_slice(&value.to_le_bytes());
        }
        self.set(16, pc)?;
        self.set(17, UPPER + self.vector_area())?;
        self.set(REG_PC, UPPER + LOAD_VECTORS)?;
        // Interrupts masked, SSBS. Without SSBS loads wait for older stores, and
        // store/reload code runs 2x slower than outside the VM.
        if el0() {
            // The load-vectors stub runs at EL1 and `eret`s into the guest, so
            // the address to start at is `ELR_EL1` and the PSTATE to return to
            // is `SPSR_EL1` — EL0t here.
            self.set_sys(ELR_EL1, pc)?;
            self.set_sys(SPSR_EL1, pstate(regs.nzcv))?;
            self.set(REG_CPSR, 0x3c5 | (1 << 12) | regs.nzcv)?;
        } else {
            self.set(REG_CPSR, pstate(regs.nzcv))?;
        }
        self.reset_shadow_stack()
    }

    /// The guest registers. Runs a stub, so call it only when execution is
    /// not going to continue.
    pub fn registers(&mut self) -> Result<Registers, String> {
        let mut regs = Registers {
            nzcv: self.get(REG_CPSR)? & 0xF000_0000,
            ..Registers::default()
        };
        for (reg, value) in (0_u32..).zip(regs.gpr.iter_mut()) {
            *value = self.get(reg)?;
        }
        self.set(17, UPPER + self.vector_area())?;
        let reported = self.slice_reports;
        let saved = self.run_stub(SAVE_VECTORS, VECTORS_SAVED)?;
        self.slice_reports = reported;
        if !saved {
            return Err("could not save the vector registers".into());
        }
        for (i, value) in (0..).zip(regs.xmm.iter_mut()) {
            let mut bytes = [0; 16];
            bytes.copy_from_slice(self.upper_bytes(self.vector_area() + i * 16, 16));
            *value = u128::from_le_bytes(bytes);
        }
        for (i, slot) in regs.x87.iter_mut().enumerate() {
            let mut bytes = [0; 8];
            bytes.copy_from_slice(self.upper_bytes(self.vector_area() + (16 + i as u64) * 16, 8));
            *slot = f64::from_bits(u64::from_le_bytes(bytes));
        }
        let mut words = [0; 16];
        words.copy_from_slice(self.upper_bytes(self.vector_area() + 24 * 16, 16));
        let sw = u64::from_le_bytes(words[0..8].try_into().unwrap_or([0; 8]));
        let cw_xor = u64::from_le_bytes(words[8..16].try_into().unwrap_or([0; 8]));
        regs.x87_sw = sw as u16;
        regs.x87_cw = (cw_xor as u16) ^ 0x037F;
        let mut mxcsr_bytes = [0; 8];
        mxcsr_bytes.copy_from_slice(self.upper_bytes(self.vector_area() + 25 * 16, 8));
        regs.mxcsr = (u64::from_le_bytes(mxcsr_bytes) as u32) ^ 0x1F80;
        Ok(regs)
    }

    /// Enter translated code at the host address `host`, with the registers and
    /// flags the vCPU already holds. `nzcv` is `N Z C V` in bits 31..28.
    ///
    /// This is the engine's entry: guest registers stay resident in `x0`..`x15`
    /// between units, so nothing is reloaded. EL1h, interrupts masked, and
    /// `PSTATE.SSBS` — without it store/reload code runs at half speed.
    pub fn enter_host(&mut self, host: u64, nzcv: u64) -> Result<(), String> {
        self.set(REG_PC, host)?;
        self.set(REG_CPSR, pstate(nzcv))
    }

    /// Enter one of this module's stubs at upper offset `at`.
    ///
    /// A stub is reached by setting `PC`, so the `PSTATE` the vCPU happens to
    /// hold is the one it runs with. Pin it: EL1h with `SSBS` and the current
    /// flags. Before the first `enter_host` nothing else has set it, and EL0
    /// would fault on the first instruction fetched from the upper half.
    ///
    /// Run the entry stub at `at` until it traps with `expect`, and say whether
    /// it did.
    ///
    /// A peer thread's code-drop kick ([`Vm::kick_peers`]) can land inside the
    /// stub, which stops it mid-way at an instruction boundary: the stub is
    /// restarted from its entry, because what it does — copying registers in or
    /// out of the vector area, then trapping — is only meaningful whole.
    fn run_stub(&mut self, at: u64, expect: u16) -> Result<bool, String> {
        loop {
            self.enter_stub(at)?;
            match self.resume()? {
                Exit::Call(code, _) if code == expect => return Ok(true),
                Exit::Kicked => {
                    self.kick_pending = true;
                    continue;
                }
                _ => return Ok(false),
            }
        }
    }

    /// Enter one of this module's stubs at upper offset `at`.
    ///
    /// A stub is reached by setting `PC`, so the `PSTATE` the vCPU happens to
    /// hold is the one it runs with. Pin it: EL1h with `SSBS` and the current
    /// flags. Before the first `enter_host` nothing else has set it, and EL0
    /// would fault on the first instruction fetched from the upper half.
    ///
    /// A slice armed by the caller would fire into the stub's one run and
    /// confuse the exit it expects, so reporting is left off; the caller
    /// restores it after the stub's `resume`.
    fn enter_stub(&mut self, at: u64) -> Result<(), String> {
        self.slice_reports = false;
        self.stub_run = true;
        let nzcv = self.get(REG_CPSR)? & 0xF000_0000;
        self.set(REG_CPSR, 0x3c5 | (1 << 12) | nzcv)?;
        self.set(REG_PC, UPPER + at)
    }

    /// One guest general-purpose register, `x0`..`x15` = `rax`..`r15`.
    pub fn gpr(&self, index: u32) -> Result<u64, String> {
        self.get(index)
    }

    /// Write one guest general-purpose register.
    pub fn set_gpr(&self, index: u32, value: u64) -> Result<(), String> {
        self.set(index, value)
    }

    /// `N Z C V` in bits 31..28 of `PSTATE`.
    pub fn flags(&self) -> Result<u64, String> {
        Ok(self.get(REG_CPSR)? & 0xF000_0000)
    }

    /// After [`Exit::Fault`]: put back the `NZCV` the faulting instruction ran
    /// with. The vCPU is parked in the exception handler, and only `SPSR_EL1`
    /// is architecturally the interrupted code's.
    pub fn restore_fault_flags(&mut self) -> Result<(), String> {
        let interrupted = self.sys(SPSR_EL1)?;
        self.set_flags(interrupted)
    }

    /// Set `NZCV`, keeping the rest of `PSTATE` as it is.
    pub fn set_flags(&mut self, nzcv: u64) -> Result<(), String> {
        let cpsr = self.get(REG_CPSR)?;
        self.set(REG_CPSR, (cpsr & !0xF000_0000) | (nzcv & 0xF000_0000))
    }

    /// Replace `v0` (`xmm0`) alone with `value`, leaving `v1`..`v15` intact.
    pub fn set_xmm0(&mut self, value: u128) -> Result<(), String> {
        let at = self.vector_area();
        self.upper_bytes(at, 16)
            .copy_from_slice(&value.to_le_bytes());
        self.set(17, UPPER + at)?;
        let reported = self.slice_reports;
        let loaded = self.run_stub(LOAD_V0, V0_LOADED)?;
        self.slice_reports = reported;
        if loaded {
            Ok(())
        } else {
            Err("could not load xmm0".into())
        }
    }

    /// Replace `v0`..`v15` (`xmm0`..`xmm15`) with `xmm`, resetting x87/MXCSR.
    pub fn set_xmm(&mut self, xmm: &[u128; 16]) -> Result<(), String> {
        self.set_fpu_state(xmm, &[0.0; 8], 0, 0x037F, 0x1F80)
    }

    /// Replace `v0`..`v15`, x87 stack (`v24`..`v31`), x87 SW/CW (`v20`), and MXCSR (`v21`).
    pub fn set_fpu_state(
        &mut self,
        xmm: &[u128; 16],
        x87: &[f64; 8],
        x87_sw: u16,
        x87_cw: u16,
        mxcsr: u32,
    ) -> Result<(), String> {
        let base = self.vector_area();
        for (i, value) in (0_u64..).zip(xmm) {
            self.upper_bytes(base + i * 16, 16)
                .copy_from_slice(&value.to_le_bytes());
        }
        for (i, value) in (0_u64..).zip(x87) {
            let mut buf = [0_u8; 16];
            buf[0..8].copy_from_slice(&value.to_bits().to_le_bytes());
            self.upper_bytes(base + (16 + i) * 16, 16)
                .copy_from_slice(&buf);
        }
        let mut words = [0_u8; 16];
        words[0..8].copy_from_slice(&u64::from(x87_sw).to_le_bytes());
        words[8..16].copy_from_slice(&u64::from(x87_cw ^ 0x037F).to_le_bytes());
        self.upper_bytes(base + 24 * 16, 16).copy_from_slice(&words);
        let mut mx = [0_u8; 16];
        mx[0..8].copy_from_slice(&u64::from(mxcsr ^ 0x1F80).to_le_bytes());
        self.upper_bytes(base + 25 * 16, 16).copy_from_slice(&mx);
        self.set(17, UPPER + base)?;
        let reported = self.slice_reports;
        let loaded = self.run_stub(LOAD_ONLY_VECTORS, VECTORS_LOADED)?;
        self.slice_reports = reported;
        if loaded {
            Ok(())
        } else {
            Err("could not load the vector registers".into())
        }
    }

    /// One vector register, read straight out of the vCPU.
    pub fn xmm(&self, index: u32) -> Result<u128, String> {
        let mut value = 0_u128;
        check(
            unsafe { hv_vcpu_get_simd_fp_reg(self.vcpu, index, &mut value) },
            "get_simd_fp_reg",
        )?;
        Ok(value)
    }

    /// The program counter, without a stub run.
    pub fn pc(&self) -> Result<u64, String> {
        self.get(REG_PC)
    }

    /// The whole `PSTATE` the vCPU holds: what a [`Exit::Slice`] resume has to
    /// put back along with [`Vm::pc`].
    pub fn pstate(&self) -> Result<u64, String> {
        self.get(REG_CPSR)
    }

    /// Everything the vCPU is standing on, for [`Vm::resume_slice`].
    ///
    /// The scratch registers are the half that is easy to miss: a guest
    /// instruction's lowering keeps values in `x16`..`x25` across several host
    /// words, so a run cut *between* two of them is only resumable with the same
    /// set. Every host stub written between the park and the resume — the
    /// register-file read, the vector loads — spends `x17` on the address of
    /// this vCPU's vector area, and `LOAD_VECTORS` branches through `x16`.
    pub fn park_slice(&self) -> Result<Parked, String> {
        let mut scratch = [0_u64; SCRATCH_REGS];
        for (slot, reg) in scratch.iter_mut().zip(SCRATCH_FIRST..=SCRATCH_LAST) {
            *slot = self.get(reg)?;
        }
        Ok(Parked {
            pc: self.pc()?,
            pstate: self.pstate()?,
            scratch,
        })
    }

    /// Arm this vCPU's slice deadline if it is not already armed: the virtual
    /// timer fires `delay_ns` from now and [`Vm::resume`] ends the guest run
    /// with [`Exit::Slice`] when it does.
    ///
    /// Leaving an already-armed deadline ticking across short WinAPI legs
    /// avoids 3 FFI calls + `mach_absolute_time()` per stop; `EXIT_REASON_VTIMER`
    /// clears `slice_armed` so the next leg re-arms it.
    pub fn arm_slice(&mut self, delay_ns: u64) -> Result<(), String> {
        if self.slice_armed {
            return Ok(());
        }
        // Hypervisor.framework sets the vtimer mask when it reports the
        // activation, and will not report it again until that mask is cleared.
        check(
            unsafe { hv_vcpu_set_vtimer_mask(self.vcpu, false) },
            "vtimer unmask",
        )?;
        // The deadline is absolute in counter ticks: the counter itself is not
        // readable through Hypervisor.framework, but the framework documents
        // `CNTVCT_EL0 = mach_absolute_time() - vtimer_offset`, so the host
        // clock gives the same number.
        // SAFETY: `mach_absolute_time` is a side-effect-free libSystem call.
        let now = unsafe { mach_absolute_time() }.wrapping_sub(self.vtimer_offset);
        self.set_sys(CNTV_CVAL, now.wrapping_add(counter_ticks(delay_ns)))?;
        self.set_sys(CNTV_CTL, CNTV_CTL_ENABLE)?;
        self.slice_armed = true;
        Ok(())
    }

    /// Whether a slice is armed on this vCPU, for the stub runs that must not
    /// report one.
    pub(crate) fn slices_report(&mut self, report: bool) {
        self.slice_reports = report;
    }

    /// Resume translated code exactly where a [`Exit::Slice`] cut it.
    ///
    /// The `pc` is mid-unit but on an instruction boundary — the timer
    /// activation is taken between instructions — so putting it back runs the
    /// rest of the unit and re-executes nothing. The scratch goes back with it:
    /// the words between that `pc` and the end of the guest instruction read
    /// `x16`..`x25`, and the host work that ran in between spent them (see
    /// [`Parked`]).
    pub fn resume_slice(&mut self, parked: &Parked) -> Result<(), String> {
        for (reg, &value) in (SCRATCH_FIRST..=SCRATCH_LAST).zip(&parked.scratch) {
            self.set(reg, value)?;
        }
        self.resume_at(parked.pc, parked.pstate)
    }

    /// Put `pc` and `PSTATE` back without the scratch.
    ///
    /// For a caller that got from the exit to here without running a host stub:
    /// a peer's kick, whose only work in between is a code drop, which writes
    /// memory and the shadow pointer and spends no register. A [`Exit::Slice`]
    /// park is the opposite — the runtime reads the register file at every
    /// quantum boundary — and has to go through [`Vm::resume_slice`].
    pub fn resume_at(&mut self, pc: u64, pstate: u64) -> Result<(), String> {
        self.set(REG_PC, pc)?;
        self.set(REG_CPSR, pstate)
    }

    /// Run until the next exit. After [`Exit::Call`] the next `resume`
    /// continues behind the `hvc`.
    pub fn resume(&mut self) -> Result<Exit, String> {
        let stub = std::mem::take(&mut self.stub_run);
        self.unentered_kick = false;
        if self.slice_reports && self.slice_pending {
            // Nothing has run yet, so the slice ends at the instruction the
            // caller was about to enter — a cut like any other.
            self.slice_pending = false;
            return Ok(Exit::Slice);
        }
        // A peer thread moved a page since our last flush. One load per exit
        // buys the shootdown; the alternative is a stale writable translation
        // outliving a `VirtualProtect` by an unbounded time.
        loop {
            let stage1 = self.shared.stage1.load(Ordering::SeqCst);
            if stage1 != self.stage1_seen {
                // Record first: the flush resumes this vCPU, and a resume that
                // had not recorded the generation yet would flush forever.
                self.stage1_seen = stage1;
                self.flush_tlb_here()?;
                continue;
            }
            // Say what this run's TLB holds, then check nothing moved since:
            // with `shoot_down_peers` bumping `stage1` before it reads this
            // word, one of the two always sees the other (both SeqCst).
            self.set_running(stage1);
            if self.shared.stage1.load(Ordering::SeqCst) == stage1 {
                break;
            }
        }
        if stub {
            self.set_code_entered(u64::MAX);
        } else {
            // A drop published after the engine's last catch-up: report it as
            // the kick it came with, before any guest code runs. Loaded after
            // `running` is published, so a peer waiting on the drop either sees
            // this run or this load sees the drop (both SeqCst).
            let code = self.shared.code.load(Ordering::SeqCst);
            self.set_code_entered(code);
            if code != self.code_seen {
                self.set_running(NOT_RUNNING);
                self.unentered_kick = true;
                return Ok(Exit::Kicked);
            }
        }
        if !stub && self.kick_pending {
            // Nothing has run yet: the caller applies the drop and resumes
            // here, as for a kick that stopped the guest at this instruction.
            self.set_running(NOT_RUNNING);
            self.kick_pending = false;
            return Ok(Exit::Kicked);
        }
        let ran = self.run_vcpu();
        self.set_running(NOT_RUNNING);
        let (syndrome, kicked) = ran?;
        let Some(syndrome) = syndrome else {
            return Ok(if kicked { Exit::Kicked } else { Exit::Slice });
        };
        self.decode_exit(syndrome)
    }

    fn set_code_entered(&self, value: u64) {
        if let Some(entered) = self.shared.code_entered.get(self.slot as usize) {
            entered.store(value, Ordering::SeqCst);
        }
    }

    /// Whether the last [`Exit::Kicked`] stopped the run before it started.
    pub fn take_unentered_kick(&mut self) -> bool {
        std::mem::take(&mut self.unentered_kick)
    }

    /// Record the code generation the engine has applied every drop up to,
    /// which [`Vm::resume`] holds each guest run to.
    pub fn set_code_seen(&mut self, generation: u64) {
        self.code_seen = generation;
    }

    /// Publish this vCPU's [`VmShared`] `running` word. SeqCst on every
    /// store, entering or leaving: entering is the store half of the pair
    /// [`Vm::shoot_down_peers`] relies on, and a slot is checked at bring-up.
    fn set_running(&self, value: u64) {
        if let Some(running) = self.shared.running.get(self.slot as usize) {
            running.store(value, Ordering::SeqCst);
        }
    }

    /// `hv_vcpu_run` until an exit [`Vm::resume`] reports: the `hvc`/fault
    /// syndrome, or `None` for a slice or a kick (the flag says which).
    fn run_vcpu(&mut self) -> Result<(Option<u64>, bool), String> {
        let begun = self.timed.then(std::time::Instant::now);
        let mut kicked = false;
        let syndrome = loop {
            // SAFETY: `vcpu` belongs to this thread; `exit` points at the
            // structure Hypervisor.framework fills for it.
            let info = unsafe {
                check(hv_vcpu_run(self.vcpu), "hv_vcpu_run")?;
                &*self.exit
            };
            if info.reason == EXIT_REASON_VTIMER {
                // The activation set the mask, so this fires once per slice;
                // mark unarmed so the next leg re-arms it.
                self.slice_armed = false;
                if self.slice_reports {
                    break None;
                }
                self.slice_pending = true;
                continue;
            }
            if info.reason == EXIT_REASON_CANCELED {
                // A peer's invalidation: stop mid-unit, at an instruction
                // boundary, so the caller applies it.
                kicked = true;
                break None;
            }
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
            break Some(info.syndrome & 0xffff);
        };
        self.cost.runs += 1;
        if let Some(begun) = begun {
            self.cost.run_ns += u64::try_from(begun.elapsed().as_nanos()).unwrap_or(0);
        }
        Ok((syndrome, kicked))
    }

    /// What an exception exit with `syndrome` means to [`Vm::resume`]'s caller.
    fn decode_exit(&mut self, syndrome: u64) -> Result<Exit, String> {
        if syndrome == FAULT_HVC {
            let esr = self.sys(ESR_EL1)?;
            // At EL0 the guest's exit is an `svc`, relayed through the vector
            // entry: `EC` 0x15 is that trap and its immediate is the kind. Any
            // other syndrome is a real fault, which `Exit::Fault` names from the
            // same registers as an exception taken at EL1 would.
            if el0() && esr >> 26 == 0x15 {
                return Ok(Exit::Call((esr & 0xffff) as u16, self.get(16)?));
            }
            return Ok(Exit::Fault {
                syndrome: esr,
                pc: self.sys(ELR_EL1)?,
                far: self.sys(FAR_EL1)?,
            });
        }
        Ok(Exit::Call(syndrome as u16, self.get(16)?))
    }

    /// Leave the exception taken for [`Exit::Fault`] and run the faulting
    /// instruction again.
    pub fn retry_fault(&mut self) -> Result<(), String> {
        self.set(REG_PC, self.sys(ELR_EL1)?)?;
        self.set(REG_CPSR, self.sys(SPSR_EL1)?)
    }
}

/// `hv_vcpu_create`, waiting out a transient `HV_NO_RESOURCES`.
///
/// The wait is bounded ([`VCPU_WAIT`]) and ends the moment a peer destroys a
/// vCPU, because that is the only way the framework ever has one to give: a
/// vCPU belongs to the host thread that created it, so no other thread can hand
/// this one over. A host with no guest threads exiting in that window answers
/// non-zero, exactly as before — the caller falls back to the interpreter and
/// reports the budget it was refused against.
fn create_vcpu(vcpu: *mut u64, exit: *mut *const ExitInfo, wait: Duration) -> i32 {
    // SAFETY: out-pointers are the caller's own fields.
    let created = unsafe { hv_vcpu_create(vcpu, exit, std::ptr::null()) };
    if created != HV_NO_RESOURCES {
        return created;
    }
    // Counted while waiting, so a peer about to block gives its vCPU back.
    let _waiting = Waiting::enter();
    let deadline = Instant::now() + wait;
    let mut seen = vcpu_generation();
    loop {
        let now = Instant::now();
        if now >= deadline {
            tracing::warn!(
                budget = %vcpu_budget(),
                waited_ms = wait.as_millis(),
                "no vCPU was released while this guest thread waited"
            );
            return created;
        }
        wait_for_release(&mut seen, deadline.saturating_duration_since(now));
        // SAFETY: the same out-pointers, retried after a possible release.
        let retried = unsafe { hv_vcpu_create(vcpu, exit, std::ptr::null()) };
        if retried != HV_NO_RESOURCES {
            if retried == 0 {
                tracing::info!(
                    budget = %vcpu_budget(),
                    "a waiting guest thread got the vCPU a peer released"
                );
            }
            return retried;
        }
    }
}

/// The release generation every refused thread waits on.
fn vcpu_generation() -> u64 {
    match VCPU_FREED.lock() {
        Ok(generation) => *generation,
        Err(poisoned) => *poisoned.into_inner(),
    }
}

/// Park until a vCPU is destroyed (the generation moves) or `timeout` expires.
fn wait_for_release(seen: &mut u64, timeout: Duration) {
    let Ok(generation) = VCPU_FREED.lock() else {
        std::thread::sleep(timeout);
        return;
    };
    if *generation != *seen {
        *seen = *generation;
        return;
    }
    match VCPU_FREED_CV.wait_timeout(generation, timeout) {
        Ok((generation, _)) => *seen = *generation,
        Err(poisoned) => *seen = *poisoned.into_inner().0,
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        // A refused attach never had a vCPU: nothing to destroy, uncount or
        // announce, only the slot to give back.
        if self.created {
            // SAFETY: the vCPU was created by `bring_up` on this thread, and
            // this is its only destroy. The slot goes back below so that a
            // later vCPU can reuse the cache, table and shadow stack that came
            // with it.
            unsafe { hv_vcpu_destroy(self.vcpu) };
            LIVE_VCPUS.fetch_sub(1, Ordering::AcqRel);
            // Wake every thread the framework refused: this vCPU is the one
            // they were waiting for.
            announce_vcpu_freed();
        }
        if let Some(handle) = self.shared.vcpus.get(self.slot as usize) {
            handle.store(NO_VCPU, Ordering::Release);
        }
        release_slot(&self.shared.slots, self.slot);
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    /// The one code the vCPU wait keys on, spelled as the framework does: a
    /// wrong sign or a stale literal would turn the retry into dead code and
    /// leave every `HV_NO_RESOURCES` a silent fallback to the interpreter.
    #[test]
    fn the_refusal_code_is_hv_no_resources() {
        assert_eq!(HV_NO_RESOURCES, 0xfae9_4005_u32 as i32);
        assert!(HV_NO_RESOURCES < 0, "the framework returns a signed error");
    }

    /// Open one guest session and keep it open until the returned channel says
    /// so, reporting the span it got. Threads, not the test's own: a vCPU
    /// belongs to the thread that created it, which is why `child_spawn` builds
    /// a child session inside the child's host thread.
    fn open_session() -> (
        std::sync::mpsc::Receiver<Result<u64, String>>,
        std::sync::mpsc::Sender<()>,
        std::thread::JoinHandle<()>,
    ) {
        let (opened, report) = std::sync::mpsc::channel();
        let (stop, hold) = std::sync::mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            let vm = match Vm::new() {
                Ok(vm) => vm,
                Err(e) => {
                    opened.send(Err(e)).ok();
                    return;
                }
            };
            opened.send(Ok(vm.ipa_base())).ok();
            hold.recv().ok();
        });
        (report, stop, handle)
    }

    /// Two guest sessions in one process — what a guest child needs. Before the
    /// VM was shared, the second `Vm::new` failed with `HV_BUSY` (`0xfae94002`)
    /// because Hypervisor.framework allows one VM per process, and the child
    /// silently fell back to the interpreter.
    ///
    /// Skips on a binary without the hypervisor entitlement (`0xfae94007`),
    /// like every test that needs a real VM.
    #[test]
    fn sessions_share_one_vm_and_each_own_a_span() {
        let first = open_session();
        let second = open_session();
        let mut bases = Vec::new();
        for (report, _, _) in [&first, &second] {
            match report.recv() {
                Ok(Ok(base)) => bases.push(base),
                Ok(Err(e)) if e.contains("0xfae94007") => {
                    first.1.send(()).ok();
                    second.1.send(()).ok();
                    return;
                }
                Ok(Err(e)) => panic!("a guest session must open on the shared VM: {e}"),
                Err(e) => panic!("the session thread went away: {e}"),
            }
        }
        for (report, stop, handle) in [first, second] {
            stop.send(()).ok();
            handle.join().expect("the session thread joined");
            drop(report);
        }
        assert_ne!(
            bases.first(),
            bases.get(1),
            "two sessions cannot share a span"
        );
        for base in &bases {
            assert_eq!(
                base % space::SESSION_SPAN,
                0,
                "{base:#x} is not the start of a session span"
            );
        }
    }

    /// A parked slice is a point *inside* a guest instruction's lowering, so
    /// resuming it has to hand back the translator's scratch as well as `pc`.
    ///
    /// The host work between two legs spends it: reading the register file
    /// leaves `x17` pointing at this vCPU's vector area and `LOAD_VECTORS`
    /// branches through `x16`. A resume that restores only `pc`/`PSTATE` runs
    /// the rest of the lowering with those — which is a table index, a store
    /// address or a branch target made of the vector area's address, and it
    /// faults at EL0 because that page is EL1-only.
    ///
    /// Skips on a binary without the hypervisor entitlement, like every test
    /// that needs a real vCPU (`0xfae94007`).
    #[test]
    fn a_parked_slice_hands_back_the_scratch_the_host_spends() {
        let mut vm = match Vm::new() {
            Ok(vm) => vm,
            Err(e) if e.contains("0xfae94007") => return,
            Err(e) => panic!("open the session: {e}"),
        };
        // What a lowering would be holding across the host word the slice cut.
        let held: [u64; SCRATCH_REGS] = std::array::from_fn(|i| 0x5a5a_0000_0000_0001 + i as u64);
        for (reg, &value) in (SCRATCH_FIRST..=SCRATCH_LAST).zip(&held) {
            vm.set(reg, value).expect("seed the scratch");
        }
        let parked = vm.park_slice().expect("park");
        assert_eq!(parked.scratch, held, "the park carries the scratch");

        // The register-file read the runtime does at every quantum boundary.
        vm.registers().expect("read the register file");
        assert_ne!(
            vm.get(17).expect("x17"),
            held[1],
            "the read must spend x17, or this test proves nothing"
        );

        vm.resume_slice(&parked).expect("resume");
        for (reg, &value) in (SCRATCH_FIRST..=SCRATCH_LAST).zip(&held) {
            assert_eq!(
                vm.get(reg).expect("scratch"),
                value,
                "x{reg} came back as the host left it, not as the guest was holding it"
            );
        }
    }

    /// Every stub is entered by *setting `PC`*, not by branching, so a shared
    /// address is not a link error — it runs the wrong stub and reports the
    /// exit code of whichever one it landed on. That is how `set_xmm` came to
    /// run the TLB flush at `0xa00` and return success: same address, same
    /// `hvc` immediate, nothing loaded. Keep the two sets disjoint.
    #[test]
    fn every_stub_has_its_own_slot_and_its_own_exit() {
        let slots = [
            ("load and branch", LOAD_VECTORS),
            ("save", SAVE_VECTORS),
            ("flush the TLB", Vm::TLBI_STUB),
            ("load and stop", LOAD_ONLY_VECTORS),
            ("load v0", LOAD_V0),
        ];
        for (i, (name, at)) in slots.iter().enumerate() {
            assert_eq!(at % 0x10, 0, "{name} is not 16-byte aligned");
            assert!(*at < 0x1000, "{name} left the vectors page at {at:#x}");
            for (other, at_other) in slots.iter().skip(i + 1) {
                assert!(
                    at.abs_diff(*at_other) >= 0x40,
                    "{name} at {at:#x} overlaps {other} at {at_other:#x}"
                );
            }
        }
        let exits = [
            ("saved", VECTORS_SAVED),
            ("tlbi", TLBI_HVC),
            ("loaded", VECTORS_LOADED),
            ("v0 loaded", V0_LOADED),
            ("fault", FAULT_HVC as u16),
        ];
        for (i, (name, code)) in exits.iter().enumerate() {
            for (other, code_other) in exits.iter().skip(i + 1) {
                assert_ne!(
                    code, code_other,
                    "{name} and {other} report the same `hvc` immediate"
                );
            }
        }
    }
}
