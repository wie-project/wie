//! WIE CPU abstraction: backends implement [`CpuEngine`].
//!
//! - **Default on Apple silicon:** `vm::VmCpu` (translated code inside a
//!   Hypervisor.framework VM), falling back to [`IcedCpu`] when the VM cannot
//!   open.
//! - **Default elsewhere, and `WIE_CPU=iced`:** [`IcedCpu`] iced-x86
//!   interpreter.
//!
//! Scope: **x86-64 only** (no i386). Universal PE64 — no per-EXE cheats.
//! Unicorn and the Cranelift JIT have been removed; see git history.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use thiserror::Error;

pub mod a64;
pub mod activity;
pub mod clock;
mod consts;
mod exec;
pub mod guest_layout;
pub mod host;
mod iced_cpu;
mod lock;
mod mem;
mod regs;
mod simd;
pub mod syscall;
mod teb;
/// The Hypervisor.framework backend: see [`vm::hv`] and [`vm::Mirror`].
/// Declared everywhere because [`VmStats`] is part of [`CpuEngine`]; the
/// backend itself is gated inside.
pub mod vm;
mod x87_math;

/// Instruction-retirement counters a backend can report.
///
/// Backend-agnostic on purpose: the runtime prints whatever a backend fills in,
/// and absent counters simply stay zero.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ExecStats {
    /// Guest instructions executed by the iced interpreter.
    pub iced_insns: u64,
}

/// Per-engine execution counters ([`CpuEngine::cpu_stats`]).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CpuStats {
    /// Retirement counters.
    pub exec: ExecStats,
}

impl CpuStats {
    /// Fold another engine's counters into this one (per-thread roll-up).
    pub fn merge_engine(&mut self, other: &Self) {
        self.exec.iced_insns = self.exec.iced_insns.saturating_add(other.exec.iced_insns);
    }
}

/// Dump residual iced-interpreter mnemonic histogram (`WIE_EXEC_TRACE=1`).
pub use clock::{counter_hz, counter_scale, counter_ticks};
pub use exec::degraded_insn_count;
pub use exec::dump_iced_counters;
pub use iced_cpu::IcedCpu;
/// Windows `PAGE_*` constants and software access checks.
pub use mem::protect;
pub use mem::{
    ERROR_INVALID_ADDRESS, ERROR_INVALID_PARAMETER, ERROR_NOT_ENOUGH_MEMORY,
    GUEST_ALLOC_GRANULARITY, GuestMemBackend, GuestMemory, GuestRegion, MEM_COMMIT, MEM_DECOMMIT,
    MEM_FREE, MEM_IMAGE, MEM_MAPPED, MEM_PRIVATE, MEM_RELEASE, MEM_RESERVE, MemType,
    MemoryBasicInformation, MemoryUsage, MmapArenaBackend, PAGE_SIZE, PAGE_SIZE_USIZE, PageMap,
    PageRun, PageState, RegionKind, RegionTable, SharedPages, VaEvent, VaOp, VadNode, VadTable,
    align_down, align_up, va_history_recent, va_records_for_page, win32_from_cpu_error,
};
pub use mem::{count_for, guest_bytes};
pub use regs::{RegFile, Rflags, ThreadContext};
/// SIMD pixel helpers for the GUI present path (NEON on aarch64).
pub use simd::{
    blend_0rgb_4x, fill_0rgb_4x, mask_bgra_to_0rgb, mask_words_to_0rgb, mul_0rgb_4x,
    stretch_nearest, stretch_nearest_masked_strided, stretch_nearest_strided,
};
/// Per-thread TEB ownership, allocation, and initialization.
pub use teb::{PerThreadTeb, TebInit, TebPool};
pub use vm::VmStats;

/// How many vCPUs this process holds against the VM's limit, as one loggable
/// line: `"12/64 vCPUs"`.
///
/// A guest thread needs one, on the thread that runs it, and the framework
/// refuses the sixty-fifth — which is the fallback to the interpreter a guest
/// child reports as `backend=iced`. Reported per child spawn and per refusal,
/// so a run says which of the two it hit. Off the VM backend there is no budget
/// and nothing to report.
#[must_use]
pub fn vcpu_budget() -> String {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        vm::vcpu_budget()
    }
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    {
        "no VM".to_owned()
    }
}

/// Guest GS segment base — points to the Thread Environment Block (TEB).
/// Shared with `wie_runtime::DEFAULT_LAYOUT.teb_low.base`.
pub const GS_BASE: u64 = 0x0000_0000_7EFD_0000;

/// Memory protection flags for [`CpuEngine::mem_map`] (Unicorn-compatible r/w/x bits).
///
/// Convert to Windows `PAGE_*` via [`mem::protect::page_protect_from_rwx`].
pub mod perm {
    /// Read bit.
    pub const READ: u32 = 1;
    /// Write bit.
    pub const WRITE: u32 = 2;
    /// Execute bit.
    pub const EXEC: u32 = 4;
    /// Read + write + execute.
    pub const ALL: u32 = READ | WRITE | EXEC;
}

/// Unicorn-style read/write/execute permission bits.
///
/// Deliberately *not* interchangeable with [`mem::protect::PageProtect`]: the
/// two encodings collide numerically (rwx `EXEC` == `PAGE_READWRITE` == `4`)
/// while meaning different things, so mixing them silently either denied all
/// access or widened it. Converting now requires naming the direction, via
/// [`mem::protect::PageProtect::from_rwx`] / [`mem::protect::PageProtect::to_rwx`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RwxPerms(u32);

impl RwxPerms {
    /// No access.
    pub const NONE: Self = Self(0);
    /// Read + write + execute.
    pub const ALL: Self = Self(perm::ALL);
    /// Read only.
    pub const READ: Self = Self(perm::READ);
    /// Read + write (typical data mapping).
    pub const READ_WRITE: Self = Self(perm::READ | perm::WRITE);

