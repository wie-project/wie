//! A [`CpuEngine`] whose guest code runs translated inside the VM.
//!
//! Guest memory is [`GuestMemory`], the same object the iced interpreter uses:
//! [`Mirror`] projects it into the VM's stage 1, so a translated block and an
//! interpreted instruction see the same bytes. That is what makes the fallback
//! in [`VmCpu::run_until_stop`] possible — an instruction the translator does
//! not implement is executed by iced as a single step and the run continues.
//!
//! # Registers
//!
//! The vCPU holds the guest register file: `x0`..`x15` are `rax`..`r15`,
//! NZCV is `CF`/`ZF`/`SF`/`OF`, and `v0`..`v15` are `xmm0`..`xmm15`. The x86
//! `rip` is not in a register — the translator only materialises guest
//! addresses at exits — so it lives here, in [`VmCpu::rip`].
//!
//! # Not finished
//!
//! `PF` and `AF` are not maintained (the translator computes them on demand
//! and the fallback is per-instruction), and self-modifying code is caught
//! only by `FlushInstructionCache` — the 16 MiB code cache stops the run when
//! it fills, rather than evicting.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use ahash::AHashMap;

use crate::a64::{
    EXIT_DIVIDE, EXIT_INVALID_ACCESS, EXIT_LOOKUP, EXIT_UNSUPPORTED, Unit, decode_divide,
    decode_invalid_access, table_slot, translate_from,
};
use crate::exec::HookWindow;
use crate::iced_cpu::IcedCpu;
use crate::mem::{GuestMemory, GuestRegion, MemoryBasicInformation};
use crate::{
    CodeHookOutcome, CpuEngine, CpuError, InvalidMemoryAccess, JitStats, RunUntilHook, RwxPerms,
    ThreadContext, VmStats, exception_code,
};

use iced_x86::{Decoder, DecoderOptions, FlowControl, Mnemonic, OpKind, Register};

use super::hv::{CodeDrop, Exit, Vm, VmShared};

/// How far from the page of a miss one unit reaches. A branch beyond this
/// window is looked up when taken.
const CODE_WINDOW: u64 = 1 << 20;
/// Units are bounded by the translator, not by this; the cap only stops a
/// pathological run from filling the cache without an exit.
const UNIT_BUDGET: usize = 100_000_000;
/// Words in one cache segment, at most: the cache is recycled this much at a
/// time, so the cost of an overflow is one segment's translations, not all of
/// them. 64 KiB of translated code is far more than the code any hot loop of a
/// guest needs live at once.
const SEGMENT_WORDS: usize = 1 << 14;

pub struct VmCpu {
    pub(crate) vm: Vm,
    mem: Arc<RwLock<GuestMemory>>,
    /// The interpreter, on the same memory — the fallback for instructions the
    /// translator refuses, and the oracle for everything else.
    iced: IcedCpu,
    /// Guest address → `(first word of its translation, instructions)`.
    translated: AHashMap<u64, (usize, usize)>,
    /// Per-segment `(cache word, guest address)` sorted by word: the way back
    /// from a faulting host instruction to the guest one, without BTree node
    /// allocations.
    origins: Vec<Vec<(usize, u64)>>,
    /// Guest addresses of earlier units that a later unit compiled a direct
    /// branch into (per segment). If `drop_range` overlaps any of these, a
    /// surviving unit holds a stale direct branch and we fall back to `evict`.
    cross_targets: Vec<Vec<u64>>,
    /// Waiting direct-branch lookup stubs keyed by target guest address:
    /// `target_ip -> [(stub_abs_word, caller_seg), ...]`. Back-patched to
    /// `b target_word` as soon as `target_ip` is translated.
    patch_sites: AHashMap<u64, smallvec::SmallVec<[(usize, usize); 4]>>,
    /// Next free word. Segments are laid out back to back, so this is also
    /// `segment * segment_words + offset within the segment`.
    pub(crate) words: usize,
    /// Words in one cache segment, and the guest addresses placed in each.
    ///
    /// A full cache recycles a segment at a time instead of dropping every
    /// translation: a guest whose working set is most of the cache keeps the
    /// rest of it, where the old flush lost all of it and re-translated the lot
    /// on the next instruction. `WIE_VM_SEGMENTS` sets the count, and `1` gives
    /// back the old flush-everything behaviour for an A/B.
    segment_words: usize,
    segment: Vec<Vec<u64>>,
    /// How many words of translated code the cache holds. `WIE_VM_CACHE_WORDS`
    /// shrinks it, which is how the eviction path is exercised without a guest
    /// big enough to fill 16 MiB.
    limit: usize,
    /// Times the whole cache was dropped, for `WIE_VM_STATS`.
    pub(crate) evictions: u64,
    rip: u64,
    hooks: Option<HookWindow>,
    /// Units translated, for the harness and for cost accounting.
    pub units: u64,
    /// Fallback mnemonics, when `WIE_VM_STATS` is set: the coverage work queue
    /// ordered by what guests actually execute.
    pub(crate) unsupported: HashMap<String, u64>,
    /// `PF`/`AF` as the translator carries them, kept across a fallback step so
    /// `restore_thread_context` can hand back what `snapshot_thread_context`
    /// took out: `ThreadContext` has room for `rflags` only.
    shadow: u64,
    /// Entries from the runtime, and host time translating and syncing stage 1,
    /// for `WIE_VM_STATS`.
    pub(crate) entries: u64,
    pub(crate) translate_ns: u64,
    pub(crate) sync_ns: u64,
    pub(crate) syncs: u64,
    pub(crate) steps: u64,
    pub(crate) faults: u64,
    /// Faults into a shadow-stack guard page: the unmatched-`ret` storm, which
    /// the `faults` counter never saw (it only counts demand faults).
    pub(crate) guard_faults: u64,
    /// Faults from a `ret` through a forged shadow pair, recovered by
    /// [`VmCpu::wild_return`].
    pub(crate) wild_returns: u64,
    /// Locked read-modify-writes run on the host for a misaligned operand
    /// ([`VmCpu::locked_rmw`]), which the `steps` counter therefore never sees.
    pub(crate) rmw_emulated: u64,
    /// Guest instructions this engine retired, estimated: the entered unit's
    /// whole instruction count at every unit entry, plus one per fallback
    /// step. A unit that exits early (on a call or a fault inside it) is
    /// overcounted, so this is an upper bound — what the printout says.
    pub(crate) instructions: u64,
    /// [`Vm::code_generation`] as of this engine's last look: a differing value
    /// means a peer thread dropped translations this engine still holds.
    code_seen: u64,
    /// A guest run a slice deadline cut mid-unit: the guest `rip` the leg was
    /// entered at, and the `(pc, pstate)` the vCPU was parked at. The next leg
    /// of the *same* guest address resumes at that host word — inside the unit,
    /// past everything it had already executed; anything else drops it.
    slice: Option<(u64, u64, u64)>,
    /// The previous leg ended on a slice deadline, so `slice` is the guest's
    /// own control flow and resuming it is correct. Any other leg end means the
    /// pump has taken over (dispatched a handler, handled a fault) and may be
    /// re-entering at an address it expects to *re-execute*; the parked host
    /// word is then stale and must be dropped, or the resume would skip the
    /// instruction the pump meant to run again.
    slice_live: bool,
    /// True when the shadow return stack may hold stale frames (after a host
    /// API stop, fault, or context restore) and needs a reset before the next
    /// non-resumed leg.
    shadow_dirty: bool,
    /// Upper 128 bits of YMM0..YMM15 (AVX/AVX2), synced across `iced_step` and thread switches.
    ymm_hi: [u128; 16],
    /// Slice deadlines that ran out mid-run, for `WIE_VM_STATS`.
    pub(crate) slices: u64,
    /// Why each guest run ended, for `WIE_VM_STATS`: translated code or the
    /// host boundary.
    pub(crate) legs: crate::vm::Legs,
    /// The addresses the hook stops land on — the API mix, by stop count.
    pub(crate) hot_stops: Option<crate::vm::HotUnits>,
    /// Which guest addresses the unit entries land on, for `WIE_VM_STATS`; the
    /// only profiler for code inside the hypervisor. `None` unless the switch
    /// is set.
    pub(crate) hot: Option<crate::vm::HotUnits>,
}

/// Host register the translator keeps `PF`/`AF` in (`translate::FLAGS`).
const SHADOW_FLAGS: u32 = 20;
/// Host register holding the guest's segment base (`translate::SEG`).
const SEGMENT_BASE: u32 = 22;

/// Words of translated code the cache holds: the real limit unless
/// `WIE_VM_CACHE_WORDS` says otherwise.
fn cache_limit(vm: &Vm) -> usize {
    std::env::var("WIE_VM_CACHE_WORDS")
        .ok()
        .and_then(|words| words.parse::<usize>().ok())
        .unwrap_or_else(|| vm.code_capacity())
}

/// How many segments the cache is split into: `WIE_VM_SEGMENTS` if set, else
/// enough that each holds at most [`SEGMENT_WORDS`].
fn segment_count(limit: usize) -> usize {
    std::env::var("WIE_VM_SEGMENTS")
        .ok()
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or_else(|| limit.div_ceil(SEGMENT_WORDS))
        .clamp(1, 64)
}

/// `WIE_VM_WATCH=<0..15>` appends one guest register to every trace line.
fn watch() -> Option<u32> {
    static REG: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    *REG.get_or_init(|| {
        std::env::var("WIE_VM_WATCH")
            .ok()
            .and_then(|n| n.parse::<u32>().ok())
            .filter(|n| *n < 16)
    })
}

/// `WIE_VM_STATS=1` tallies the mnemonics the fallback had to run.
pub(crate) fn stats() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("WIE_VM_STATS").is_some())
}

/// `WIE_VM_REGS=1` dumps `R <rip> <16 GPRs>` at every unit entry, in the form
/// the iced engine's `WIE_ICED_REGS` dumps at every step: diffing the two
/// streams finds the first unit whose entry state the two engines disagree on,
/// which names the instruction that was translated wrong.
fn regs_dump() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("WIE_VM_REGS").is_some())
}

/// `WIE_VM_WATCH_MEM=<hex>` appends the 8 bytes at that guest address to every
/// trace line: a value that turns wrong shows up as the unit that wrote it.
fn watch_mem() -> Option<u64> {
    static AT: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *AT.get_or_init(|| {
        std::env::var("WIE_VM_WATCH_MEM")
            .ok()
            .and_then(|a| u64::from_str_radix(a.trim().trim_start_matches("0x"), 16).ok())
    })
}