    #[must_use]
    pub const fn new(read: bool, write: bool, exec: bool) -> Self {
        let mut bits = 0;
        if read {
            bits |= perm::READ;
        }
        if write {
            bits |= perm::WRITE;
        }
        if exec {
            bits |= perm::EXEC;
        }
        Self(bits)
    }

    /// Wrap raw Unicorn-style bits (host mapping APIs, legacy call sites).
    #[must_use]
    pub const fn from_bits(bits: u32) -> Self {
        Self(bits & perm::ALL)
    }

    /// Raw bits, for the arena/mmap layer.
    #[must_use]
    pub const fn bits(self) -> u32 {
        self.0
    }

    #[must_use]
    pub const fn read(self) -> bool {
        self.0 & perm::READ != 0
    }

    #[must_use]
    pub const fn write(self) -> bool {
        self.0 & perm::WRITE != 0
    }

    #[must_use]
    pub const fn exec(self) -> bool {
        self.0 & perm::EXEC != 0
    }
}

/// Result of stopping on a code-hook / stop-bitmap hit.
#[derive(Debug, Clone, Copy, Default)]
pub struct CodeHookOutcome {
    /// Whether a host-stop address was hit.
    pub hit: bool,
    /// Hit guest address.
    pub address: u64,
    /// Instruction size (if known); may be 0 for interpreter stops.
    pub size: u32,
}

/// Win32 exception codes for hardware faults.
pub mod exception_code {
    /// Access violation (read/write/execute of invalid memory).
    pub const ACCESS_VIOLATION: u32 = 0xC000_0005;
    /// Integer division by zero.
    pub const INT_DIVIDE_BY_ZERO: u32 = 0xC000_0094;
    /// Integer overflow (e.g. `INTO` with overflow flag set).
    pub const INT_OVERFLOW: u32 = 0xC000_0095;
    /// Stack overflow (page guard hit near stack limit).
    pub const STACK_OVERFLOW: u32 = 0xC000_00FD;
    /// Privileged instruction.
    pub const PRIV_INSTRUCTION: u32 = 0xC000_0096;
    /// Illegal instruction.
    pub const ILLEGAL_INSTRUCTION: u32 = 0xC000_001D;
    /// Breakpoint (`int3`, `debugbreak`).
    pub const BREAKPOINT: u32 = 0x8000_0003;
    /// Fast-fail / stack cookie overrun (`int 0x29`, `__fastfail`).
    pub const STACK_BUFFER_OVERRUN: u32 = 0xC000_0409;
}

/// Invalid guest memory access diagnostics (demand-paging / faults).
#[derive(Debug, Clone, Copy, Default)]
pub struct InvalidMemoryAccess {
    /// Whether an invalid access was observed.
    pub hit: bool,
    /// Win32 exception code (e.g. `exception_code::ACCESS_VIOLATION`).
    pub exception_code: u32,
    /// Access type (backend-specific; 0 if unused).
    pub access_type: i32,
    /// Faulting address.
    pub address: u64,
    /// Access size.
    pub size: i32,
    /// Write value when applicable.
    pub value: i64,
}

/// Backend-neutral CPU / memory errors.
#[derive(Debug, Error)]
pub enum CpuError {
    /// Backend failure message.
    #[error("{0}")]
    Message(String),
    /// Integer divide-by-zero at the given instruction pointer.
    #[error("integer divide by zero at rip={0:#x}")]
    DivideByZero(u64),
    /// Win32 failure: `GetLastError` code plus a static context message.
    ///
    /// The typed counterpart to the legacy `win32(N): …` string form that
    /// [`mem::win32_from_cpu_error`] parses — extraction is a direct field
    /// read instead of a string scan.
    #[error("win32({0}): {1}")]
    Win32(u32, &'static str),
}

/// Process-wide request that every engine leave guest code.
///
/// The runtime sets it when one thread must have the others out of guest code
/// before it proceeds — today only `ExitProcess`, which may not run the
/// process-detach notifications while a peer still executes. A cooperative stop
/// is otherwise only observed at a quantum boundary, and one quantum is
/// `instruction_budget` instructions (20 M): milliseconds under the VM, whose
/// preemption slice cuts a run every 10 ms, but seconds under the iced
/// interpreter in a debug build, which is why waiting for the boundary alone
/// was not enough.
///
/// Engines poll it inside [`CpuEngine::run_until_stop`] at a coarse checkpoint
/// ([`STOP_POLL_INSNS`]), so the load is once per that many retired guest
/// instructions and never on the per-block or per-instruction path. A run that
/// ends on the request returns the same no-hit outcome a budget expiry does:
/// the caller's quantum loop then re-enters, observes the stop on activation,
/// and finishes the thread.
#[derive(Debug, Clone, Default)]
pub struct StopSignal(Arc<AtomicBool>);

impl StopSignal {
    /// A signal nobody has requested yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Ask every engine polling this signal to end its current quantum.
    pub fn request(&self) {
        self.0.store(true, Ordering::Release);
    }