/// `WIE_VM_TRACE=1` prints every unit entry, every exit with its reason and the
/// guest registers the reason depends on, and the state at a shadow-stack
/// guard. It is the only way to see inside translated code, so it stays.
fn trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("WIE_VM_TRACE").is_some())
}

/// The slice deadline, in ms: how long one guest run may go without an exit
/// before its vCPU's virtual timer cuts it ([`Vm::arm_slice`]).
///
/// A loop with no exit defeats the pump's instruction budget, SIGINT and
/// profilers alike, because all three only run between exits.
///
/// **10 ms, not 50.** The pump refreshes the in-guest clock table on every
/// leg (`prepare_quantum`), so a guest that waits on that clock — DOOM Retro's
/// frame limiter — cannot advance until the leg ends: at 50 ms it overslept by
/// up to 50 ms a frame and held 6.5 fps, and at 10 ms the same run holds 15–16.
/// The cost is a pump visit every 10 ms, ~2 µs each. `WIE_VM_PREEMPT=0`
/// restores run-to-completion; any other integer is the slice in ms.
fn preemption_slice() -> Option<u64> {
    static SLICE: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *SLICE.get_or_init(|| match std::env::var("WIE_VM_PREEMPT") {
        Err(_) => Some(10),
        Ok(value) => value.parse::<u64>().ok().filter(|&ms| ms > 0),
    })
}

/// An engine that could not arm its first slice runs without preemption rather
/// than re-asking on every leg.
static SLICE_UNSUPPORTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn lock_rd(mem: &RwLock<GuestMemory>) -> std::sync::RwLockReadGuard<'_, GuestMemory> {
    crate::lock::read_unpoisoned(mem)
}

fn lock_wr(mem: &RwLock<GuestMemory>) -> std::sync::RwLockWriteGuard<'_, GuestMemory> {
    crate::lock::write_unpoisoned(mem)
}

/// Drop every translation whose guest address is in `[start, end)` and return
/// those addresses, so the caller can clear their lookup slots.
///
/// The words the translations occupy stay in the cache (they are named by
/// `origins` and by the shadow stack, and the code cache only ever grows until
/// it is recycled); a range drop only takes the route back to them away, and
/// the next lookup re-reads the guest's bytes and translates again.
fn drop_translations(
    translated: &mut AHashMap<u64, (usize, usize)>,
    origins: &mut [Vec<(usize, u64)>],
    segment: &mut [Vec<u64>],
    start: u64,
    end: u64,
) -> Vec<u64> {
    let dropped: Vec<u64> = translated
        .keys()
        .copied()
        .filter(|ip| (start..end).contains(ip))
        .collect();
    for &ip in &dropped {
        translated.remove(&ip);
    }
    // An instruction that emits no words leaves its address on the word the
    // next one owns, so only origins whose owning address is in `[start, end)`
    // are dropped.
    for list in origins.iter_mut() {
        list.retain(|&(_, ip)| !(start..end).contains(&ip));
    }
    // A segment's list is what `recycle` walks: an address left in it would drop
    // the live translation of the next incarnation of that address.
    for list in segment.iter_mut() {
        list.retain(|ip| !(start..end).contains(ip));
    }
    dropped
}

/// The page span a `MEM_DECOMMIT` gives back: whole pages, from the page the
/// range starts in to the page it ends in. `None` when it names nothing —
/// `VirtualFree` rejects a zero-size decommit, and there is no range to drop.
fn decommit_span(addr: u64, size: usize) -> Option<(u64, u64)> {
    if size == 0 {
        return None;
    }
    let page = crate::mem::PAGE_SIZE;
    let base = addr & !(page - 1);
    let end = addr.saturating_add(u64::try_from(size).unwrap_or(u64::MAX));
    Some((base, crate::mem::align_up(end, page).saturating_sub(base)))
}

/// Whether a `VirtualProtect` to `protect` takes execute away from the range,
/// which is what makes its translations stale.
///
/// A protect that *keeps* execute cannot have changed the bytes — a guest that
/// writes them and does not flush is a guest bug, and `FlushInstructionCache`
/// is the call that says so. An unparseable value is treated as non-executable:
/// the JIT's `allows_execute(u32)` answered `false` for everything outside the
/// supported set, and that is the behaviour being mirrored.
fn loses_execute(protect: u32) -> bool {
    crate::mem::protect::PageProtect::from_win32(protect).is_none_or(|p| !p.allows_execute())
}

impl VmCpu {
    /// Write `PF`/`AF` into the shadow flags from the record translated code
    /// keeps ([`crate::a64::materialise_flags`]).
    ///
    /// The translator no longer materialises those two bits where it writes the
    /// flags: it leaves the result and `dst ^ src` in two registers, and the
    /// host turns them into `FLAGS` bits whenever the guest stops — here, and
    /// only here, so a loop pays nothing for them. Safe at every stop because
    /// the analysis keeps the record current at each one (a memory operand, a
    /// divide and a refused instruction all count as readers).
    fn settle_flags(&mut self) {
        let (Ok(pres), Ok(ptmp), Ok(flags)) = (
            self.vm.gpr(crate::a64::PRES),
            self.vm.gpr(crate::a64::PTMP),
            self.vm.gpr(SHADOW_FLAGS),
        ) else {
            return;
        };
        let settled = crate::a64::materialise_flags(flags, pres, ptmp);
        if settled != flags {
            self.vm.set_gpr(SHADOW_FLAGS, settled).ok();
        }
        self.shadow = settled;
    }

    /// Open the VM backend. Requires the `com.apple.security.hypervisor`
    /// entitlement, and one VM per process.
    ///
    /// # Errors
    /// Hypervisor.framework refused the VM (almost always the entitlement).
    pub fn open() -> Result<Self, String> {
        let vm = Vm::new()?;
        let iced = IcedCpu::open_x86_64();
        let mem = Arc::clone(iced.guest_mem_arc());
        Self::with_vm(vm, mem)
    }

    /// Join the machine `shared` belongs to, on the calling thread, over the
    /// guest memory the process already has.
    ///
    /// This is what a guest thread runs on: the memory, the page tables and the
    /// per-slot regions are the machine's, and the code cache slot, the
    /// translation map, the shadow stack and the fallback interpreter are this
    /// engine's. A second vCPU on the *same* thread is refused by
    /// Hypervisor.framework (`HV_BUSY`), so this is only for a new thread.
    ///
    /// # Errors
    /// No free slot, or this thread already has a vCPU.
    pub fn attach(shared: Arc<VmShared>, mem: Arc<RwLock<GuestMemory>>) -> Result<Self, String> {
        let vm = Vm::attach(&shared)?;
        if stats() {
            eprintln!("[vm] guest thread on vCPU slot {}", vm.slot());
        }
        Self::with_vm(vm, mem)
    }

    /// The machine handle a worker thread needs to [`Self::attach`].
    #[must_use]
    pub fn shared_vm(&self) -> Arc<VmShared> {
        self.vm.shared_arc()
    }

    fn with_vm(vm: Vm, mem: Arc<RwLock<GuestMemory>>) -> Result<Self, String> {
        vm.set_gpr(SEGMENT_BASE, crate::GS_BASE)?;
        let limit = cache_limit(&vm);
        let segments = segment_count(limit);
        let code_seen = vm.code_generation();
        Ok(Self {
            vm,
            iced: IcedCpu::new_standalone_with_mem(Arc::clone(&mem)),
            mem,
            translated: AHashMap::new(),
            origins: vec![Vec::new(); segments],
            cross_targets: vec![Vec::new(); segments],
            patch_sites: AHashMap::new(),
            words: 0,
            segment_words: (limit / segments).max(1),
            segment: vec![Vec::new(); segments],
            limit,
            evictions: 0,
            rip: 0,
            hooks: None,
            units: 0,
            unsupported: HashMap::new(),
            shadow: 0,
            entries: 0,
            translate_ns: 0,
            sync_ns: 0,
            syncs: 0,
            steps: 0,
            faults: 0,
            guard_faults: 0,
            wild_returns: 0,
            rmw_emulated: 0,
            instructions: 0,
            code_seen,
            slice: None,
            slice_live: false,
            shadow_dirty: false,
            ymm_hi: [0; 16],
            slices: 0,
            legs: crate::vm::Legs::new(),
            hot_stops: stats().then(|| crate::vm::HotUnits::new("stops")),
            hot: stats().then(|| crate::vm::HotUnits::new("units")),
        })
    }

    /// Borrow the shared guest memory handle.
    #[must_use]
    pub fn guest_mem_arc(&self) -> &Arc<RwLock<GuestMemory>> {
        &self.mem
    }

    fn error(source: &str, e: impl std::fmt::Display) -> CpuError {
        CpuError::Message(format!("vm: {source}: {e}"))
    }

    /// Bring stage 1 for `[va, va+len)` in line with `GuestMemory`. Called
    /// from every operation that changes the page map or its rights.
    fn sync(&mut self, va: u64, len: u64) -> Result<(), CpuError> {
        let begun = std::time::Instant::now();
        let out = self.sync_pages(va, len);
        self.syncs += 1;
        self.sync_ns += u64::try_from(begun.elapsed().as_nanos()).unwrap_or(0);
        out
    }

    fn sync_pages(&mut self, va: u64, len: u64) -> Result<(), CpuError> {
        let mem = Arc::clone(&self.mem);
        let guest = lock_rd(&mem);
        // The mirror belongs to the machine, not to this vCPU: a second engine
        // syncing the same tables against its own idea of them would skip the
        // updates the other made. `shared` is a local clone, so the guard does
        // not borrow `self.vm`, which `sync` needs mutably.
        let shared = self.vm.shared_arc();
        let mut mirror = shared.mirror();
        mirror
            .refresh(&mut self.vm, &guest, va, len)
            .map_err(|e| Self::error("stage 1", e))
    }

    fn sync_usize(&mut self, va: u64, len: usize) -> Result<(), CpuError> {
        self.sync(va, u64::try_from(len).unwrap_or(u64::MAX))
    }

    /// The guest instruction whose translation holds the host address `pc`.
    fn origin(&self, pc: u64) -> Option<u64> {
        let word = usize::try_from(pc.checked_sub(self.vm.code_address(0))? / 4).ok()?;
        let seg = self.origins.get(word / self.segment_words)?;
        let pos = seg.partition_point(|&(w, _)| w <= word);
        pos.checked_sub(1).map(|i| seg[i].1)
    }