    /// Whether a stop was requested.
    #[must_use]
    pub fn is_requested(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// Guest instructions one engine may retire between two [`StopSignal`] polls.
///
/// The checkpoint granularity for the stop above, and the reason that stop
/// costs the hot path nothing: between polls the dispatcher pays one counter
/// compare, and the single atomic load happens only once per this many retired
/// instructions — so the interpreter's dispatch loop and the VM's per-unit
/// exit carry no check at all. 64 Ki instructions is ~60 ms even for the
/// debug-built interpreter, i.e. far inside the exit's tolerance.
pub const STOP_POLL_INSNS: usize = 1 << 16;

/// Outcome of running until a code hook or stop condition.
#[derive(Debug, Clone, Copy)]
pub struct RunUntilHook {
    /// Code hook hit (fake API / trampoline).
    pub code: CodeHookOutcome,
    /// Invalid memory diagnostics (if any).
    pub invalid_memory: InvalidMemoryAccess,
}

/// Minimal CPU + guest memory surface used by WIE runtime and WinAPI.
///
/// Object-safe so the session can hold `Box<dyn CpuEngine>`.
///
/// `Send` is required so a shared engine can move behind a `Mutex` onto
/// worker host threads (access is still serialized by that mutex).
pub trait CpuEngine: Send {
    /// Map a guest VA range.
    ///
    /// # Errors
    /// Backend mapping failure.
    fn mem_map(&mut self, address: u64, size: usize, perms: RwxPerms) -> Result<(), CpuError>;

    /// Write guest memory.
    ///
    /// # Errors
    /// Unmapped / backend write failure.
    fn mem_write(&mut self, address: u64, bytes: &[u8]) -> Result<(), CpuError>;

    /// Read guest memory.
    ///
    /// # Errors
    /// Unmapped / backend read failure.
    fn mem_read(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), CpuError>;

    /// Soft-translate a contiguous guest range to a host data pointer.
    ///
    /// Used by `Interlocked*` (aligned host atomics) and bulk helpers. Returns
    /// `None` when the range is unmapped, SPC denies the access, multi-arena,
    /// or (for `write`) the span is executable (must go through store+SMC).
    ///
    /// Default: no host span (callers fall back to `mem_read` / `mem_write`).
    fn host_span(&mut self, _address: u64, _len: usize, _write: bool) -> Option<*mut u8> {
        None
    }

    /// Borrow a contiguous guest range as a host slice for reading.
    ///
    /// The safe counterpart to [`Self::host_span`]: callers get a `&[u8]` whose
    /// lifetime is tied to `&self`, so the borrow checker prevents holding it
    /// across a mutation that could remap the arena. Prefer this over
    /// `host_span` — it keeps `unsafe` inside this crate, which is the only one
    /// permitted to use it.
    ///
    /// `None` when the range is unmapped, denied by software permissions, or
    /// spans more than one arena; callers fall back to `mem_read`.
    fn host_slice(&self, _address: u64, _len: usize) -> Option<&[u8]> {
        None
    }

    /// Borrow a contiguous guest range as a host slice for writing.
    ///
    /// The mutable counterpart to [`Self::host_slice`]: callers get a
    /// `&mut [u8]` tied to `&self`, so the borrow checker prevents holding it
    /// across a mutation that could remap the arena.
    ///
    /// SMC correctness is preserved by construction: like `host_span(..,
    /// write=true)`, executable spans are denied (RX pages yield `None`). The
    /// `mem_write` code-invalidation path is therefore bypassed but can never
    /// be needed for a returned slice.
    ///
    /// `None` when the range is unmapped, denied by software permissions,
    /// executable, or spans more than one arena; callers fall back to
    /// `mem_write`.
    fn host_slice_mut(&self, _address: u64, _len: usize) -> Option<&mut [u8]> {
        None
    }

    /// Atomically swap `value` into the 32-bit guest word at `address`, and
    /// return the word that was there.
    ///
    /// Exists for a lock that guest code also takes: the guest acquires it with
    /// a locked `xchg` on guest memory, so the host side has to be an atomic
    /// read-modify-write on the same bytes. A host `mem_read` followed by a
    /// `mem_write` would let both sides believe they hold it, and a lock that
    /// only one side honours is no lock.
    ///
    /// # Errors
    /// The address is unmapped, denied by software permissions, executable (the
    /// one span a host store must never make), or straddles a page.
    fn mem_atomic_swap_u32(&mut self, address: u64, _value: u32) -> Result<u32, CpuError> {
        Err(CpuError::Message(format!(
            "atomic guest access at {address:#x} is not supported by this backend"
        )))
    }

    /// Atomically compare-and-swap the 64-bit guest word at `address`: returns
    /// `(swapped, previous)`.
    ///
    /// The host half of a lock-free loop guest code also runs against the same
    /// word — the process heap's bump cursor, where a read followed by a write
    /// hands the same bytes to two allocators. Both this and the guest's own
    /// locked `cmpxchg` are atomics on one shared page, so they serialise.
    ///
    /// # Errors
    /// The address is unmapped, denied by software permissions, executable, or
    /// not 8-byte aligned; `Err` from this method means "this backend cannot
    /// make the access atomic", never "the swap lost a race" (that is
    /// `Ok((false, _))`).
    fn mem_atomic_cas_u64(
        &mut self,
        address: u64,
        _expected: u64,
        _new: u64,
    ) -> Result<(bool, u64), CpuError> {
        Err(CpuError::Message(format!(
            "atomic guest access at {address:#x} is not supported by this backend"
        )))
    }

    /// Run the native atomic `op` once on the 4-byte guest cell at `address`
    /// and return its result: a host `Interlocked*` that guest `lock`
    /// instructions race on the same word.
    ///
    /// # Errors
    /// As [`Self::mem_atomic_cas_u64`]; `op` did not run.
    fn mem_atomic_i32(
        &mut self,
        address: u64,
        _op: &mut dyn FnMut(&std::sync::atomic::AtomicI32) -> i32,
    ) -> Result<i32, CpuError> {
        Err(CpuError::Message(format!(
            "atomic guest access at {address:#x} is not supported by this backend"
        )))
    }

    /// The 8-byte twin of [`Self::mem_atomic_i32`].
    ///
    /// # Errors
    /// As [`Self::mem_atomic_cas_u64`]; `op` did not run.
    fn mem_atomic_i64(
        &mut self,
        address: u64,
        _op: &mut dyn FnMut(&std::sync::atomic::AtomicI64) -> i64,
    ) -> Result<i64, CpuError> {
        Err(CpuError::Message(format!(
            "atomic guest access at {address:#x} is not supported by this backend"
        )))
    }

    /// Atomically compare-and-swap the 16-byte guest cell at `address`:
    /// returns `(swapped, previous)` with the low quadword in the low half.
    ///
    /// The 16-byte twin of [`Self::mem_atomic_cas_u64`], and the one that
    /// matters for a shared free list: the head pointer and its ABA tag move as
    /// a pair, so a stale-`tag` retry can never observe a half-updated cell.
    ///
    /// # Errors
    /// The address is unmapped, denied by software permissions, executable, or
    /// not 16-byte aligned.
    fn mem_atomic_cas_u128(
        &mut self,
        address: u64,
        _expected: u128,
        _new: u128,
    ) -> Result<(bool, u128), CpuError> {
        Err(CpuError::Message(format!(
            "atomic guest access at {address:#x} is not supported by this backend"
        )))
    }

    /// Copy `len` bytes guest→guest with `memmove` semantics.
    ///
    /// Returns `false` when either side cannot be resolved to a single mapped
    /// span, leaving the caller to fall back to `mem_read` + `mem_write`.
    fn mem_copy(&mut self, _dst: u64, _src: u64, _len: usize) -> bool {
        false
    }

    /// Fill `len` guest bytes with `byte`. `false` if not directly mappable.
    fn mem_fill(&mut self, _address: u64, _byte: u8, _len: usize) -> bool {
        false
    }

    /// Drop the contents of a committed range, which reads as anything until it
    /// is written. `false` when it is not one writable span.
    fn mem_discard(&mut self, _address: u64, _len: usize) -> bool {
        false
    }

    /// Drop the host-side page mappings that host reads/writes of guest memory
    /// left behind, returning how many bytes of address space were cycled.
    ///
    /// Only the VM backend needs it: its guest pages are owned by the
    /// hypervisor, and every page the host also touches is counted twice in the
    /// process footprint until the host mapping goes away. The data survives.
    /// Rate-limited and a no-op elsewhere.
    fn mem_reclaim_host_maps(&mut self) -> usize {
        0
    }

    /// Guest memory generation epoch (TLB / pin invalidation). Default `0`.
    fn mem_generation(&self) -> u64 {
        0
    }

    /// Install persistent code + invalid-memory hooks for the fake-API range.
    ///
    /// # Errors
    /// Hook registration failure.
    fn install_runtime_hooks(
        &mut self,
        hook_begin: u64,
        hook_end: u64,
        stop_bitmap: std::sync::Arc<[u8]>,
    ) -> Result<(), CpuError>;

    /// Install the process-wide [`StopSignal`] this engine polls to end a
    /// quantum early (see [`STOP_POLL_INSNS`]).
    ///
    /// A second call rather than a parameter of [`Self::install_runtime_hooks`]
    /// because the signal is owned by the WinAPI state, which the runtime builds
    /// *after* the hooks. The engine keeps it independently of the hook window,
    /// so the two installs may come in either order.
    fn install_stop_signal(&mut self, _stop_signal: StopSignal) {}

    /// Snapshot of the engine's retirement counters (`None` when it keeps none).
    fn cpu_stats(&self) -> Option<CpuStats> {
        None
    }

    /// Snapshot of VM-backend boundary counters (`None` for non-VM backends).
    ///
    /// [`CpuStats`] covers guest work only; `hv_vcpu_run` counts,
    /// translation-unit timings and shadow-guard faults have no honest mapping
    /// onto it. This carries them under their own names instead, so a
    /// `WIE_RUNTIME_PROFILE` run can report VM work without `WIE_VM_STATS`.
    fn vm_stats(&self) -> Option<VmStats> {
        None
    }

    /// Active guest memory storage backend name (always `mmap`).
    fn mem_backend_name(&self) -> &'static str {
        "hash"
    }

    /// Register a named guest VA region (stack, heap, image, …).
    /// Used by the region table; no-op if the backend ignores it.
    fn register_region(&mut self, _region: mem::GuestRegion) {}

    /// Look up the named region containing `va`, if any.
    fn find_region(&self, _va: u64) -> Option<mem::GuestRegion> {
        None
    }

    /// `VirtualAlloc` — reserve and/or commit private guest pages.
    ///
    /// # Errors
    /// Invalid flags/address or out of guest VA (`CpuError::Win32` carries the
    /// `GetLastError` code).
    fn virtual_alloc(
        &mut self,
        _addr: u64,
        _size: usize,
        _alloc_type: u32,
        _protect: u32,
    ) -> Result<u64, CpuError> {
        Err(CpuError::Win32(120, "VirtualAlloc not implemented"))
    }

    /// `VirtualAlloc2` with optional `MEM_ADDRESS_REQUIREMENTS` (`lowest`, `highest`, `alignment`).
    #[allow(clippy::too_many_arguments)]
    fn virtual_alloc_with_requirements(
        &mut self,
        addr: u64,
        size: usize,
        alloc_type: u32,
        protect: u32,
        _lowest: u64,
        _highest: u64,
        _alignment: u64,
    ) -> Result<u64, CpuError> {
        self.virtual_alloc(addr, size, alloc_type, protect)
    }

    /// `VirtualFree` — decommit or release.
    ///
    /// # Errors
    /// Invalid free type / address.
    fn virtual_free(&mut self, _addr: u64, _size: usize, _free_type: u32) -> Result<(), CpuError> {
        Err(CpuError::Win32(120, "VirtualFree not implemented"))
    }

    /// `VirtualProtect` — change page protect; returns previous protect of the first page.
    ///
    /// # Errors
    /// Non-committed range, cross-allocation, or unsupported protect.
    fn virtual_protect(
        &mut self,
        _addr: u64,
        _size: usize,
        _new_protect: u32,
    ) -> Result<u32, CpuError> {
        Err(CpuError::Win32(120, "VirtualProtect not implemented"))
    }

    /// `VirtualQuery` — describe the page state at `addr`.
    fn virtual_query(&self, addr: u64) -> MemoryBasicInformation {
        MemoryBasicInformation {
            base_address: addr & !0xfff,
            allocation_base: 0,
            allocation_protect: 0,
            region_size: PAGE_SIZE,
            state: MEM_FREE,
            protect: 0,
            type_: 0,
        }
    }

    /// Map pages of a section's host backing as a live view of a shared section,
    /// and return the guest base.
    ///
    /// Unlike [`Self::virtual_alloc`], the bytes are not this address space's: the
    /// view borrows the section's host pages ([`SharedPages`]), so a store through
    /// one view is what every other view of the same section — in this session or
    /// another — reads back, live. Released with `UnmapViewOfFile`, which is
    /// `VirtualFree(MEM_RELEASE)` on the returned base.
    ///
    /// `at` is the base the caller wants, 0 for any; it must be free and at the
    /// allocation granularity, like `offset`. `len` is rounded up to whole host
    /// pages, and the caller checks the range fits the section.
    ///
    /// # Errors
    /// Unsupported protect, unaligned or out-of-section range, no free guest VA
    /// or an occupied `at`.
    ///
    /// Default: not implemented (a backend that cannot share memory).
    fn map_shared(
        &mut self,
        _at: u64,
        _pages: &Arc<SharedPages>,
        _offset: u64,
        _len: usize,
        _protect: u32,
    ) -> Result<u64, CpuError> {
        Err(CpuError::Win32(120, "map_shared not implemented"))
    }

    /// Full memory barrier on every processor that runs a thread of this
    /// process (`FlushProcessWriteBuffers`).
    ///
    /// The default covers the calling thread only.
    fn flush_process_write_buffers(&mut self) {
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
    }

    /// `FlushInstructionCache` — drop cached translations for `[addr, addr+size)`.
    ///
    /// Microsoft Learn: after software patches code, flush so the CPU fetches
    /// the new bytes. Under WIE that means dropping the translations that cover
    /// the patched range so the backend re-reads it.
    ///
    /// When `size == 0`, flush the whole process instruction cache.
    /// Default: success no-op (backends that never translate).
    ///
    /// # Errors
    /// Backend-specific (normally never).
    fn flush_instruction_cache(&mut self, _addr: u64, _size: usize) -> Result<(), CpuError> {
        Ok(())
    }

    /// Map a PE image range as `MEM_IMAGE` (committed) with Unicorn-style `perms`.
    ///
    /// Default: same as [`Self::mem_map`] (private).
    ///
    /// # Errors
    /// Backend mapping failure.
    fn mem_map_image(
        &mut self,
        address: u64,
        size: usize,
        perms: RwxPerms,
    ) -> Result<(), CpuError> {
        self.mem_map(address, size, perms)
    }

    /// [`Self::mem_map_image`], with the first `size` bytes of `file` as the
    /// contents: the image as it is in memory. Writes stay in this address space.
    ///
    /// `false` when the backend cannot, and has mapped nothing.
    ///
    /// # Errors
    /// Backend mapping failure.
    fn mem_map_image_file(
        &mut self,
        _address: u64,
        _size: usize,
        _perms: RwxPerms,
        _file: &std::fs::File,
    ) -> Result<bool, CpuError> {
        Ok(false)
    }

    /// Run until a stop-bitmap hit, invalid memory, or instruction budget.
    ///
    /// # Errors
    /// Emulation backend failure.
    fn run_until_stop(
        &mut self,
        begin: u64,
        until: u64,
        timeout: u64,
        count: usize,
        hook_begin: u64,
        hook_end: u64,
    ) -> Result<RunUntilHook, CpuError>;

    /// Win64: pop return address, set `RAX`, set `RIP` to return.
    ///
    /// # Errors
    /// Register/stack failure.
    fn return_from_win64_api(&mut self, rax: u64) -> Result<u64, CpuError>;

    /// The guest `rip` a preemption slice cut the vCPU on, when the backend
    /// parked a partially-executed unit for its next leg.
    ///
    /// [`Self::read_rip`] answers with the *unit entry* the backend was
    /// executing, which names a function but not the instruction: a slice cuts a
    /// translation wherever the timer fires, and the parked host `pc` is the only
    /// record of where. A diagnostic reader (the `WIE_RUNTIME_PROFILE`
    /// `thread_rips:` block) is the only caller, so the default is `None` and a
    /// backend that cannot say does not guess.
    fn parked_rip(&mut self) -> Option<u64> {
        None
    }

    /// # Errors
    fn read_rip(&mut self) -> Result<u64, CpuError>;
    /// # Errors
    fn write_rip(&mut self, value: u64) -> Result<(), CpuError>;
    /// # Errors
    fn read_rsp(&mut self) -> Result<u64, CpuError>;
    /// # Errors
    fn write_rsp(&mut self, value: u64) -> Result<(), CpuError>;
    /// # Errors
    fn read_rax(&mut self) -> Result<u64, CpuError>;
    /// # Errors
    fn write_rax(&mut self, value: u64) -> Result<(), CpuError>;
    /// Write the low 64 bits of XMM0 (the Win64 floating/vector return
    /// register) — used by FP-returning API stubs (e.g. UCRT `log10`).
    ///
    /// # Errors
    fn write_xmm0(&mut self, _value: u64) -> Result<(), CpuError> {
        Err(CpuError::Message("write_xmm0 not implemented".into()))
    }
    /// # Errors
    fn read_rcx(&mut self) -> Result<u64, CpuError>;
    /// # Errors
    fn write_rcx(&mut self, value: u64) -> Result<(), CpuError>;
    /// # Errors
    fn read_rdx(&mut self) -> Result<u64, CpuError>;
    /// # Errors
    fn write_rdx(&mut self, value: u64) -> Result<(), CpuError>;
    /// # Errors
    fn read_r8(&mut self) -> Result<u64, CpuError>;
    /// # Errors
    fn write_r8(&mut self, value: u64) -> Result<(), CpuError>;
    /// # Errors
    fn read_r9(&mut self) -> Result<u64, CpuError>;
    /// # Errors
    fn write_r9(&mut self, value: u64) -> Result<(), CpuError>;
    /// # Errors
    fn read_rbx(&mut self) -> Result<u64, CpuError>;
    /// # Errors
    fn read_r12(&mut self) -> Result<u64, CpuError>;

    /// Snapshot GPRs + XMM + RIP + RFLAGS for guest thread switch.
    ///
    /// Default: empty context (backends that own a [`RegFile`] override).
    fn snapshot_thread_context(&mut self) -> ThreadContext {
        ThreadContext::new()
    }

    /// Restore a prior [`Self::snapshot_thread_context`].
    fn restore_thread_context(&mut self, ctx: &ThreadContext) {
        let _ = ctx;
    }

    /// Flush per-thread caches (translation TLB / shadow) after a context switch.
    ///
    /// No-op for pure interpreter backends.
    fn on_thread_switch(&mut self) {}

    /// Give back a scarce per-thread hardware context while this guest thread
    /// blocks in a host wait, when other threads need one: the `vm` backend's
    /// Hypervisor.framework vCPU. `true` when it was given back, and the
    /// caller must then call [`Self::reclaim_hw_context`] on this same host
    /// thread before touching any register. No-op for backends without one.
    fn release_hw_context_if_scarce(&mut self) -> bool {
        false
    }

    /// Take back what [`Self::release_hw_context_if_scarce`] gave, waiting up
    /// to `wait`; `Ok(false)` when none was free yet (call again).
    ///
    /// # Errors
    /// The backend could not restore the thread's state.
    fn reclaim_hw_context(&mut self, wait: std::time::Duration) -> Result<bool, CpuError> {
        let _ = wait;
        Ok(true)
    }

    /// Bind this engine to a guest thread's TEB page (the x64 GS segment base).
    ///
    /// WIE is 1:1 — each engine is owned by exactly one guest thread — so the
    /// value must point at THAT thread's TEB page: every GS-relative guest
    /// access (`gs:[0x68]` last-error, `gs:[0x30]` TEB.Self, …) resolves to
    /// the bound page. The primary thread keeps the fixed [`GS_BASE`] default;
    /// workers are rebound to their [`PerThreadTeb`] before guest execution.
    ///
    /// Default: ignore (engines that never switch threads keep [`GS_BASE`]).
    fn set_gs_base(&mut self, base: u64) {
        let _ = base;
    }

    /// The GS segment base currently bound to this engine.
    fn gs_base(&self) -> u64 {
        GS_BASE
    }
}

impl CpuEngine for Box<dyn CpuEngine> {
    fn mem_map(&mut self, address: u64, size: usize, perms: RwxPerms) -> Result<(), CpuError> {
        (**self).mem_map(address, size, perms)
    }
    fn mem_write(&mut self, address: u64, bytes: &[u8]) -> Result<(), CpuError> {
        (**self).mem_write(address, bytes)
    }
    fn mem_read(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), CpuError> {
        (**self).mem_read(address, bytes)
    }
    fn host_span(&mut self, address: u64, len: usize, write: bool) -> Option<*mut u8> {
        (**self).host_span(address, len, write)
    }
    fn host_slice(&self, address: u64, len: usize) -> Option<&[u8]> {
        (**self).host_slice(address, len)
    }
    fn host_slice_mut(&self, address: u64, len: usize) -> Option<&mut [u8]> {
        (**self).host_slice_mut(address, len)
    }
    fn mem_atomic_swap_u32(&mut self, address: u64, value: u32) -> Result<u32, CpuError> {
        (**self).mem_atomic_swap_u32(address, value)
    }
    fn mem_atomic_cas_u64(
        &mut self,
        address: u64,
        expected: u64,
        new: u64,
    ) -> Result<(bool, u64), CpuError> {
        (**self).mem_atomic_cas_u64(address, expected, new)
    }
    fn mem_atomic_cas_u128(
        &mut self,
        address: u64,
        expected: u128,
        new: u128,
    ) -> Result<(bool, u128), CpuError> {
        (**self).mem_atomic_cas_u128(address, expected, new)
    }
    fn mem_atomic_i32(
        &mut self,
        address: u64,
        op: &mut dyn FnMut(&std::sync::atomic::AtomicI32) -> i32,
    ) -> Result<i32, CpuError> {
        (**self).mem_atomic_i32(address, op)
    }
    fn mem_atomic_i64(
        &mut self,
        address: u64,
        op: &mut dyn FnMut(&std::sync::atomic::AtomicI64) -> i64,
    ) -> Result<i64, CpuError> {
        (**self).mem_atomic_i64(address, op)
    }
    fn mem_copy(&mut self, dst: u64, src: u64, len: usize) -> bool {
        (**self).mem_copy(dst, src, len)
    }
    fn mem_fill(&mut self, address: u64, byte: u8, len: usize) -> bool {
        (**self).mem_fill(address, byte, len)
    }
    fn mem_discard(&mut self, address: u64, len: usize) -> bool {
        (**self).mem_discard(address, len)
    }
    fn mem_reclaim_host_maps(&mut self) -> usize {
        (**self).mem_reclaim_host_maps()
    }
    fn mem_generation(&self) -> u64 {
        (**self).mem_generation()
    }
    fn virtual_alloc(
        &mut self,
        addr: u64,
        size: usize,
        alloc_type: u32,
        protect: u32,
    ) -> Result<u64, CpuError> {
        (**self).virtual_alloc(addr, size, alloc_type, protect)
    }
    fn virtual_alloc_with_requirements(
        &mut self,
        addr: u64,
        size: usize,
        alloc_type: u32,
        protect: u32,
        lowest: u64,
        highest: u64,
        alignment: u64,
    ) -> Result<u64, CpuError> {
        (**self).virtual_alloc_with_requirements(
            addr, size, alloc_type, protect, lowest, highest, alignment,
        )
    }
    fn virtual_free(&mut self, addr: u64, size: usize, free_type: u32) -> Result<(), CpuError> {
        (**self).virtual_free(addr, size, free_type)
    }
    fn virtual_protect(
        &mut self,
        addr: u64,
        size: usize,
        new_protect: u32,
    ) -> Result<u32, CpuError> {
        (**self).virtual_protect(addr, size, new_protect)
    }
    fn virtual_query(&self, addr: u64) -> MemoryBasicInformation {
        (**self).virtual_query(addr)
    }
    fn map_shared(
        &mut self,
        at: u64,
        pages: &Arc<SharedPages>,
        offset: u64,
        len: usize,
        protect: u32,
    ) -> Result<u64, CpuError> {
        (**self).map_shared(at, pages, offset, len, protect)
    }
    fn flush_process_write_buffers(&mut self) {
        (**self).flush_process_write_buffers();
    }