    /// A guest access that stage 1 refused for good, reported as iced reports
    /// it: `rip` at the instruction, the size of its operand.
    fn access_violation(&mut self, syndrome: u64, pc: u64, far: u64) -> RunUntilHook {
        // What the host reads next is the guest's state at the fault.
        self.vm.restore_fault_flags().ok();
        let fetch = matches!(syndrome >> 26, 0x20 | 0x21);
        let mut size = access_size(syndrome);
        if let Some(guest) = self.origin(pc) {
            self.rip = guest;
            let mut bytes = [0_u8; 15];
            if lock_rd(&self.mem).read(guest, &mut bytes).is_ok() {
                size = operand_size(&bytes, guest).unwrap_or(size);
            }
        }
        RunUntilHook {
            code: CodeHookOutcome::default(),
            invalid_memory: InvalidMemoryAccess {
                hit: true,
                exception_code: exception_code::ACCESS_VIOLATION,
                // `exec::AccessType`: 0 read, 1 write, 16 fetch.
                access_type: if fetch { 16 } else { access_type(syndrome) },
                address: far,
                size,
                value: 0,
            },
        }
    }

    /// Map the page a data abort names, if the guest may make the access.
    fn fault_in(&mut self, syndrome: u64, far: u64) -> Result<bool, CpuError> {
        // `EC` 0x24/0x25 is a data abort; of the status codes only translation
        // (0b0001xx) and permission (0b0011xx) faults are stage 1's to answer.
        if !matches!(syndrome >> 26, 0x24 | 0x25) || !matches!(syndrome & 0x3c, 0x04 | 0x0c) {
            return Ok(false);
        }
        let mem = Arc::clone(&self.mem);
        let guest = lock_rd(&mem);
        let shared = self.vm.shared_arc();
        let mut mirror = shared.mirror();
        mirror
            .fault_in(&mut self.vm, &guest, far, access_type(syndrome) == 1)
            .map_err(|e| Self::error("stage 1", e))
    }

    /// Whether `guest` may be executed.
    ///
    /// When not, the fetch failed. iced reports a failed fetch as an
    /// `InvalidMemoryAccess`, never as an engine error, and the runtime leans
    /// on that — a worker thread that returns into the fake-API window (or to
    /// 0) exits through that path, so an `Err` here fails a run the
    /// interpreter finishes.
    fn executable(&self, guest: u64) -> bool {
        lock_rd(&self.mem)
            .fetch_into(guest, &mut [0_u8; 1])
            .is_ok_and(|got| got != 0)
    }

    /// A `ret` through a forged shadow pair that is worth recovering from: an
    /// instruction abort at the address the `ret` jumped to, with a readable
    /// guest code address still in `x17` (the pair's guest half).
    ///
    /// `ret` no longer range-checks `x30` — the upper half but the cache is
    /// `XN`, so a forged address faults — and this is how such a fault is told
    /// apart from a genuine guest access violation: a real one names the data
    /// (or code) address the guest asked for, not the value `x30` held.
    fn wild_return(&self, syndrome: u64, far: u64) -> bool {
        if !Vm::is_wild_return(syndrome, far, self.vm.gpr(30).unwrap_or(0)) {
            return false;
        }
        self.vm.gpr(17).is_ok_and(|guest| self.executable(guest))
    }

    /// A code fetch that found nothing to run, reported the way iced reports
    /// it: `InvalidMemory(Fetch)` at `rip`. What it *means* — a thread exit, a
    /// `#PF` the guest can catch — is the runtime's call, not the engine's.
    fn unreadable(rip: u64) -> RunUntilHook {
        RunUntilHook {
            code: CodeHookOutcome::default(),
            invalid_memory: InvalidMemoryAccess {
                hit: true,
                exception_code: exception_code::ACCESS_VIOLATION,
                // `exec::AccessType::Fetch`.
                access_type: 16,
                address: rip,
                size: 1,
                value: 0,
            },
        }
    }

    /// Translate the unit at `guest`, with the cache offsets the earlier
    /// translations already occupy.
    fn translate_unit(&self, guest: u64) -> Result<Unit, CpuError> {
        let known = &self.translated;
        let mem = lock_rd(&self.mem);
        let base = guest & !0xfff;
        // Cache one 4 KiB executable page at a time so `discover` does not pay
        // a `GuestMemory` permission check per instruction. Page-straddling
        // fetches (within 14 bytes of a page end) fall back to `fetch_into`.
        let page_cache: RefCell<(u64, [u8; 4096])> = RefCell::new((u64::MAX, [0_u8; 4096]));
        let fetch = |ip: u64, out: &mut [u8; 15]| {
            if ip.wrapping_sub(base) >= CODE_WINDOW {
                return 0;
            }
            let page = ip & !0xfff;
            let off = (ip & 0xfff) as usize;
            if off <= 4096 - 15 {
                let mut cache = page_cache.borrow_mut();
                if cache.0 == page {
                    out.copy_from_slice(&cache.1[off..off + 15]);
                    return 15;
                }
                if mem.fetch_exec_page(page, &mut cache.1) {
                    cache.0 = page;
                    out.copy_from_slice(&cache.1[off..off + 15]);
                    return 15;
                }
            }
            mem.fetch_into(ip, out).unwrap_or(0)
        };
        translate_from(
            &fetch,
            guest,
            self.words,
            self.vm.table(),
            // Units never migrate slots, so the per-slot stack top is safe to
            // bake into the `ret` sentinel test.
            self.vm.shadow_stack_range().1,
            &|ip| known.get(&ip).map(|&(word, _)| word),
        )
        .map_err(|e| CpuError::Message(format!("vm: translate: {e}")))
    }

    /// Drop every translation and rewind the cache.
    ///
    /// Only called from the host, with the guest stopped: on a lookup miss or a
    /// cache flush. Two things hold addresses that are about to be reused, so
    /// both are cleared as well — the inline lookup table, whose published
    /// slots would otherwise point a matching tag at a reused word, and the
    /// shadow return stack, whose pairs hold host addresses of translations
    /// that no longer exist.
    fn evict(&mut self) -> Result<(), CpuError> {
        if trace() {
            // A guest whose working set does not fit thrashes here, one
            // re-translation per unit, and this is the only sign of it.
            eprintln!(
                "[vm] evict {} words, {} units, {} evictions so far",
                self.words, self.units, self.evictions
            );
        }
        self.translated.clear();
        for list in &mut self.origins {
            list.clear();
        }
        for list in &mut self.cross_targets {
            list.clear();
        }
        self.patch_sites.clear();
        for segment in &mut self.segment {
            segment.clear();
        }
        self.words = 0;
        self.units = 0;
        self.evictions += 1;
        self.vm.reset_table();
        self.vm
            .reset_shadow_stack()
            .map_err(|e| CpuError::Message(format!("vm: reset shadow stack: {e}")))
    }

    /// Recycle the segment after the one being filled.
    ///
    /// Only called from the host, with the guest stopped. The reused words
    /// break the same two holders as [`Self::evict`] does, but only for what
    /// points into that segment: the lookup slots of the guest addresses it
    /// held, and the shadow return stack, whose pairs cannot be attributed to a
    /// segment and so are dropped whole. Everything translated into the other
    /// segments stays.
    fn recycle(&mut self) -> Result<(), CpuError> {
        let filling = (self.words / self.segment_words).min(self.segment.len() - 1);
        let next = (filling + 1) % self.segment.len();
        let recycled = std::mem::take(&mut self.segment[next]);
        if trace() {
            eprintln!(
                "[vm] recycle segment {next}: {} entries dropped, {} resident, {} so far",
                recycled.len(),
                self.translated.len(),
                self.evictions
            );
        }
        for ip in recycled {
            self.translated.remove(&ip);
            self.vm.set_table_slot(table_slot(ip), u64::MAX, 0);
        }
        // If any surviving segment holds a direct branch into a target we just
        // recycled, fall back to a full eviction so it cannot jump to reused words.
        let stale_cross = self
            .cross_targets
            .iter()
            .enumerate()
            .filter(|&(seg, _)| seg != next)
            .any(|(_, list)| list.iter().any(|ip| !self.translated.contains_key(ip)));
        if stale_cross {
            return self.evict();
        }
        self.words = next * self.segment_words;
        self.origins[next].clear();
        self.cross_targets[next].clear();
        self.patch_sites.retain(|_, list| {
            list.retain(|&mut (_, seg)| seg != next);
            !list.is_empty()
        });
        self.evictions += 1;
        self.vm
            .reset_shadow_stack()
            .map_err(|e| CpuError::Message(format!("vm: reset shadow stack: {e}")))
    }

    /// Words free in the segment being filled; zero once the cache is exactly
    /// full, where `words` is one past the last segment.
    fn segment_left(&self) -> usize {
        if self.words / self.segment_words >= self.segment.len() {
            0
        } else {
            self.segment_words - self.words % self.segment_words
        }
    }

    /// True when `unit` fits the free space left in the segment being filled.
    fn fits(&self, unit: &Unit) -> bool {
        unit.code.len() <= self.segment_left()
    }

    /// Drop the translations of guest addresses in `[addr, addr + len)`, so the
    /// next execution of them reads the bytes the guest now has.
    ///
    /// The words they occupy are *not* recycled: the cache is a bump allocator
    /// and only [`Self::evict`] rewinds it, which is what keeps the shadow
    /// return stack valid across this — its pairs name host addresses of live
    /// units. Dropping a range instead of everything is what makes a guest that
    /// patches one page pay for one page, and it is what `FlushInstructionCache`
    /// has always meant: `size == 0` is the whole-cache form, and everything
    /// else is a range.
    ///
    /// Only called from the host, with the guest stopped.
    fn drop_range(&mut self, addr: u64, len: u64) {
        if len == 0 {
            return;
        }
        let end = addr.saturating_add(len);
        let dropped = self.drop_guest_range(addr, end);
        if trace() {
            eprintln!(
                "[vm] drop {} translations in {addr:#x}..{end:#x}, {} resident",
                dropped.len(),
                self.translated.len()
            );
        }
        self.publish_invalidation(CodeDrop::Ranges(vec![(addr, end)]));
    }

    /// Take the translations of `[addr, end)` out of this engine's maps, and
    /// their published lookup slots with them.
    ///
    /// A published slot is how an indirect branch reaches a translation
    /// without this engine's map being consulted, so it goes with the map
    /// entry — the same reasoning as `recycle`, and `u64::MAX` is the empty
    /// tag `reset_table` writes.
    fn drop_guest_range(&mut self, addr: u64, end: u64) -> Vec<u64> {
        // If any surviving unit compiled a direct `b`/`bl` into `[addr, end)`,
        // dropping only the target's map entry would leave that caller jumping
        // to stale code; evict the cache cleanly instead.
        let has_stale_caller = self
            .cross_targets
            .iter()
            .any(|list| list.iter().any(|ip| (addr..end).contains(ip)));
        if has_stale_caller {
            self.evict().ok();
            return Vec::new();
        }
        let dropped = drop_translations(
            &mut self.translated,
            &mut self.origins,
            &mut self.segment,
            addr,
            end,
        );
        for ip in &dropped {
            self.vm.set_table_slot(table_slot(*ip), u64::MAX, 0);
        }
        dropped
    }

    /// Drop every translation and tell peers to drop theirs.
    fn drop_all(&mut self) -> Result<(), CpuError> {
        self.evict()?;
        self.publish_invalidation(CodeDrop::All);
        Ok(())
    }

    /// Make a drop visible to the other vCPUs of the machine.
    ///
    /// Their translations are their own: a vCPU belongs to a thread, and only
    /// that thread may edit its map. So the drop is published as a generation
    /// with the range that caused it, and each peer compares the generation at
    /// its next unit entry ([`Self::catch_up`]) and drops only what the event
    /// names.
    fn publish_invalidation(&mut self, drop: CodeDrop) {
        self.vm.publish_code_drop(drop);
        self.code_seen = self.vm.code_generation();
    }

    /// Drop this engine's translations when a peer thread invalidated code.
    ///
    /// One Acquire load per unit entry, the same trade `Vm::resume` makes for
    /// the stage-1 shoot-down. It runs only on an entry that is about to look a
    /// translation up, never on a resume parked mid-unit after a fault retry,
    /// so nothing is executing out of what this drops.
    ///
    /// The events name ranges, so a peer whose working set does not overlap
    /// what changed keeps its translations instead of re-translating the lot.
    /// A log it has fallen behind — or any doubt — costs a full
    /// [`Self::evict`], which is never wrong.
    fn catch_up(&mut self) -> Result<(), CpuError> {
        let now = self.vm.code_generation();
        if now == self.code_seen {
            return Ok(());
        }
        let seen = self.code_seen;
        self.code_seen = now;
        let events = match self.vm.code_drops_since(seen) {
            Some(events) => events,
            None => return self.evict(),
        };
        if trace() {
            eprintln!(
                "[vm] {} peer invalidation event(s) since generation {seen}",
                events.len()
            );
        }
        for (_, drop) in events {
            match drop {
                CodeDrop::All => self.evict()?,
                CodeDrop::Ranges(ranges) => {
                    for (addr, end) in ranges {
                        self.drop_guest_range(addr, end);
                    }
                }
            }
        }
        Ok(())
    }

    /// The guest span a free gives back, read before the VAD forgets it.
    ///
    /// The counterpart of the JIT's `code_inv_span_for_free`: a `MEM_RELEASE`
    /// names its base and takes the whole allocation, a `MEM_DECOMMIT` names
    /// pages.
    fn free_span(&self, addr: u64, size: usize, free_type: u32) -> Option<(u64, u64)> {
        if free_type & crate::mem::MEM_RELEASE != 0 {
            let mem = lock_rd(&self.mem);
            let (base, len) = mem.allocation_span_at_base(addr)?;
            return Some((base, u64::try_from(len).unwrap_or(u64::MAX)));
        }
        if free_type & crate::mem::MEM_DECOMMIT == 0 {
            return None;
        }
        decommit_span(addr, size)
    }

    /// The host address of `guest`'s translation, translating if needed.
    fn host_address(&mut self, guest: u64) -> Result<Option<u64>, CpuError> {
        if let Some(&(at, _)) = self.translated.get(&guest) {
            return Ok(Some(self.vm.code_address(at)));
        }
        let begun = std::time::Instant::now();
        if !self.executable(guest) {
            return Ok(None);
        }
        if trace() {
            eprintln!("[vm] translate from {guest:#x}");
        }
        let mut unit = self.translate_unit(guest)?;
        if !self.fits(&unit) {
            // Either unit has to be redone every time the cache drops code: it
            // refers to neighbours, and those are exactly what is going.
            //
            // Recycling is only worth it when a segment holds two of these
            // units: with one nearly a segment long, every new unit recycles
            // the one before it, nothing is ever `known`, and the guest pays
            // for a full translation at every entry — measured at 40 s against
            // 0.3 s for `cpp_threads` with `WIE_VM_CACHE_WORDS=18400
            // WIE_VM_SEGMENTS=2`. A flush at least keeps two units alive.
            if unit.code.len() * 2 <= self.segment_words {
                self.recycle()?;
                unit = self.translate_unit(guest)?;
            }
            if !self.fits(&unit) {
                self.evict()?;
                unit = self.translate_unit(guest)?;
                if unit.code.len() > self.limit {
                    return Err(CpuError::Message(format!(
                        "vm: a unit of {} words does not fit a {} word cache",
                        unit.code.len(),
                        self.limit
                    )));
                }
            }
        }
        let at = self.words;
        if trace() {
            let list: Vec<String> = unit
                .entries
                .iter()
                .take(12)
                .map(|(ip, word)| format!("{ip:x}->{word}"))
                .collect();
            eprintln!("[vm] entries {} words {}", list.join(" "), unit.code.len());
            // A fault names a host address, so a small unit is the only way to
            // read the words that formed the address it faulted on.
            if unit.code.len() <= 400 {
                let words: Vec<String> = unit.code.iter().map(|w| format!("{w:08x}")).collect();
                eprintln!("[vm] code {}", words.join(" "));
            }
        }
        let len = unit.entries.len();
        self.vm.write_code(self.vm.code_offset(at), &unit.code);
        self.words += unit.code.len();
        self.units += 1;
        let seg_idx = at / self.segment_words;
        self.cross_targets[seg_idx].extend(unit.cross_targets);
        for (target, stub_word) in unit.patch_sites {
            self.patch_sites
                .entry(target)
                .or_default()
                .push((stub_word, seg_idx));
        }
        let mut unit_origins: smallvec::SmallVec<[(usize, u64); 128]> =
            smallvec::SmallVec::with_capacity(len);
        for (ip, word) in unit.entries {
            self.translated.insert(ip, (word, len));
            self.segment[seg_idx].push(ip);
            unit_origins.push((word, ip));
            if let Some(sites) = self.patch_sites.remove(&ip) {
                for (stub_word, caller_seg) in sites {
                    if let Some(branch) = crate::a64::branch_word(word as i64 - stub_word as i64) {
                        self.vm
                            .write_code(self.vm.code_offset(stub_word), &[branch]);
                        self.cross_targets[caller_seg].push(ip);
                    }
                }
            }
        }
        // Sort by `(word, ip)` and keep the last `ip` per `word`, matching
        // address-order overwrite for 0-word instructions (`nop`) while keeping
        // `origins[seg_idx]` strictly sorted by `word`.
        unit_origins.sort_unstable();
        let seg_origins = &mut self.origins[seg_idx];
        for (word, ip) in unit_origins {
            if let Some(last) = seg_origins.last_mut()
                && last.0 == word
            {
                last.1 = ip;
            } else {
                seg_origins.push((word, ip));
            }
        }
        let word = self
            .translated
            .get(&guest)
            .map(|&(word, _)| word)
            .ok_or_else(|| CpuError::Message(format!("vm: no translation for {guest:#x}")))?;
        self.translate_ns += u64::try_from(begun.elapsed().as_nanos()).unwrap_or(0);
        Ok(Some(self.vm.code_address(word)))
    }

    /// Follow an indirect branch: publish the table slot and return the target.
    fn lookup(&mut self, guest: u64) -> Result<Option<u64>, CpuError> {
        let Some(host) = self.host_address(guest)? else {
            return Ok(None);
        };
        self.vm.set_table_slot(table_slot(guest), guest, host);
        Ok(Some(host))
    }

    /// Where a `rep` string op ends, so the fallback runs all its iterations in
    /// one call. Anything that could branch keeps the single-step budget:
    /// `until` would never be reached and iced would run until its own limit.
    fn rep_extent(&mut self, guest: u64) -> (u64, usize) {
        let mut bytes = [0_u8; 16];
        if lock_rd(&self.mem).read(guest, &mut bytes).is_err() {
            return (0, 1);
        }
        let instr = Decoder::with_ip(64, &bytes, guest, DecoderOptions::NONE).decode();
        let repeats = instr.has_rep_prefix() || instr.has_repe_prefix() || instr.has_repne_prefix();
        if repeats && instr.flow_control() == FlowControl::Next {
            (instr.next_ip(), 0)
        } else {
            (0, 1)
        }
    }

    /// One line per fallback, per mnemonic, in the `WIE_VM_STATS` tally.
    fn note_unsupported(&mut self, guest: u64) {
        let mut bytes = [0_u8; 16];
        if lock_rd(&self.mem).read(guest, &mut bytes).is_err() {
            return;
        }
        let instr = Decoder::with_ip(64, &bytes, guest, DecoderOptions::NONE).decode();
        // The encoding, not the mnemonic: `mov` covers a dozen forms and only
        // some of them are refused.
        *self
            .unsupported
            .entry(format!("{:?}", instr.code()))
            .or_insert(0) += 1;
    }

    /// Run exactly the one instruction at `guest` in the interpreter, with the
    /// VM's registers, and leave the result in the VM.
    fn iced_step(&mut self, guest: u64) -> Result<Option<RunUntilHook>, CpuError> {
        if trace() {
            eprintln!("[vm] iced step {guest:#x}");
        }
        if stats() {
            self.note_unsupported(guest);
        }
        self.steps += 1;
        self.instructions += 1;
        let before = self.snapshot_thread_context();
        if regs_dump() {
            // The same `R` line the entry dump writes, for a unit the guest did
            // not enter: a fallback is the one mid-unit point whose state the
            // VM can be observed at, so it is what pins a divergence inside a
            // unit down to the instruction before it.
            let mut line = format!("R {guest:x}");
            for value in before.gpr {
                line.push_str(&format!(" {value:016x}"));
            }
            eprintln!("{line}");
        }
        self.iced.restore_thread_context(&before);
        // A `rep` string op repeats *inside* one iced step, so let iced run it
        // to completion: the register round trip costs ~2.5 us, and paying it
        // per byte made `rep stosb`/`rep movsb` the most expensive thing a
        // guest could do.
        let (until, count) = self.rep_extent(guest);
        let out = self.iced.run_until_stop(guest, until, 0, count, 0, 0)?;
        let after = self.iced.snapshot_thread_context();
        self.restore_thread_context(&after);
        self.rip = after.rip;
        // A fault in the fallback is the guest's, to be dispatched like any.
        Ok(out.invalid_memory.hit.then_some(out))
    }