    fn flush_instruction_cache(&mut self, addr: u64, size: usize) -> Result<(), CpuError> {
        (**self).flush_instruction_cache(addr, size)
    }
    fn mem_map_image(
        &mut self,
        address: u64,
        size: usize,
        perms: RwxPerms,
    ) -> Result<(), CpuError> {
        (**self).mem_map_image(address, size, perms)
    }
    fn mem_map_image_file(
        &mut self,
        address: u64,
        size: usize,
        perms: RwxPerms,
        file: &std::fs::File,
    ) -> Result<bool, CpuError> {
        (**self).mem_map_image_file(address, size, perms, file)
    }
    fn install_runtime_hooks(
        &mut self,
        hook_begin: u64,
        hook_end: u64,
        stop_bitmap: std::sync::Arc<[u8]>,
    ) -> Result<(), CpuError> {
        (**self).install_runtime_hooks(hook_begin, hook_end, stop_bitmap)
    }
    fn install_stop_signal(&mut self, stop_signal: StopSignal) {
        (**self).install_stop_signal(stop_signal);
    }
    fn cpu_stats(&self) -> Option<CpuStats> {
        (**self).cpu_stats()
    }
    fn mem_backend_name(&self) -> &'static str {
        (**self).mem_backend_name()
    }
    fn register_region(&mut self, region: mem::GuestRegion) {
        (**self).register_region(region);
    }
    fn find_region(&self, va: u64) -> Option<mem::GuestRegion> {
        (**self).find_region(va)
    }
    fn run_until_stop(
        &mut self,
        begin: u64,
        until: u64,
        timeout: u64,
        count: usize,
        hook_begin: u64,
        hook_end: u64,
    ) -> Result<RunUntilHook, CpuError> {
        (**self).run_until_stop(begin, until, timeout, count, hook_begin, hook_end)
    }
    fn return_from_win64_api(&mut self, rax: u64) -> Result<u64, CpuError> {
        (**self).return_from_win64_api(rax)
    }
    fn parked_rip(&mut self) -> Option<u64> {
        (**self).parked_rip()
    }
    fn read_rip(&mut self) -> Result<u64, CpuError> {
        (**self).read_rip()
    }
    fn write_rip(&mut self, value: u64) -> Result<(), CpuError> {
        (**self).write_rip(value)
    }
    fn read_rsp(&mut self) -> Result<u64, CpuError> {
        (**self).read_rsp()
    }
    fn write_rsp(&mut self, value: u64) -> Result<(), CpuError> {
        (**self).write_rsp(value)
    }
    fn read_rax(&mut self) -> Result<u64, CpuError> {
        (**self).read_rax()
    }
    fn write_rax(&mut self, value: u64) -> Result<(), CpuError> {
        (**self).write_rax(value)
    }
    fn read_rcx(&mut self) -> Result<u64, CpuError> {
        (**self).read_rcx()
    }
    fn write_rcx(&mut self, value: u64) -> Result<(), CpuError> {
        (**self).write_rcx(value)
    }
    fn read_rdx(&mut self) -> Result<u64, CpuError> {
        (**self).read_rdx()
    }
    fn write_rdx(&mut self, value: u64) -> Result<(), CpuError> {
        (**self).write_rdx(value)
    }
    fn read_r8(&mut self) -> Result<u64, CpuError> {
        (**self).read_r8()
    }
    fn write_r8(&mut self, value: u64) -> Result<(), CpuError> {
        (**self).write_r8(value)
    }
    fn read_r9(&mut self) -> Result<u64, CpuError> {
        (**self).read_r9()
    }
    fn write_r9(&mut self, value: u64) -> Result<(), CpuError> {
        (**self).write_r9(value)
    }
    fn read_rbx(&mut self) -> Result<u64, CpuError> {
        (**self).read_rbx()
    }
    fn read_r12(&mut self) -> Result<u64, CpuError> {
        (**self).read_r12()
    }
    fn snapshot_thread_context(&mut self) -> ThreadContext {
        (**self).snapshot_thread_context()
    }
    fn restore_thread_context(&mut self, ctx: &ThreadContext) {
        (**self).restore_thread_context(ctx);
    }
    fn on_thread_switch(&mut self) {
        (**self).on_thread_switch();
    }
    fn release_hw_context_if_scarce(&mut self) -> bool {
        (**self).release_hw_context_if_scarce()
    }
    fn reclaim_hw_context(&mut self, wait: std::time::Duration) -> Result<bool, CpuError> {
        (**self).reclaim_hw_context(wait)
    }
    fn set_gs_base(&mut self, base: u64) {
        (**self).set_gs_base(base);
    }
    fn gs_base(&self) -> u64 {
        (**self).gs_base()
    }
}

/// Backend used when `WIE_CPU` is unset or unrecognised.
const DEFAULT_BACKEND: &str = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    "vm"
} else {
    "iced"
};