    /// A locked read-modify-write the CPU refused on alignment, run here
    /// instead of in the interpreter.
    ///
    /// x86 lets a locked op straddle any boundary; the LSE atomic the
    /// translated form uses — like the exclusive pair of an LDXR/STXR loop —
    /// faults unless its operand is naturally aligned. That fault then cost
    /// three runs: the abort, and the two vector stubs moving the register
    /// file for the interpreter step. This runs the whole instruction on the
    /// host instead: read, compute, write back under the memory write lock, so
    /// every locked op to a misaligned address — all of which fault here,
    /// whichever vCPU runs them — serializes the way the interpreter steps
    /// they replace did. An *aligned* translated atomic on overlapping bytes
    /// runs inside the VM without this lock; neither did the interpreter
    /// serialize against one. The flags are the x86 set in the translator's
    /// conventions: `NZCV` with `C` inverted, and the `PF`/`AF` record exactly
    /// what `shadow_flags` leaves (`AF` clear after the logic forms, which is
    /// how x86 leaves it).
    ///
    /// `far` is the operand address the abort named. `false` declines:
    /// everything is left to the caller's interpreter step, which is also
    /// what raises a fault on a page the guest may not write.
    fn locked_rmw(&mut self, guest: u64, far: u64) -> Result<bool, CpuError> {
        let mut bytes = [0_u8; 15];
        if lock_rd(&self.mem).read(guest, &mut bytes).is_err() {
            return Ok(false);
        }
        let instr = Decoder::with_ip(64, &bytes, guest, DecoderOptions::NONE).decode();
        if !instr.has_lock_prefix() || instr.flow_control() != FlowControl::Next {
            return Ok(false);
        }
        let op = match instr.mnemonic() {
            Mnemonic::Add => Rmw::Add,
            Mnemonic::Sub => Rmw::Sub,
            Mnemonic::Adc => Rmw::Adc,
            Mnemonic::Sbb => Rmw::Sbb,
            Mnemonic::And => Rmw::And,
            Mnemonic::Or => Rmw::Or,
            Mnemonic::Xor => Rmw::Xor,
            Mnemonic::Inc => Rmw::Inc,
            Mnemonic::Dec => Rmw::Dec,
            _ => return Ok(false),
        };
        let width = match instr.memory_size().size() {
            size @ (1 | 2 | 4 | 8) => size as u32 * 8,
            _ => return Ok(false),
        };
        if instr.op_kind(0) != OpKind::Memory {
            return Ok(false);
        }
        // The operand: the low `width` bits of a register, or the immediate.
        // A high-byte register never reaches a fault here (the translator
        // refuses the unit), but it has no register number, so decline it all
        // the same.
        let operand = if instr.op_count() <= 1 {
            None
        } else {
            match instr.op_kind(1) {
                OpKind::Register => {
                    let reg = instr.op1_register();
                    if matches!(
                        reg,
                        Register::AH | Register::CH | Register::DH | Register::BH
                    ) {
                        return Ok(false);
                    }
                    match self.vm.gpr(reg.full_register().number() as u32) {
                        Ok(value) => Some(value),
                        Err(_) => return Ok(false),
                    }
                }
                OpKind::Immediate8
                | OpKind::Immediate16
                | OpKind::Immediate32
                | OpKind::Immediate64
                | OpKind::Immediate8to16
                | OpKind::Immediate8to32
                | OpKind::Immediate8to64 => Some(instr.immediate(1)),
                _ => return Ok(false),
            }
        };
        // The carry the interrupted instruction left: `adc`/`sbb` take it in,
        // `inc`/`dec` leave it alone.
        let carry_in = (self.vm.flags().map_err(|e| Self::error("flags", e))? >> 29 & 1) == 0;
        let n = (width / 8) as usize;
        let mut buf = [0_u8; 8];
        let mem = Arc::clone(&self.mem);
        let guest = lock_wr(&mem);
        // A store: a page the guest may not write is the interpreter's fault
        // to raise, and both pages of a straddle have to allow it.
        let writable = |guest: &GuestMemory, at: u64| guest.page_host(at).is_some_and(|(_, w)| w);
        if !writable(&guest, far) || !writable(&guest, far + n as u64 - 1) {
            return Ok(false);
        }
        if guest.read(far, &mut buf[..n]).is_err() {
            return Ok(false);
        }
        let old = u64::from_le_bytes(buf);
        let src = operand.unwrap_or(1);
        let (result, cf, of, ptmp) = rmw_evaluate(op, old, src, carry_in, width);
        if let Err(e) = guest.write(far, &result.to_le_bytes()[..n]) {
            // Both pages of the span were checked writable above, so this is
            // not a guest fault the interpreter could raise differently — and
            // declining after a half-written store would apply the op twice.
            return Err(Self::error("locked rmw store", e));
        }
        drop(guest);
        let nzcv = ((result >> (width - 1) & 1) << 31)
            | (u64::from(result == 0) << 30)
            | (u64::from(!cf) << 29)
            | (u64::from(of) << 28);
        self.vm
            .set_flags(nzcv)
            .map_err(|e| Self::error("flags", e))?;
        self.vm.set_gpr(crate::a64::PRES, result).ok();
        self.vm.set_gpr(crate::a64::PTMP, ptmp).ok();
        self.vm.set_gpr(crate::a64::PTMP, ptmp).ok();
        self.rip = instr.next_ip();
        self.rmw_emulated += 1;
        self.instructions += 1;
        Ok(true)
    }

    /// x86 `RFLAGS` from `NZCV`, for the bits the translator maintains.
    ///
    /// `C` is inverted on the way through: the translator stores `!CF`, which
    /// is what lets `subs` produce x86 `CF` with no extra work. `PF` and `AF`
    /// are not carried — the translator computes them on demand, and nothing
    /// recomputes them at a boundary yet.
    fn flags_to_rflags(nzcv: u64, shadow: u64) -> u64 {
        // N=31, Z=30, C=29, V=28.
        let mut out = u64::from(crate::Rflags::DEFAULT);
        // Shadow bit 0 is the *odd* parity of the low byte, bit 1 is AF and
        // bit 2 is DF.
        for (held, flag) in [
            (shadow & 1 == 0, 1_u64 << 2),
            (shadow >> 1 & 1 == 1, 1 << 4),
            (shadow >> 2 & 1 == 1, 1 << 10),
        ] {
            if held {
                out |= flag;
            } else {
                out &= !flag;
            }
        }
        for (nzcv_bit, flag, inverted) in [
            (31_u32, 1_u64 << 7, false), // N → SF
            (30, 1 << 6, false),         // Z → ZF
            (29, 1, true),               // !C → CF
            (28, 1 << 11, false),        // V → OF
        ] {
            let set = ((nzcv >> nzcv_bit) & 1 == 1) != inverted;
            if set {
                out |= flag;
            } else {
                out &= !flag;
            }
        }
        out
    }

    /// `NZCV` and the `PF`/`AF` shadow from x86 `RFLAGS`, with `CF` inverted to
    /// match the translator.
    fn rflags_to_flags(rflags: u64) -> (u64, u64) {
        let mut nzcv = 0_u64;
        for (flag, nzcv_bit, inverted) in [
            (1_u64 << 7, 31_u32, false), // SF → N
            (1 << 6, 30, false),         // ZF → Z
            (1, 29, true),               // CF → !C
            (1 << 11, 28, false),        // OF → V
        ] {
            if (rflags & flag != 0) != inverted {
                nzcv |= 1 << nzcv_bit;
            }
        }
        let shadow =
            u64::from(rflags & (1 << 2) == 0) | (rflags >> 4 & 1) << 1 | (rflags >> 10 & 1) << 2;
        (nzcv, shadow)
    }
}

// SAFETY: `CpuEngine: Send` is a bound on the type, and the runtime creates one
// engine per session and pumps it on that thread. Hypervisor.framework binds a
// vCPU to the thread that created it, so *running* this engine elsewhere is
// undefined — which is why the backend does not support guest threads yet. The
// raw pointers inside `Vm` are host mappings that outlive it.
#[expect(unsafe_code)]
unsafe impl Send for VmCpu {}

impl CpuEngine for VmCpu {
    fn mem_reclaim_host_maps(&mut self) -> usize {
        use std::sync::OnceLock;
        use std::sync::atomic::{AtomicU64, Ordering};
        /// Minimum spacing between two passes, in ms. One pass is two
        /// `mprotect`s per large arena (~3 ms for 2 GiB of address space), and
        /// the next host touch re-faults only the pages it needs.
        const INTERVAL_MS: u64 = 1000;
        static ENABLED: OnceLock<bool> = OnceLock::new();
        static LAST_MS: AtomicU64 = AtomicU64::new(0);
        static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
        if !*ENABLED.get_or_init(|| {
            !matches!(
                std::env::var("WIE_HOST_RECLAIM").as_deref().map(str::trim),
                Ok("0" | "false" | "off" | "no")
            )
        }) {
            return 0;
        }
        let now = u64::try_from(
            EPOCH
                .get_or_init(std::time::Instant::now)
                .elapsed()
                .as_millis(),
        )
        .unwrap_or(u64::MAX);
        let last = LAST_MS.load(Ordering::Relaxed);
        if now < last.saturating_add(INTERVAL_MS)
            || LAST_MS
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_err()
        {
            return 0;
        }
        // The write lock excludes every other thread's `GuestMemory` access
        // for the PROT_NONE window.
        let mem = Arc::clone(&self.mem);
        lock_wr(&mem).reclaim_host_maps()
    }

    fn mem_map(&mut self, address: u64, size: usize, perms: RwxPerms) -> Result<(), CpuError> {
        {
            let mem = Arc::clone(&self.mem);
            lock_wr(&mem).map(address, size, perms)?;
        }
        self.sync_usize(address, size)
    }

    fn mem_map_image(
        &mut self,
        address: u64,
        size: usize,
        perms: RwxPerms,
    ) -> Result<(), CpuError> {
        {
            let mem = Arc::clone(&self.mem);
            lock_wr(&mem).map_image(address, size, perms)?;
        }
        self.sync_usize(address, size)
    }

    fn mem_write(&mut self, address: u64, bytes: &[u8]) -> Result<(), CpuError> {
        lock_rd(&self.mem).write(address, bytes)
    }

    fn mem_read(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), CpuError> {
        lock_rd(&self.mem).read(address, bytes)
    }

    fn mem_generation(&self) -> u64 {
        self.mem.read().map(|mem| mem.generation()).unwrap_or(0)
    }