/// Set once a default VM failed to open, so reports name the backend in use.
static VM_UNAVAILABLE: AtomicBool = AtomicBool::new(false);

/// Backend name (env `WIE_CPU`).
///
/// - `vm` — translated code inside a Hypervisor.framework VM (**default** on
///   Apple silicon; [`open_cpu`] falls back to `iced` if the VM cannot open)
/// - `iced` — iced-x86 interpreter (**default** everywhere else, and the
///   fallback when the VM cannot open)
///
/// `WIE_CPU=jit` no longer names a backend; it selects `iced`, so a stale
/// setting keeps a script off the hypervisor instead of silently enabling it.
#[must_use]
pub fn active_backend_name() -> &'static str {
    match std::env::var("WIE_CPU") {
        Ok(v) if v.eq_ignore_ascii_case("iced") => "iced",
        Ok(v) if v.eq_ignore_ascii_case("jit") => "iced",
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        Ok(v) if v.eq_ignore_ascii_case("vm") => "vm",
        _ if VM_UNAVAILABLE.load(Ordering::Relaxed) => "iced",
        _ => DEFAULT_BACKEND,
    }
}

/// Bundled CPU backend: engine + the guest memory a per-thread worker reuses.
pub enum CpuBackend {
    /// iced-x86 interpreter: standalone engine + shared guest memory.
    Iced {
        engine: Box<dyn CpuEngine>,
        guest_mem: Arc<RwLock<GuestMemory>>,
    },
    /// Translated code inside a Hypervisor.framework VM (Apple silicon
    /// only), with the same shared guest memory the interpreter sees.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    Vm {
        engine: Box<dyn CpuEngine>,
        guest_mem: Arc<RwLock<GuestMemory>>,
        /// The machine this vCPU belongs to: a guest thread joins it with a
        /// vCPU of its own rather than falling back to the interpreter.
        shared: Arc<vm::VmShared>,
    },
}