    fn mem_backend_name(&self) -> &'static str {
        "vm"
    }

    fn virtual_alloc(
        &mut self,
        addr: u64,
        size: usize,
        alloc_type: u32,
        protect: u32,
    ) -> Result<u64, CpuError> {
        let base = {
            let mem = Arc::clone(&self.mem);
            lock_wr(&mem).virtual_alloc(addr, size, alloc_type, protect)?
        };
        self.sync_usize(base, size)?;
        Ok(base)
    }

    fn virtual_free(&mut self, addr: u64, size: usize, free_type: u32) -> Result<(), CpuError> {
        // `MEM_RELEASE` is `size = 0` and has to stay 0: the range comes from the
        // VAD, and `GuestMemory` rejects a release that names a size (win32 87).
        // The extent is only needed here to resync the mirror, so it is read
        // from the VAD before the free drops it.
        let extent = if size == 0 {
            usize::try_from(self.virtual_query(addr).region_size).unwrap_or(0x1000)
        } else {
            size
        };
        // Read before the free, because the free is what forgets it: a release
        // names its base only, and the allocation's own span is the code range.
        let freed = self.free_span(addr, size, free_type);
        {
            let mem = Arc::clone(&self.mem);
            lock_wr(&mem).virtual_free(addr, size, free_type)?;
        }
        self.sync_usize(addr, extent.max(0x1000))?;
        // The bytes are gone, so every translation of them is a translation of
        // something else now. After the free, so a refused one drops nothing.
        if let Some((base, len)) = freed {
            self.drop_range(base, len);
        }
        Ok(())
    }

    fn virtual_protect(
        &mut self,
        addr: u64,
        size: usize,
        new_protect: u32,
    ) -> Result<u32, CpuError> {
        let old = {
            let mem = Arc::clone(&self.mem);
            lock_wr(&mem).virtual_protect(addr, size, new_protect)?
        };
        self.sync_usize(addr, size)?;
        // X-loss only, as the JIT does it: a protect that keeps execute cannot
        // have changed the bytes, and a range whose bytes *did* change while it
        // was writable is what `FlushInstructionCache` is for.
        if loses_execute(new_protect) {
            self.drop_range(addr, u64::try_from(size).unwrap_or(u64::MAX));
        }
        Ok(old)
    }

    fn virtual_query(&self, addr: u64) -> MemoryBasicInformation {
        self.mem
            .read()
            .map(|mem| mem.virtual_query(addr))
            .unwrap_or_default()
    }

    fn register_region(&mut self, region: GuestRegion) {
        let mem = Arc::clone(&self.mem);
        lock_wr(&mem).register_region(region);
    }

    fn find_region(&self, va: u64) -> Option<GuestRegion> {
        lock_rd(&self.mem).find_region(va).cloned()
    }

    fn flush_instruction_cache(&mut self, addr: u64, size: usize) -> Result<(), CpuError> {
        // Translated code is keyed by guest address, so dropping the entries is
        // the flush. `size == 0` is the whole-cache form, as on the JIT;
        // anything else names a range, and a guest that patches one page should
        // pay for one page. Dropping the map also takes the lookup table with it
        // (a slot would otherwise reach a translation this engine no longer
        // has), and the shadow stack only when the words themselves go.
        if size == 0 {
            self.drop_all()
        } else {
            self.drop_range(addr, u64::try_from(size).unwrap_or(u64::MAX));
            Ok(())
        }
    }

    fn install_runtime_hooks(
        &mut self,
        hook_begin: u64,
        hook_end: u64,
        stop_bitmap: Arc<[u8]>,
    ) -> Result<(), CpuError> {
        let range_len = hook_end.saturating_sub(hook_begin).saturating_add(1);
        let expected = usize::try_from(range_len).unwrap_or(usize::MAX).div_ceil(8);
        if expected != usize::MAX && stop_bitmap.len() < expected {
            return Err(CpuError::Message(format!(
                "stop_bitmap too small: {} < {expected}",
                stop_bitmap.len()
            )));
        }
        self.hooks = Some(HookWindow {
            begin: hook_begin,
            end: hook_end,
            stop_bitmap,
        });
        Ok(())
    }

    fn cpu_stats(&self) -> Option<JitStats> {
        None
    }

    fn vm_stats(&self) -> Option<VmStats> {
        Some(VmStats {
            open_ns: self.vm.cost.open_ns,
            entries: self.entries,
            runs: self.vm.cost.runs,
            run_ns: self.vm.cost.run_ns,
            units: self.units,
            translate_ns: self.translate_ns,
            syncs: self.syncs,
            sync_ns: self.sync_ns,
            steps: self.steps,
            faults: self.faults,
            guard_faults: self.guard_faults,
            wild_returns: self.wild_returns,
            rmw_emulated: self.rmw_emulated,
            instructions: self.instructions,
            evictions: self.evictions,
            slices: self.slices,
        })
    }

    fn run_until_stop(
        &mut self,
        begin: u64,
        until: u64,
        _timeout: u64,
        count: usize,
        _hook_begin: u64,
        _hook_end: u64,
    ) -> Result<RunUntilHook, CpuError> {
        self.rip = begin;
        self.entries += 1;
        // A fresh slice deadline per leg, so the pump's budget and SIGINT
        // handling run at least once per slice. A run the last leg cut resumes
        // where it stopped (same guest address, same vCPU); anything else
        // drops the parked state.
        if !self.slice_live {
            self.slice = None;
        }
        self.slice_live = false;
        let mut resumed = match self.slice.take() {
            Some((rip, pc, pstate)) if rip == begin => {
                self.vm
                    .resume_slice(pc, pstate)
                    .map_err(|e| Self::error("slice resume", e))?;
                true
            }
            _ => false,
        };
        if let Some(ms) = (!SLICE_UNSUPPORTED.load(std::sync::atomic::Ordering::Relaxed))
            .then(preemption_slice)
            .flatten()
        {
            match self.vm.arm_slice(ms * 1_000_000) {
                Ok(()) => self.vm.slices_report(true),
                // An older macOS without the timer registers: run on without
                // preemption rather than fail the guest.
                Err(e) => {
                    tracing::warn!(error = %e, "vm: slices unavailable");
                    SLICE_UNSUPPORTED.store(true, std::sync::atomic::Ordering::Relaxed);
                    self.vm.slices_report(false);
                }
            }
        }
        // The shadow stack pointer is part of what a slice cut: emptying it
        // sends every `ret` left in the interrupted unit down the mismatch
        // path. Only reset when a previous stop/restore actually dirtied it.
        if !resumed && self.shadow_dirty {
            self.vm
                .reset_shadow_stack()
                .map_err(|e| Self::error("shadow stack", e))?;
            self.shadow_dirty = false;
        }
        let budget = if count == 0 { UNIT_BUDGET } else { count };
        let mut executed = 0_usize;
        // Set after a shadow-stack guard fault: the vCPU is parked on the
        // faulting instruction with its `PSTATE` restored, so the run must
        // *resume* there rather than re-enter the unit from its first
        // instruction — a unit covers a whole function, and replaying it from
        // the top re-runs every store it had already made.
        let mut resume_in_place = false;
        while executed < budget {
            let rip = self.rip;
            if until != 0 && rip == until {
                break;
            }
            if let Some(hooks) = self.hooks.as_ref()
                && hooks.should_host_stop(rip)
            {
                self.shadow_dirty = true;
                self.legs.record(crate::vm::LegEnd::HookStop);
                if let Some(stops) = self.hot_stops.as_mut() {
                    stops.record(rip, 0);
                }
                return Ok(RunUntilHook {
                    code: CodeHookOutcome {
                        hit: true,
                        address: rip,
                        size: 1,
                    },
                    invalid_memory: InvalidMemoryAccess::default(),
                });
            }
            let retired = self.translated.get(&rip).map_or(1, |&(_, len)| len);
            if let Some(hot) = self.hot.as_mut() {
                hot.record(rip, retired);
            }
            if trace()
                && let Some(&(word, _)) = self.translated.get(&rip)
            {
                let mut head = [0_u32; 6];
                self.vm.read_code(self.vm.code_offset(word), &mut head);
                // `WIE_VM_WATCH=<0..15>` appends that guest register: a value
                // that turns into garbage is traced back to the instruction
                // that wrote it by watching it unit by unit.
                let watched = watch()
                    .and_then(|r| self.vm.gpr(r).ok())
                    .map(|v| format!(" watched={v:#x}"))
                    .unwrap_or_default();
                eprintln!("[vm] enter {rip:#x} word={word} {head:08x?}{watched}");
            }
            if resumed {
                resumed = false;
            } else if resume_in_place {
                resume_in_place = false;
            } else {
                // A peer thread patched or freed code since our last unit: drop
                // what this engine holds of it before looking anything up.
                self.catch_up()?;
                let Some(host) = self.lookup(rip)? else {
                    self.legs.record(crate::vm::LegEnd::Unreadable);
                    return Ok(Self::unreadable(rip));
                };
                self.instructions += retired as u64;
                let nzcv = self
                    .vm
                    .flags()
                    .map_err(|e| Self::error("reading flags", e))?;
                self.vm
                    .enter_host(host, nzcv)
                    .map_err(|e| Self::error("enter", e))?;
            }
            if let Some(at) = watch_mem() {
                let mut word = [0_u8; 8];
                if lock_rd(&self.mem).read(at, &mut word).is_ok() {
                    eprintln!("M {rip:x} {} {}", at, u64::from_le_bytes(word));
                }
            }
            if regs_dump() {
                let gprs: Vec<String> = (0_u32..16)
                    .map(|i| {
                        self.vm
                            .gpr(i)
                            .map(|v| format!("{v:016x}"))
                            .unwrap_or_else(|_| "?".into())
                    })
                    .collect();
                eprintln!("R {rip:x} {}", gprs.join(" "));
            }
            let entered = rip;
            let exit = match self.vm.resume() {
                Ok(exit) => exit,
                Err(e) => return Err(Self::error("resume", e)),
            };
            if trace() {
                let what = match &exit {
                    Exit::Call(code, x16) => format!("call {code} x16={x16:#x}"),
                    Exit::Fault { syndrome, far, pc } => {
                        // A fault is the one exit where the registers at the
                        // instruction matter, and only `x16` was being printed.
                        let gprs: Vec<String> = (0_u32..16)
                            .map(|i| {
                                self.vm
                                    .gpr(i)
                                    .map(|v| format!("{v:#x}"))
                                    .unwrap_or_else(|_| "?".into())
                            })
                            .collect();
                        format!(
                            "fault at {pc:#x} esr={syndrome:#x} far={far:#x}\n\
                             [vm]   rax..r15: {}",
                            gprs.join(" ")
                        )
                    }
                    Exit::Slice => "slice".into(),
                };
                // The watched register on both sides of the unit: a value that
                // turns bad inside one unit shows up as a change between two
                // of these lines.
                let watched = watch()
                    .and_then(|r| self.vm.gpr(r).ok())
                    .map(|v| format!(" watched={v:#x}"))
                    .unwrap_or_default();
                eprintln!("[vm] exit from {entered:#x}: {what}{watched}");
            }
            match exit {
                Exit::Call(EXIT_LOOKUP, guest) => {
                    executed = executed.saturating_add(retired);
                    self.legs.record(crate::vm::LegEnd::Lookup);
                    self.rip = guest;
                }
                Exit::Call(EXIT_UNSUPPORTED, guest) => {
                    executed = executed.saturating_add(retired);
                    if let Some(fault) = self.iced_step(guest)? {
                        return Ok(fault);
                    }
                }
                // An address the guard refused: it names the translator's own
                // memory, not the guest's, so it faults the way iced faults a
                // load or store outside the guest's space.
                Exit::Call(code, address) if code & 0x0F == EXIT_INVALID_ACCESS => {
                    let (size, store) = decode_invalid_access(code);
                    return Ok(RunUntilHook {
                        code: CodeHookOutcome::default(),
                        invalid_memory: InvalidMemoryAccess {
                            hit: true,
                            exception_code: exception_code::ACCESS_VIOLATION,
                            access_type: if store { 1 } else { 0 },
                            address,
                            size,
                            value: 0,
                        },
                    });
                }
                // A division x86 faults on: the guest sees the error iced
                // reports, which is the whole point of the two checks.
                Exit::Call(code, ip) if code & 0x0F == EXIT_DIVIDE => {
                    return Err(match decode_divide(code) {
                        1 => CpuError::DivideByZero(ip),
                        3 => CpuError::Message(format!("idiv overflow at rip={ip:#x}")),
                        _ => CpuError::Message(format!("div overflow at rip={ip:#x}")),
                    });
                }
                Exit::Call(code, _) => {
                    return Err(CpuError::Message(format!("vm: unknown exit {code}")));
                }
                // The slice deadline ran out mid-run: the vCPU is parked on
                // the next instruction of translated code, everything intact.
                // Park it here for the next leg of this guest address and
                // hand the pump its turn — its budget, SIGINT and profiler
                // hooks are what the slice exists to make room for.
                Exit::Slice => {
                    let pc = self.vm.pc().map_err(|e| Self::error("slice pc", e))?;
                    let pstate = self
                        .vm
                        .pstate()
                        .map_err(|e| Self::error("slice pstate", e))?;
                    self.slice = Some((entered, pc, pstate));
                    self.slice_live = true;
                    self.slices += 1;
                    self.legs.record(crate::vm::LegEnd::Slice);
                    if trace() {
                        eprintln!("[vm] slice expired mid-unit at {entered:#x}");
                    }
                    return Ok(RunUntilHook {
                        code: CodeHookOutcome::default(),
                        invalid_memory: InvalidMemoryAccess::default(),
                    });
                }
                Exit::Fault { far, .. } if Vm::is_shadow_guard(far) => {
                    self.guard_faults += 1;
                    if trace() {
                        let pc = self.vm.last_exit_pc();
                        let at = pc.wrapping_sub(self.vm.code_address(0)) / 4;
                        let mut words = [0_u32; 8];
                        let start = usize::try_from(at.saturating_sub(2)).unwrap_or(0);
                        self.vm.read_code(self.vm.code_offset(start), &mut words);
                        eprintln!(
                            "[vm] shadow fault far={far:#x} sp_el1={:#x} x16={:#x} rsp={:#x} word={at} of {} around={words:08x?}",
                            self.vm.shadow_pointer().unwrap_or(0),
                            self.vm.gpr(16).unwrap_or(0),
                            self.vm.gpr(4).unwrap_or(0),
                            self.words,
                        );
                    }
                    self.vm
                        .reset_shadow_stack()
                        .map_err(|e| Self::error("shadow stack", e))?;
                    self.vm.retry_fault().map_err(|e| Self::error("retry", e))?;
                    resume_in_place = true;
                }
                // A `ret` through a forged shadow pair now faults instead of
                // being range-checked: every upper-half page but the cache is
                // `XN`, and `x17` still holds the guest return address the pair
                // carried. Resolve it the way `ret`'s mismatch path does.
                Exit::Fault { syndrome, far, .. } if self.wild_return(syndrome, far) => {
                    self.wild_returns += 1;
                    let guest = self.vm.gpr(17).unwrap_or(0);
                    self.vm
                        .reset_shadow_stack()
                        .map_err(|e| Self::error("shadow stack", e))?;
                    executed = executed.saturating_add(retired);
                    self.rip = guest;
                }
                Exit::Fault { syndrome, far, pc } => {
                    if self.fault_in(syndrome, far)? {
                        self.faults += 1;
                        self.vm.retry_fault().map_err(|e| Self::error("retry", e))?;
                        resume_in_place = true;
                        continue;
                    }
                    // An atomic on a misaligned operand, which x86 allows and
                    // the CPU does not: nothing has changed yet. A locked
                    // integer form runs here — the LSE atomic the translated
                    // form uses, like the exclusive pair of an LDXR/STXR loop,
                    // refuses the straddle — and anything else interpreted.
                    if misaligned(syndrome)
                        && let Some(guest) = self.origin(pc)
                    {
                        self.vm.restore_fault_flags().ok();
                        if !self.locked_rmw(guest, far)?
                            && let Some(fault) = self.iced_step(guest)?
                        {
                            return Ok(fault);
                        }
                        continue;
                    }
                    self.legs.record(crate::vm::LegEnd::Violation);
                    return Ok(self.access_violation(syndrome, pc, far));
                }
            }
        }
        self.legs.record(crate::vm::LegEnd::Normal);
        Ok(RunUntilHook {
            code: CodeHookOutcome::default(),
            invalid_memory: InvalidMemoryAccess::default(),
        })
    }

    fn return_from_win64_api(&mut self, rax: u64) -> Result<u64, CpuError> {
        let rsp = self.read_rsp()?;
        let mut bytes = [0_u8; 8];
        self.mem_read(rsp, &mut bytes)?;
        let return_address = u64::from_le_bytes(bytes);
        self.write_rsp(rsp.wrapping_add(8))?;
        self.write_rax(rax)?;
        self.rip = return_address;
        if self
            .vm
            .pop_shadow_if_matching(return_address)
            .unwrap_or(false)
        {
            self.shadow_dirty = false;
        }
        Ok(return_address)
    }

    fn read_rip(&mut self) -> Result<u64, CpuError> {
        Ok(self.rip)
    }

    fn write_rip(&mut self, value: u64) -> Result<(), CpuError> {
        self.rip = value;
        Ok(())
    }

    fn read_rsp(&mut self) -> Result<u64, CpuError> {
        self.vm.gpr(4).map_err(|e| Self::error("rsp", e))
    }

    fn write_rsp(&mut self, value: u64) -> Result<(), CpuError> {
        self.vm.set_gpr(4, value).map_err(|e| Self::error("rsp", e))
    }

    fn read_rax(&mut self) -> Result<u64, CpuError> {
        self.vm.gpr(0).map_err(|e| Self::error("rax", e))
    }

    fn write_rax(&mut self, value: u64) -> Result<(), CpuError> {
        self.vm.set_gpr(0, value).map_err(|e| Self::error("rax", e))
    }

    fn write_xmm0(&mut self, value: u64) -> Result<(), CpuError> {
        self.vm
            .set_xmm0(u128::from(value))
            .map_err(|e| Self::error("xmm0", e))
    }

    fn read_rcx(&mut self) -> Result<u64, CpuError> {
        self.vm.gpr(1).map_err(|e| Self::error("rcx", e))
    }

    fn write_rcx(&mut self, value: u64) -> Result<(), CpuError> {
        self.vm.set_gpr(1, value).map_err(|e| Self::error("rcx", e))
    }

    fn read_rdx(&mut self) -> Result<u64, CpuError> {
        self.vm.gpr(2).map_err(|e| Self::error("rdx", e))
    }

    fn write_rdx(&mut self, value: u64) -> Result<(), CpuError> {
        self.vm.set_gpr(2, value).map_err(|e| Self::error("rdx", e))
    }

    fn read_r8(&mut self) -> Result<u64, CpuError> {
        self.vm.gpr(8).map_err(|e| Self::error("r8", e))
    }

    fn write_r8(&mut self, value: u64) -> Result<(), CpuError> {
        self.vm.set_gpr(8, value).map_err(|e| Self::error("r8", e))
    }

    fn read_r9(&mut self) -> Result<u64, CpuError> {
        self.vm.gpr(9).map_err(|e| Self::error("r9", e))
    }

    fn write_r9(&mut self, value: u64) -> Result<(), CpuError> {
        self.vm.set_gpr(9, value).map_err(|e| Self::error("r9", e))
    }

    fn read_rbx(&mut self) -> Result<u64, CpuError> {
        self.vm.gpr(3).map_err(|e| Self::error("rbx", e))
    }

    fn set_gs_base(&mut self, base: u64) {
        // The translator reads it as a register; a failure here leaves the old
        // base, which is what the guest would see anyway.
        self.vm.set_gpr(SEGMENT_BASE, base).ok();
    }

    fn gs_base(&self) -> u64 {
        self.vm.gpr(SEGMENT_BASE).unwrap_or(crate::GS_BASE)
    }

    fn read_r12(&mut self) -> Result<u64, CpuError> {
        self.vm.gpr(12).map_err(|e| Self::error("r12", e))
    }

    fn snapshot_thread_context(&mut self) -> ThreadContext {
        self.settle_flags();
        let mut ctx = ThreadContext::new();
        // One stub run reads the GPRs and the XMM file together; it clobbers
        // `x16`/`x17`, which are the translator's scratch registers.
        if let Ok(regs) = self.vm.registers() {
            ctx.gpr = regs.gpr;
            ctx.xmm = regs.xmm;
            ctx.ymm_hi = self.ymm_hi;
            ctx.x87 = regs.x87;
            ctx.x87_sw = regs.x87_sw;
            ctx.x87_cw = regs.x87_cw;
            ctx.mxcsr = regs.mxcsr;
            self.shadow = self.vm.gpr(SHADOW_FLAGS).unwrap_or(0);
            ctx.rflags = crate::Rflags::from(Self::flags_to_rflags(regs.nzcv, self.shadow));
        }
        ctx.rip = self.rip;
        ctx
    }

    fn restore_thread_context(&mut self, ctx: &ThreadContext) {
        for (index, &value) in ctx.gpr.iter().enumerate() {
            self.vm
                .set_gpr(u32::try_from(index).unwrap_or(0), value)
                .ok();
        }
        self.ymm_hi = ctx.ymm_hi;
        if let Err(e) =
            self.vm
                .set_fpu_state(&ctx.xmm, &ctx.x87, ctx.x87_sw, ctx.x87_cw, ctx.mxcsr)
        {
            // A failed load leaves the vector file stale, which the guest sees
            // as wrong arithmetic later; say so instead of carrying on.
            tracing::warn!(error = %e, "vm: could not load the vector registers");
        }
        let (nzcv, shadow) = Self::rflags_to_flags(u64::from(ctx.rflags));
        self.vm.set_flags(nzcv).ok();
        self.vm.set_gpr(SHADOW_FLAGS, shadow).ok();
        // The record has to describe the flags the host just wrote, or the next
        // settle would put an older instruction's `PF`/`AF` back.
        let (pres, ptmp) = crate::a64::seed_record(shadow);
        self.vm.set_gpr(crate::a64::PRES, pres).ok();
        self.vm.set_gpr(crate::a64::PTMP, ptmp).ok();
        self.shadow_dirty = true;
        self.rip = ctx.rip;
    }
}