impl CpuBackend {
    /// The backend's name, for the log line and the report: `vm` for translated
    /// code in a Hypervisor.framework VM, `iced` for the interpreter.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Iced { .. } => "iced",
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            Self::Vm { .. } => "vm",
        }
    }

    pub fn engine(&self) -> &dyn CpuEngine {
        match self {
            Self::Iced { engine, .. } => &**engine,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            Self::Vm { engine, .. } => &**engine,
        }
    }
    pub fn engine_mut(&mut self) -> &mut dyn CpuEngine {
        match self {
            Self::Iced { engine, .. } => &mut **engine,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            Self::Vm { engine, .. } => &mut **engine,
        }
    }
    pub fn into_engine(self) -> Box<dyn CpuEngine> {
        match self {
            Self::Iced { engine, .. } => engine,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            Self::Vm { engine, .. } => engine,
        }
    }
}

/// Open the backend [`active_backend_name`] asks for.
///
/// A default VM that cannot open (no hypervisor entitlement, or no hypervisor,
/// as on a virtualised CI host) falls back to the iced interpreter. An explicit
/// `WIE_CPU=vm` fails instead, so a bisect never silently changes backend.
///
/// # Errors
/// Backend open failure.
pub fn open_cpu() -> Result<CpuBackend, CpuError> {
    let name = active_backend_name();
    tracing::debug!(backend = name, "opening WIE CPU backend");
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    if name == "vm" {
        match vm::VmCpu::open() {
            Ok(cpu) => {
                let guest_mem = Arc::clone(cpu.guest_mem_arc());
                let shared = cpu.shared_vm();
                return Ok(CpuBackend::Vm {
                    engine: Box::new(cpu),
                    guest_mem,
                    shared,
                });
            }
            Err(e) if std::env::var("WIE_CPU").is_ok_and(|v| v.eq_ignore_ascii_case("vm")) => {
                return Err(CpuError::Message(format!("WIE_CPU=vm: {e}")));
            }
            Err(e) => {
                // Only a VM that cannot exist *at all* is a fact about the
                // process. A guest child whose session could not attach (every
                // vCPU slot or guest-physical span in use) leaves a VM the
                // parent is still running on, and turning the report to `iced`
                // would misname the backend the parent actually uses.
                if !vm::machine_opened() {
                    VM_UNAVAILABLE.store(true, Ordering::Relaxed);
                    tracing::warn!(
                        error = %e,
                        "VM backend unavailable, using the iced interpreter"
                    );
                } else {
                    tracing::warn!(
                        error = %e,
                        "guest session could not join the shared VM, using the iced interpreter"
                    );
                }
            }
        }
    }
    let cpu = IcedCpu::open_x86_64();
    let guest_mem = Arc::clone(cpu.guest_mem_arc());
    Ok(CpuBackend::Iced {
        engine: Box::new(cpu),
        guest_mem,
    })
}

/// Process CPU times for `RUSAGE_SELF` in microseconds `(user, sys)`.
///
/// Used by CLI wall/CPU reports.
#[must_use]
#[cfg(unix)]
pub fn process_cpu_times_us() -> (u64, u64) {
    // SAFETY: getrusage(RUSAGE_SELF) with a valid rusage pointer is well-defined.
    #[expect(unsafe_code)]
    unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_SELF, &raw mut usage) != 0 {
            return (0, 0);
        }
        let user = timeval_to_us(usage.ru_utime);
        let sys = timeval_to_us(usage.ru_stime);
        (user, sys)
    }
}

#[cfg(not(unix))]
#[must_use]
pub fn process_cpu_times_us() -> (u64, u64) {
    (0, 0)
}

#[cfg(unix)]
fn timeval_to_us(tv: libc::timeval) -> u64 {
    let sec = u64::try_from(tv.tv_sec.max(0)).unwrap_or(0);
    let usec = u64::try_from(tv.tv_usec.max(0)).unwrap_or(0);
    sec.saturating_mul(1_000_000).saturating_add(usec)
}