/// A data abort whose status code is "alignment fault".
fn misaligned(syndrome: u64) -> bool {
    matches!(syndrome >> 26, 0x24 | 0x25) && syndrome & 0x3f == 0x21
}

/// Which locked read-modify-write [`VmCpu::locked_rmw`] is emulating.
#[derive(Clone, Copy)]
enum Rmw {
    Add,
    Sub,
    Adc,
    Sbb,
    And,
    Or,
    Xor,
    Inc,
    Dec,
}

/// Result, x86 `CF`, `OF` and the `PF`/`AF` record of one locked
/// read-modify-write at `width` bits.
///
/// Operands arrive full-width and are cut to the guest's: `old` comes out of a
/// zero-extended byte read and `src` may be a whole register, whose upper half
/// x86 ignores. The result is masked. `SF`/`ZF`/`PF` follow the result; `AF`
/// the caller reads as bit 4 of `PRES ^ PTMP`, which this returns as `dst ^ src`
/// for the arithmetic forms — the x86 aux-carry identity — and as the result
/// itself for the logic ones, whose `AF` x86 does not define and the
/// translator's record leaves clear. `inc`/`dec` return `carry_in` as their
/// `CF`: x86 leaves the flag alone.
fn rmw_evaluate(op: Rmw, old: u64, src: u64, carry_in: bool, width: u32) -> (u64, bool, bool, u64) {
    let mask = if width == 64 {
        u64::MAX
    } else {
        (1 << width) - 1
    };
    let sign = 1_u64 << (width - 1);
    let old = old & mask;
    let src = src & mask;
    let (result, cf, of, ptmp) = match op {
        Rmw::Add | Rmw::Inc | Rmw::Adc => {
            let added = match op {
                Rmw::Inc => 0_u64,
                Rmw::Adc => u64::from(carry_in),
                _ => 0,
            };
            let full = u128::from(old) + u128::from(src) + u128::from(added);
            let result = (full as u64) & mask;
            let cf = match op {
                Rmw::Inc => carry_in,
                _ => (full >> width) != 0,
            };
            let of = (!(old ^ src) & (old ^ result) & sign) != 0;
            let ptmp = old ^ src;
            (result, cf, of, ptmp)
        }
        Rmw::Sub | Rmw::Dec | Rmw::Sbb => {
            let taken = match op {
                Rmw::Sbb => u64::from(!carry_in),
                _ => 0,
            };
            let total = u128::from(src) + u128::from(taken);
            let result = (u128::from(old).wrapping_sub(total) as u64) & mask;
            let cf = match op {
                Rmw::Dec => carry_in,
                _ => u128::from(old) < total,
            };
            let of = ((old ^ src) & (old ^ result) & sign) != 0;
            let ptmp = old ^ src;
            (result, cf, of, ptmp)
        }
        Rmw::And => (old & src, false, false, old & src),
        Rmw::Or => (old | src, false, false, old | src),
        Rmw::Xor => (old ^ src, false, false, old ^ src),
    };
    (result, cf, of, ptmp)
}

/// Bytes the instruction at `ip` moves to or from memory: its operand, or what
/// it pushes or pops. The syndrome says so only for the plainest loads and
/// stores.
fn operand_size(bytes: &[u8], ip: u64) -> Option<i32> {
    let instr = Decoder::with_ip(64, bytes, ip, DecoderOptions::NONE).decode();
    match instr.memory_size().size() {
        0 => Some(instr.stack_pointer_increment().abs()).filter(|&n| n != 0),
        size => i32::try_from(size).ok(),
    }
}

/// `ESR_EL1.ISV` gives a syndrome for a data abort whose instruction syndrome
/// is valid; the access kind is `WnR` and the size is `SAS`.
fn access_type(syndrome: u64) -> i32 {
    if syndrome & (1 << 6) != 0 {
        1 // write
    } else {
        0 // read
    }
}

fn access_size(syndrome: u64) -> i32 {
    if syndrome & (1 << 24) == 0 {
        return 0;
    }
    let sas = (syndrome >> 22) & 0b11;
    1 << sas
}
/// A `VmCpu` cannot be built here — Hypervisor.framework wants the entitlement,
/// and a `cargo nextest` binary does not have it — so what is covered below is
/// the part the invalidation decides with: which translations a range takes,
/// what it leaves behind, and when `VirtualProtect` is allowed to drop anything.
///
/// Not reached by these tests: `virtual_protect`, `virtual_free` and
/// `flush_instruction_cache` themselves, the table-slot clears in `drop_range`
/// (they need the VM's lookup table), and `catch_up`, which compares a
/// generation that lives in `VmShared`. Those are exercised end to end only by
/// running a guest on the VM backend, which the micro-suite does.
#[cfg(test)]
mod tests {
    use super::*;

    type Translated = AHashMap<u64, (usize, usize)>;
    type Origins = Vec<Vec<(usize, u64)>>;

    /// `units` translated, two words each, alternating between two segments —
    /// the shape `host_address` builds.
    fn fixture(units: &[u64]) -> (Translated, Origins, Vec<Vec<u64>>) {
        let mut translated = Translated::new();
        let mut origins = vec![Vec::new(), Vec::new()];
        let mut segment = vec![Vec::new(), Vec::new()];
        for (index, &ip) in units.iter().enumerate() {
            let word = index * 2;
            translated.insert(ip, (word, 1));
            origins[index % 2].push((word, ip));
            segment[index % 2].push(ip);
        }
        (translated, origins, segment)
    }

    fn origin_at(origins: &Origins, word: usize) -> Option<u64> {
        origins
            .iter()
            .flat_map(|seg| seg.iter())
            .find(|&&(w, _)| w == word)
            .map(|&(_, ip)| ip)
    }

    /// The flush a patched function needs: the entry points the range names are
    /// gone, and everything outside it still translates for free.
    #[test]
    fn dropping_a_range_keeps_what_is_outside_it() {
        let (mut translated, mut origins, mut segment) = fixture(&[0x1000, 0x1010, 0x1020, 0x2000]);
        let mut dropped =
            drop_translations(&mut translated, &mut origins, &mut segment, 0x1010, 0x1030);
        dropped.sort_unstable();
        assert_eq!(dropped, [0x1010, 0x1020]);
        assert_eq!(translated.len(), 2);
        assert!(translated.contains_key(&0x1000));
        assert!(translated.contains_key(&0x2000));
        // The words themselves stay in the cache, so their `origins` entries are
        // the only route back from a fault address: a dropped one must not
        // resolve to a guest instruction the engine no longer holds.
        assert_eq!(origin_at(&origins, 2), None);
        assert_eq!(origin_at(&origins, 4), None);
        assert_eq!(origin_at(&origins, 0), Some(0x1000));
        assert_eq!(origin_at(&origins, 6), Some(0x2000));
        // `recycle` walks these lists: an address left in one would drop the
        // *live* translation of the next incarnation of that address.
        assert_eq!(segment, [vec![0x1000], vec![0x2000]]);
    }

    /// An instruction that emits no words leaves its address on the word the
    /// next one owns, so dropping it must not take the survivor's origin.
    #[test]
    fn a_shared_word_keeps_the_origin_of_the_address_that_owns_it() {
        let mut translated = Translated::new();
        translated.insert(0x1000, (0, 2));
        translated.insert(0x1001, (0, 1));
        let mut origins = vec![vec![(0, 0x1001)]];
        let mut segment = vec![vec![0x1000, 0x1001]];
        let dropped =
            drop_translations(&mut translated, &mut origins, &mut segment, 0x1000, 0x1001);
        // Half-open, so the address at `end` is not in the drop.
        assert_eq!(dropped, [0x1000]);
        assert_eq!(origin_at(&origins, 0), Some(0x1001));
        assert_eq!(segment, [vec![0x1001]]);
    }

    /// A `MEM_DECOMMIT` names pages, and a range that ends inside one takes it.
    #[test]
    fn a_decommit_names_whole_pages() {
        assert_eq!(decommit_span(0x1010, 0x20), Some((0x1000, 0x1000)));
        assert_eq!(decommit_span(0x1ff0, 0x20), Some((0x1000, 0x2000)));
        assert_eq!(decommit_span(0x2000, 0x1000), Some((0x2000, 0x1000)));
        assert_eq!(decommit_span(0x2000, 0), None);
    }

    /// The `VirtualProtect` trigger: only a protect that takes execute away
    /// drops translations, which is what the JIT does and what makes the patching
    /// sequence (drop execute, write, re-add execute, flush) work.
    #[test]
    fn only_a_protect_that_loses_execute_drops_translations() {
        // PAGE_EXECUTE_READWRITE and PAGE_EXECUTE_READ keep execute.
        assert!(!loses_execute(0x40));
        assert!(!loses_execute(0x20));
        // PAGE_READWRITE, PAGE_READONLY, PAGE_NOACCESS.
        assert!(loses_execute(0x04));
        assert!(loses_execute(0x02));
        assert!(loses_execute(0x01));
        // Unsupported values, as the JIT's `allows_execute(u32)` treated them.
        assert!(loses_execute(0x1234));
        assert!(loses_execute(0));
    }
}
