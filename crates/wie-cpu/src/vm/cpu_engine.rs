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
//! `PF` and `AF` are not maintained (the translator computes them on demand and
//! the fallback is per-instruction), and the 32 MiB code cache stops the run
//! when it fills rather than evicting.
//!
//! # Self-modifying code
//!
//! Every page a translated unit's instructions were read from is read-only in
//! stage 1 whatever its protection ([`super::mirror::Mirror::mark_code`]) — the
//! pages of the unit's *bytes*, which may include a page after the last
//! instruction's address — so a store to any of them faults, the engine drops
//! the units that overlap it (`VmCpu::fault_in`), and the store then runs
//! against the bytes the guest has. That is x86-64's contract, and it is why
//! nothing here relies on the guest calling `FlushInstructionCache`: V8's
//! `FlushICache` is a no-op on x86-64, and a JIT patches a page it is still
//! executing from without even a `VirtualProtect`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use super::codemap::{CodeMap, Write};
use super::counters::{Lost, TranslationCounters};
use crate::a64::{
    EXIT_DIVIDE, EXIT_INVALID_ACCESS, EXIT_LOOKUP, EXIT_TRAP, EXIT_UNSUPPORTED, TRAP_BREAKPOINT,
    TRAP_STACK_BUFFER_OVERRUN, decode_divide, decode_invalid_access, decode_trap, table_slot,
    translate_shared,
};
use crate::activity::{self, Activity};
use crate::exec::HookWindow;
use crate::iced_cpu::IcedCpu;
use crate::mem::{GuestMemory, GuestRegion, MemoryBasicInformation};
use crate::{
    CodeHookOutcome, CpuEngine, CpuError, CpuStats, InvalidMemoryAccess, RunUntilHook, RwxPerms,
    ThreadContext, VmStats, exception_code,
};

use iced_x86::{Decoder, DecoderOptions, FlowControl, Mnemonic, OpKind, Register};

use super::hv::{CodeDrop, Exit, Parked, Vm, VmShared};
use super::store::Template;

/// How far from the page of a miss one unit reaches. A branch beyond this
/// window is looked up when taken.
const CODE_WINDOW: u64 = 1 << 20;
/// Units are bounded by the translator, not by this; the cap only stops a
/// pathological run from filling the cache without an exit.
const UNIT_BUDGET: usize = 100_000_000;
/// How many times [`VmCpu::host_address`] retranslates an address whose bytes a
/// peer thread rewrote while it was being translated.
const TRANSLATE_ATTEMPTS: usize = 4;

pub struct VmCpu {
    pub(crate) vm: Vm,
    mem: Arc<RwLock<GuestMemory>>,
    /// The interpreter, on the same memory — the fallback for instructions the
    /// translator refuses, and the oracle for everything else.
    iced: IcedCpu,
    /// Where every translation lives and every direct branch into one, plus the
    /// trampolines that outlive the words they were pointed at. Everything the
    /// cache knows, in one place: [`CodeMap`] returns the words to write, so a
    /// recycle or a range drop is testable without a VM.
    pub(super) map: CodeMap,
    /// The guest pages the unit being translated is read from.
    code: CodePages,
    /// Words the vCPU's code cache holds, so a unit that could never fit it is
    /// refused rather than translated forever.
    limit: usize,
    /// Times the whole cache was dropped, for `WIE_VM_STATS`.
    pub(crate) evictions: u64,
    /// Units translated since this engine opened. Not reset by
    /// [`Self::evict`], unlike a segment's resident ones: it is the count of
    /// translation work done, not of what the cache happens to hold.
    pub translations: u64,
    rip: u64,
    hooks: Option<HookWindow>,
    /// Units translated, for the harness and for cost accounting.
    pub units: u64,
    /// Fallback mnemonics, when `WIE_VM_STATS` is set: the coverage work queue
    /// ordered by what guests actually execute.
    pub(crate) unsupported: HashMap<String, u64>,
    /// The store, and the page it wrote, last re-entered after a
    /// self-modifying-code fault. The same pair faulting again means the
    /// store's own re-translation protected that page again, so the
    /// interpreter runs it instead of looping.
    smc_reentry: Option<(u64, u64)>,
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
    /// entered at, and everything the vCPU was standing on, from
    /// [`Vm::park_slice`]. The next leg of the *same* guest address resumes
    /// there — inside the unit, past everything it had already executed, and
    /// with the translator's scratch it was holding; anything else drops it.
    slice: Option<Slice>,
    /// A whole-cache rewind a guest run asked for while a slice was parked.
    /// The words it would hand out are the ones the parked vCPU resumes inside,
    /// so it waits for the next entry that is not a resume: an entry, unlike a
    /// park, is at a unit boundary, where nothing is running out of the cache.
    rewind_pending: bool,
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
    /// Slice deadlines that ran out mid-run, for `WIE_VM_STATS`.
    pub(crate) slices: u64,
    /// Why each guest run ended, for `WIE_VM_STATS`: translated code or the
    /// host boundary.
    pub(crate) legs: crate::vm::Legs,
    /// The addresses the hook stops land on — the API mix, by stop count.
    pub(crate) hot_stops: Option<crate::vm::HotUnits>,
    /// The session's translation counters and the unit addresses this engine
    /// has translated so far; `None` without a profile.
    counters: Option<(Arc<TranslationCounters>, foldhash::HashSet<u64>)>,
    /// Which guest addresses the unit entries land on, for `WIE_VM_STATS`; the
    /// only profiler for code inside the hypervisor. `None` unless the switch
    /// is set.
    pub(crate) hot: Option<crate::vm::HotUnits>,
}

/// Host register the translator keeps `PF`/`AF` in (`translate::FLAGS`).
const SHADOW_FLAGS: u32 = 20;
/// Host register holding the guest's segment base (`translate::SEG`).
const SEGMENT_BASE: u32 = 22;

fn cache_limit(vm: &Vm) -> usize {
    vm.code_capacity()
}

fn watch() -> Option<u32> {
    None
}

pub(crate) fn stats() -> bool {
    false
}

fn regs_dump() -> bool {
    false
}

fn watch_mem() -> Option<u64> {
    None
}

fn trace() -> bool {
    false
}

/// 10 ms preemption slice so guest timers/pump stay responsive.
fn preemption_slice() -> Option<u64> {
    Some(10)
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
/// [`crate::mem::protect::PageProtect::allows_execute`] answers `false` for
/// everything outside the supported set, and that is the behaviour being
/// mirrored.
fn loses_execute(protect: u32) -> bool {
    crate::mem::protect::PageProtect::from_win32(protect).is_none_or(|p| !p.allows_execute())
}

/// Whether `old` let the guest write the range, which makes the range's
/// translations stale once it does not.
///
/// The write bit of the *old* protection is the half of the
/// self-modifying-code question `loses_execute` cannot see: a guest patches its
/// code while the range is writable and then protects it back — `RWX -> RX` to
/// keep execute throughout, `RW -> RX` for the classic `VirtualProtect` dance —
/// and x86-64 promises the new bytes run with no `FlushInstructionCache` in
/// between. Masking is enough and modifiers never have to be stripped:
/// `PAGE_GUARD`, `PAGE_NOCACHE` and `PAGE_WRITECOMBINE` share no bit with the
/// four writable `PAGE_*` values. A value that is no protection at all reads as
/// writable, which is the safe answer: dropping translations when in doubt is
/// never wrong.
fn was_writable(protect: u32) -> bool {
    use crate::mem::protect::{PAGE_EXECUTE_READWRITE, PAGE_READWRITE};
    /// `PAGE_WRITECOPY` and `PAGE_EXECUTE_WRITECOPY`: the copy-on-write pair,
    /// writable as far as the guest can tell, which [`crate::mem::protect`]
    /// cannot name because `PageProtect` has no variant for them.
    const WRITECOPY: u32 = 0x08 | 0x80;
    protect & (PAGE_READWRITE | PAGE_EXECUTE_READWRITE | WRITECOPY) != 0
}

/// The generation this engine may record as seen after publishing event `own`.
///
/// Its own event needs no catch-up — the drop that published it already applied
/// it — so `seen` may move past that one. It may not move past anything else:
/// settling on the current generation instead swallows every event a peer
/// published in between, and a swallowed drop is one nobody ever applies.
fn seen_after_publish(seen: u64, own: u64) -> u64 {
    if seen + 1 == own { own } else { seen }
}

/// Copies of the guest code pages one unit is being translated from.
///
/// Several, because discovery follows branches from page to page and back.
#[derive(Default)]
struct CodePages {
    pages: Vec<(u64, Box<[u8; 4096]>)>,
    /// Pages of `pages` that are filled in; the rest are spare buffers.
    used: usize,
    /// The next page to replace once all [`Self::MOST`] are used.
    next: usize,
}

impl CodePages {
    const MOST: usize = 8;

    fn clear(&mut self) {
        (self.used, self.next) = (0, 0);
    }

    /// The copy of `page`, made with `load` if there is none. `None` when `load`
    /// says there is no code there.
    fn page(
        &mut self,
        page: u64,
        load: impl FnOnce(u64, &mut [u8; 4096]) -> Result<bool, CpuError>,
    ) -> Result<Option<&[u8; 4096]>, CpuError> {
        let held = self.pages.iter().take(self.used).position(|p| p.0 == page);
        let at = match held {
            Some(at) => at,
            None => {
                let at = if self.used < Self::MOST {
                    self.used
                } else {
                    self.next
                };
                if at == self.pages.len() {
                    self.pages.push((0, Box::new([0; 4096])));
                }
                // No page address is odd: the slot names nothing if `load` fails.
                self.pages[at].0 = 1;
                if !load(page, &mut self.pages[at].1)? {
                    return Ok(None);
                }
                self.pages[at].0 = page;
                self.used = self.used.max(at + 1);
                self.next = (at + 1) % Self::MOST;
                at
            }
        };
        Ok(Some(&self.pages[at].1))
    }

    /// The bytes at `ip`, up to 15, running into the next page if it holds code.
    fn fetch(
        &mut self,
        ip: u64,
        out: &mut [u8; 15],
        mut load: impl FnMut(u64, &mut [u8; 4096]) -> Result<bool, CpuError>,
    ) -> Result<usize, CpuError> {
        let page = ip & !(crate::mem::PAGE_SIZE - 1);
        let Some(bytes) = self.page(page, &mut load)? else {
            return Ok(0);
        };
        let from = &bytes[(ip - page) as usize..];
        // Nearly every one, and a copy of a constant length is no call.
        if let Some(whole) = from.first_chunk() {
            *out = *whole;
            return Ok(out.len());
        }
        let head = from.len().min(out.len());
        out[..head].copy_from_slice(&from[..head]);
        let tail = out.len() - head;
        match self.page(page.wrapping_add(crate::mem::PAGE_SIZE), &mut load)? {
            Some(bytes) => out[head..].copy_from_slice(&bytes[..tail]),
            None => return Ok(head),
        }
        Ok(out.len())
    }
}

/// Where a translation landed: the host address to enter it at, and the guest
/// bytes `[first, end)` its instructions were read from — `None` when the address
/// already had a translation, which is the case a concurrent write cannot make
/// stale.
struct Placed {
    host: u64,
    span: Option<(u64, u64)>,
}

/// A guest run a slice deadline cut mid-unit, kept for the next leg of the same
/// guest address.
struct Slice {
    /// The guest `rip` the cut leg was entered at.
    entered: u64,
    /// The vCPU's parked state: `pc`, `PSTATE` and the translator's scratch.
    parked: Parked,
}

/// What the engine has to do about a data abort.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Staged {
    /// Not stage 1's to answer: the guest takes the fault, or a misaligned
    /// atomic falls back to the interpreter.
    Refused,
    /// Stage 1 allows the access now: run the instruction again where it is.
    Retry,
    /// A store to a page that held translated code, which is now unprotected
    /// and has none. The store is the guest's and has not retired: `guest` is
    /// the instruction to run against the bytes that are there now, `page` the
    /// page it writes.
    Store { guest: u64, page: u64 },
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

    /// Open the VM backend for a new guest session.
    ///
    /// Requires the `com.apple.security.hypervisor` entitlement. The VM itself
    /// is the process's, created on first use and shared with every guest child
    /// after it ([`crate::vm::space`]); what this opens is a session — a span of
    /// guest-physical addresses with stage-1 tables of its own.
    ///
    /// # Errors
    /// Hypervisor.framework refused the VM (almost always the entitlement), or
    /// every guest-physical span is in use.
    pub fn open() -> Result<Self, String> {
        let vm = Vm::new()?;
        let iced = IcedCpu::open_x86_64();
        let mem = Arc::clone(iced.guest_mem_arc());
        Self::with_vm(vm, mem)
    }

    /// Join the session `shared` belongs to, on the calling thread, over the
    /// guest memory the process already has.
    ///
    /// This is what a guest thread runs on: the memory, the page tables and the
    /// per-slot regions are the session's, and the code cache slot, the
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

    fn with_vm(mut vm: Vm, mem: Arc<RwLock<GuestMemory>>) -> Result<Self, String> {
        vm.set_gpr(SEGMENT_BASE, crate::GS_BASE)?;
        let limit = cache_limit(&vm);
        let code_seen = vm.code_generation();
        vm.set_code_seen(code_seen);
        let counters = vm.shared_arc().counters.clone().map(|counters| {
            counters.engine();
            (counters, foldhash::HashSet::default())
        });
        let cpu = Self {
            vm,
            iced: IcedCpu::new_standalone_with_mem(Arc::clone(&mem)),
            mem,
            map: CodeMap::new(limit),
            code: CodePages::default(),
            limit,
            evictions: 0,
            translations: 0,
            rip: 0,
            hooks: None,
            units: 0,
            unsupported: HashMap::new(),
            smc_reentry: None,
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
            rewind_pending: false,
            slice_live: false,
            shadow_dirty: false,
            slices: 0,
            counters,
            legs: crate::vm::Legs::new(),
            hot_stops: stats().then(|| crate::vm::HotUnits::new("stops")),
            hot: stats().then(|| crate::vm::HotUnits::new("units")),
        };
        Ok(cpu)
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
        self.map.origin(word)
    }

    /// A guest access that stage 1 refused for good, reported as iced reports
    /// it: `rip` at the instruction, the size of its operand.
    ///
    /// The `[FAULT]` line this produces carries the address and the access, and
    /// neither says which abort the vCPU actually took: a stage-1 permission
    /// fault, a stage-2 translation fault on a page `GuestMemory` does not map,
    /// and an abort whose status was not one stage 1 answers all arrive here as
    /// "access violation at `far`". The syndrome is the only evidence that
    /// separates them, so it is logged once, here, where the fault is.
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
        tracing::error!(
            syndrome = format_args!("{syndrome:#x}"),
            // `EC`: 0x24/0x25 is a data abort from a lower EL.
            ec = format_args!("{:#x}", syndrome >> 26),
            // `DFSC`: the low six bits — 0b0001xx stage-1 translation,
            // 0b0010xx stage-2 translation, 0b0011xx permission, 0b10xxxx the
            // alignment/SError cases `fault_in` never answers.
            dfsc = format_args!("{:#x}", syndrome & 0x3f),
            isv = (syndrome >> 24) & 1,
            sas = (syndrome >> 22) & 0b11,
            srt = (syndrome >> 16) & 0b1_1111,
            pc = format_args!("{pc:#x}"),
            guest = format_args!("{:#x}", self.origin(pc).unwrap_or(0)),
            far = format_args!("{far:#x}"),
            size,
            write = access_type(syndrome) == 1,
            "vm: guest data abort refused"
        );
        // A refusal that is not a data abort has no status to read, and `FAR` is
        // UNKNOWN for it — the `far` above is whatever the last abort left. The
        // instruction the host rejected is then the only evidence, and it is the
        // one thing that separates a translator bug (an encoding the CPU does
        // not implement, which raises `EC` 0 "unknown reason") from execution
        // that ran into memory that is not code.
        if !matches!(syndrome >> 26, 0x24 | 0x25) {
            let mut around = [0_u32; 6];
            let at = self.code_around(pc, &mut around);
            tracing::error!(
                ec = format_args!("{:#x}", syndrome >> 26),
                iss = format_args!("{:#x}", syndrome & 0x01ff_ffff),
                pc = format_args!("{pc:#x}"),
                guest = format_args!("{:#x}", self.origin(pc).unwrap_or(0)),
                // Index into `around` of the word at `pc`; `None` when `pc` is
                // not in this vCPU's code cache.
                at = format_args!("{at:?}"),
                around = format_args!("{around:08x?}"),
                "vm: refused exception is not a data abort; the instruction there"
            );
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

    /// The code-cache words around host address `pc` into `out`, and which of
    /// them `pc` is. `None` when `pc` is not in this vCPU's cache — an exception
    /// taken somewhere other than translated code.
    fn code_around(&mut self, pc: u64, out: &mut [u32; 6]) -> Option<usize> {
        let word = usize::try_from(pc.checked_sub(self.vm.code_address(0))?).ok()? / 4;
        let capacity = self.vm.code_capacity();
        if word >= capacity {
            return None;
        }
        // Two words back as well as the one at `pc`: an off-by-one in the
        // emitted sequence reads better as the words leading up to it.
        let start = word.saturating_sub(2);
        let count = (capacity - start).min(out.len());
        self.vm
            .read_code(self.vm.code_offset(start), out.get_mut(..count)?);
        Some(word - start)
    }

    /// Answer a data abort from `GuestMemory` and the page tables, and drop
    /// what a self-modifying store makes stale.
    ///
    /// The syndrome is parsed here and not in [`super::mirror::Mirror::fault_in`]
    /// because the abort is the engine's exit, not the mirror's; past the parse,
    /// stage 1 decides ([`super::mirror::Fault`]).
    fn fault_in(&mut self, syndrome: u64, far: u64, pc: u64) -> Result<Staged, CpuError> {
        // `EC` 0x24/0x25 is a data abort; of the status codes only translation
        // (0b0001xx) and permission (0b0011xx) faults are stage 1's to answer.
        if !matches!(syndrome >> 26, 0x24 | 0x25) || !matches!(syndrome & 0x3c, 0x04 | 0x0c) {
            return Ok(Staged::Refused);
        }
        let staged = {
            let mem = Arc::clone(&self.mem);
            let guest = lock_rd(&mem);
            // The mirror belongs to the machine, not to this vCPU. `shared` is a
            // local clone so the guard does not borrow `self.vm`, which the
            // mapping needs mutably — and the lock order is `GuestMemory` then
            // the page tables, the same one `sync_pages` takes.
            let shared = self.vm.shared_arc();
            let mut mirror = shared.mirror();
            mirror
                .fault_in(&mut self.vm, &guest, far, access_type(syndrome) == 1)
                .map_err(|e| Self::error("stage 1", e))?
        };
        let page = match staged {
            super::mirror::Fault::Refused => return Ok(Staged::Refused),
            super::mirror::Fault::Retry => return Ok(Staged::Retry),
            super::mirror::Fault::CodeWritten(page) => page,
        };
        // Self-modifying code, and the only translation drop that happens with a
        // unit half-run. The guest instruction behind `pc` is read *before* the
        // drop, because dropping the page takes its `origins` entries with it.
        let guest = self.origin(pc);
        self.drop_unmarked(page);
        match guest {
            Some(guest) => Ok(Staged::Store { guest, page }),
            // A store always emits words and `origins` names one per word, so
            // this is the shape of "cannot happen" — and resuming at the store
            // is still better than losing it.
            None => Ok(Staged::Retry),
        }
    }

    /// Take the write permission away from a page whose bytes are about to be
    /// translated, so a guest store there faults instead of silently
    /// invalidating the translation ([`super::mirror::Mirror::mark_code`]).
    ///
    /// When the page did lose its write permission, peers that are inside guest
    /// code are made to flush before this returns: the caller is about to read
    /// the page's bytes, and a peer's cached writable entry would let a store
    /// land after that read without faulting.
    fn mark_code(vm: &mut Vm, page: u64) -> Result<(), CpuError> {
        let shared = vm.shared_arc();
        let changed = shared
            .mirror()
            .mark_code(vm, page, crate::mem::PAGE_SIZE)
            .map_err(|e| Self::error("stage 1", e))?;
        if changed {
            vm.shoot_down_peers();
        }
        Ok(())
    }

    /// After the interpreter stored to `page` from the host, drop the
    /// translations a peer made of it in the meantime
    /// ([`super::mirror::Mirror::reclaim_code`]).
    fn reclaim_code(&mut self, page: u64) -> Result<(), CpuError> {
        let shared = self.vm.shared_arc();
        let marked = shared
            .mirror()
            .reclaim_code(&mut self.vm, page)
            .map_err(|e| Self::error("stage 1", e))?;
        if marked {
            self.drop_unmarked(page);
        }
        Ok(())
    }

    /// Drop the translations of a page the mirror just took the mark from.
    fn drop_unmarked(&mut self, page: u64) {
        self.drop_range(page, crate::mem::PAGE_SIZE);
        self.vm.shared_arc().mirror().drop_published(page);
    }

    /// Whether `guest` may be executed.
    ///
    /// When not, the fetch failed. iced reports a failed fetch as an
    /// `InvalidMemoryAccess`, never as an engine error, and the runtime leans
    /// on that — a worker thread that returns into the fake-API window (or to
    /// 0) exits through that path, so an `Err` here fails a run the
    /// interpreter finishes.
    ///
    /// The reason comes back with the verdict because a refusal here becomes a
    /// guest `#PF` at `rip` ([`Self::unreadable`]), and the runtime's re-probe of
    /// that fault reads the page rather than fetching it: a page that reads back
    /// fine says nothing about why the *fetch* was refused.
    fn executable(&self, guest: u64) -> Result<(), CpuError> {
        match lock_rd(&self.mem).fetch_into(guest, &mut [0_u8; 1]) {
            Ok(0) => Err(CpuError::Message(format!("no byte to fetch at {guest:#x}"))),
            Ok(_) => Ok(()),
            Err(e) => Err(e),
        }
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
        self.vm
            .gpr(17)
            .is_ok_and(|guest| self.executable(guest).is_ok())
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

    /// Fill `bytes` with the code page `page` for [`CodePages`], marked before it
    /// is copied; [`Self::translate_unit`] says why in that order.
    fn load_code_page(
        vm: &mut Vm,
        mem: &RwLock<GuestMemory>,
        page: u64,
        bytes: &mut [u8; 4096],
    ) -> Result<bool, CpuError> {
        // Asked first, so a branch into data does not protect the data.
        if lock_rd(mem).fetch_into(page, &mut [0_u8; 1]).is_err() {
            return Ok(false);
        }
        Self::mark_code(vm, page)?;
        Ok(lock_rd(mem).fetch_exec_page(page, bytes))
    }

    /// The unit the session's store has for `guest`, if the guest still has the
    /// bytes it was decoded from.
    ///
    /// The pages are marked and copied as [`Self::translate_unit`] does, and for
    /// the same reasons: a unit whose bytes compare equal in those copies is as
    /// current as one translated from them.
    fn recall(&mut self, guest: u64) -> Result<Option<Arc<Template>>, CpuError> {
        let found = self.vm.shared_arc().store.get(guest);
        let Self { vm, mem, code, .. } = self;
        code.clear();
        let same = match &found {
            Some(unit) => unit.matches(|at, piece| {
                let page = at & !(crate::mem::PAGE_SIZE - 1);
                let from = (at - page) as usize;
                let now = code.page(page, |page, bytes| {
                    Self::load_code_page(vm, mem, page, bytes)
                })?;
                Ok(now.and_then(|now| now.get(from..from + piece.len())) == Some(piece))
            })?,
            None => false,
        };
        if let Some((counters, _)) = &self.counters {
            counters.looked_up(found.is_some() && !same);
        }
        Ok(found.filter(|_| same))
    }

    /// Translate the unit at `guest`, for this vCPU and any other.
    ///
    /// Every page is write-protected *before* it is copied, and the copies last
    /// for this one unit. That is what keeps them current:
    /// - a guest store after the copy faults, and the fault publishes a code
    ///   drop: either [`Self::host_address`] sees the generation move and
    ///   translates again, or the next [`Self::catch_up`] drops the unit. A
    ///   store before the protection is in the bytes copied;
    /// - a free, a remap or a `VirtualProtect` of the page checks for translated
    ///   code after changing the memory ([`Self::drop_if_code`]). The page is
    ///   marked before it is copied, so a copy of the old bytes is always seen
    ///   there and dropped the same way;
    /// - a write the host makes on the guest's behalf is not trapped, so a copy
    ///   kept for the *next* unit would hide it. Re-copying a page per unit costs
    ///   far less than the unit's translation, and avoids the question;
    /// - pages belong to one engine and one [`GuestMemory`], so sessions with
    ///   different address spaces never share one.
    ///
    /// The `GuestMemory` lock is taken per page, never across the translation,
    /// or every `VirtualAlloc`/`VirtualFree` would wait behind it.
    fn translate_unit(&mut self, guest: u64) -> Result<Template, CpuError> {
        let base = guest & !(crate::mem::PAGE_SIZE - 1);
        let Self {
            vm, map, mem, code, ..
        } = self;
        code.clear();
        let source = RefCell::new((vm, code, None));
        let fetch = |ip: u64, out: &mut [u8; 15]| {
            if ip.wrapping_sub(base) >= CODE_WINDOW {
                return 0;
            }
            let (vm, code, failed) = &mut *source.borrow_mut();
            match code.fetch(ip, out, |page, bytes| {
                Self::load_code_page(vm, mem, page, bytes)
            }) {
                Ok(got) => got,
                Err(e) => {
                    failed.get_or_insert(e);
                    0
                }
            }
        };
        let unit = translate_shared(&fetch, guest, &map.probe());
        if let Some(e) = source.into_inner().2 {
            return Err(e);
        }
        unit.map_err(|e| CpuError::Message(format!("vm: translate: {e}")))
            .and_then(|unit| {
                Template::new(guest, unit)
                    .ok_or_else(|| CpuError::Message(format!("vm: unit at {guest:#x} is too wide")))
            })
    }

    /// Drop every translation and rewind the cache.
    ///
    /// Only called from the host, with the guest stopped: on a lookup miss or a
    /// cache flush. Two things hold addresses that are about to be reused, so
    /// both are cleared as well — the inline lookup table, whose published
    /// slots would otherwise point a matching tag at a reused word, and the
    /// shadow return stack, whose pairs hold host addresses of translations
    /// that no longer exist.
    ///
    /// A parked slice keeps it out: rewinding hands out the words the vCPU
    /// resumes *inside*, between two host words of a guest instruction, and
    /// there is no boundary to restart it from. The drop is deferred instead,
    /// to the next entry that is not a resume ([`Self::apply_pending_rewind`]).
    fn evict(&mut self) -> Result<(), CpuError> {
        if self.slice.is_some() {
            self.rewind_pending = true;
            return Ok(());
        }
        if trace() {
            // A guest whose working set does not fit thrashes here, one
            // re-translation per unit, and this is the only sign of it.
            eprintln!(
                "[vm] evict {} words, {} units, {} evictions so far",
                self.map.words(),
                self.units,
                self.evictions
            );
        }
        self.count_lost(Lost::Everything);
        self.map.evict();
        self.units = 0;
        self.evictions += 1;
        self.vm.reset_table();
        self.vm
            .reset_shadow_stack()
            .map_err(|e| CpuError::Message(format!("vm: reset shadow stack: {e}")))
    }

    fn count_lost(&self, what: Lost) {
        if let Some((counters, _)) = &self.counters {
            counters.lost(what);
        }
    }

    /// A whole-cache rewind [`Self::evict`] deferred because a slice was parked
    /// when it was asked for.
    ///
    /// Called at every entry that is not a resume — a unit boundary, where
    /// nothing stands inside the words being handed back.
    fn apply_pending_rewind(&mut self) -> Result<(), CpuError> {
        if std::mem::take(&mut self.rewind_pending) {
            self.evict()?;
        }
        Ok(())
    }

    /// Recycle the segment after the one being filled.
    ///
    /// Only called from the host, with the guest stopped. The reused words
    /// break the same holders as [`Self::evict`] does, but only for what points
    /// into that segment: the lookup slots of the guest addresses it held, the
    /// direct branches into them ([`CodeMap::recycle_segment`] points those at a
    /// trampoline, so a surviving caller keeps working), and the shadow return
    /// stack, whose pairs cannot be attributed to a segment and so are dropped
    /// whole. Everything translated into the other segments stays.
    fn recycle(&mut self) -> Result<(), CpuError> {
        let next = self.map.recycling();
        let Some((recycled, writes)) = self.map.recycle_segment(next) else {
            // Every trampoline is in use: the cache cannot be repaired one
            // address at a time, so drop it whole rather than leave a branch
            // pointing into words that are about to be reused.
            return self.evict();
        };
        self.write_all(&writes);
        if trace() {
            eprintln!(
                "[vm] recycle segment {next}: {} entries dropped, {} resident, {} so far",
                recycled.len(),
                self.map.resident(),
                self.evictions
            );
        }
        for ip in &recycled {
            self.vm.set_table_slot(table_slot(*ip), u64::MAX, 0);
        }
        self.count_lost(Lost::Segment);
        self.evictions += 1;
        self.vm
            .reset_shadow_stack()
            .map_err(|e| CpuError::Message(format!("vm: reset shadow stack: {e}")))
    }

    /// Write the words a [`CodeMap`] edit asks for, each flushed so the vCPU
    /// fetches them.
    fn write_all(&mut self, writes: &[Write]) {
        for write in writes {
            self.vm
                .write_code(self.vm.code_offset(write.at), &write.words);
        }
    }

    /// Drop the translations of the guest bytes `[addr, addr + len)`, so the next
    /// execution of them reads the bytes the guest now has.
    ///
    /// The range names the bytes that changed, and every unit that translated one
    /// of them goes whole (see [`CodeMap::drop_translations`]): the rest of a unit
    /// is the same body of words, compiled from the bytes it shares — including
    /// the bytes of a unit that starts outside the range and runs into it. Each of
    /// those addresses loses its published lookup slot with its map entry.
    ///
    /// The words they occupy are *not* recycled: the cache is a bump allocator
    /// and only [`Self::evict`] rewinds it, which is what lets a unit
    /// that is half-run finish in its own words. Dropping a range instead of everything is what makes a guest that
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
                self.map.resident()
            );
        }
        self.publish_invalidation(CodeDrop::Ranges(vec![(addr, end)]));
    }

    /// [`Self::drop_range`], unless no page of the range was ever translated.
    ///
    /// For a caller that has *already* changed the memory. A translation marks
    /// its pages in the mirror before it copies their bytes, and a mark that goes
    /// still counts until the drop that goes with it is published. So without
    /// one no engine keeps a translation of these bytes, and one that starts now
    /// reads the new ones.
    /// Most frees and protects are of data, and each publish stops every peer.
    fn drop_if_code(&mut self, addr: u64, len: u64) {
        if self.vm.shared_arc().mirror().holds_code(addr, len) {
            self.drop_range(addr, len);
        }
    }

    /// Take the units that translated one of the bytes of `[addr, end)` out of
    /// this engine's maps, and every published lookup slot of theirs with them.
    ///
    /// A published slot is how an indirect branch reaches a translation
    /// without this engine's map being consulted, so it goes with the map
    /// entry — the same reasoning as `recycle`, and `u64::MAX` is the empty
    /// tag `reset_table` writes. The drop reports every address it took,
    /// including the ones outside `[addr, end)` whose unit overlapped it: their
    /// slots are how the stale words used to be reached.
    fn drop_guest_range(&mut self, addr: u64, end: u64) -> Vec<u64> {
        // A surviving unit may hold a direct `b`/`bl` into what went; the map
        // points each of those at a trampoline for the address, so the caller
        // stays valid and the next execution of it looks the target up and
        // translates it again. Only an exhausted trampoline region falls back to
        // dropping the cache.
        let units = self.map.units();
        let Some((dropped, writes)) = self.map.drop_range(addr, end) else {
            self.evict().ok();
            return Vec::new();
        };
        // A call out of a dropped unit left its host return address on the
        // shadow stack, which is a way back into the stale words.
        if self.map.units() != units
            && let Err(e) = self.vm.void_shadow_pairs()
        {
            tracing::warn!(error = %e, "vm: could not void the shadow stack");
        }
        self.write_all(&writes);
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
        let generation = self.vm.publish_code_drop(drop);
        // Only our own event, and only when nothing else is unseen: see
        // [`seen_after_publish`].
        self.code_seen = seen_after_publish(self.code_seen, generation);
        self.vm.set_code_seen(self.code_seen);
        self.vm.wait_code_drop(generation);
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
    /// [`Self::evict`], which is never wrong; the return value says that
    /// happened, because the words of the unit in flight are then about to be
    /// handed out to new translations and may not be resumed.
    fn catch_up(&mut self) -> Result<bool, CpuError> {
        let now = self.vm.code_generation();
        if now == self.code_seen {
            return Ok(false);
        }
        let seen = self.code_seen;
        self.code_seen = now;
        self.vm.set_code_seen(now);
        let events = match self.vm.code_drops_since(seen) {
            Some(events) => events,
            None => {
                self.count_lost(Lost::LogOverrun);
                self.evict()?;
                return Ok(true);
            }
        };
        if trace() {
            eprintln!(
                "[vm] {} peer invalidation event(s) since generation {seen}",
                events.len()
            );
        }
        let mut all = false;
        for (_, drop) in events {
            match drop {
                CodeDrop::All => {
                    self.evict()?;
                    all = true;
                }
                CodeDrop::Ranges(ranges) => {
                    for (addr, end) in ranges {
                        self.drop_guest_range(addr, end);
                    }
                }
            }
        }
        Ok(all)
    }

    /// The guest span a free gives back, read before the VAD forgets it.
    ///
    /// A `MEM_RELEASE` names its base and takes the whole allocation, a
    /// `MEM_DECOMMIT` names pages.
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
        // A translation reads the guest's bytes and installs words, and a peer
        // thread can rewrite those bytes in between — the drop that says so is
        // published before the store retires, so a generation that moved under
        // this translation means the words just placed describe bytes the guest
        // no longer has. They are dropped and the address translated again.
        // Bounded: a guest that rewrites the address faster than it can be
        // translated settles for the last attempt, which the next unit entry's
        // `catch_up` then drops in its turn.
        for _ in 0..TRANSLATE_ATTEMPTS {
            let generation = self.vm.code_generation();
            let Some(placed) = self.translate_and_place(guest)? else {
                return Ok(None);
            };
            // No span means the address was translated while this looked:
            // nothing was installed here, so nothing here can be stale.
            let Some((first, end)) = placed.span else {
                return Ok(Some(placed.host));
            };
            if self.vm.code_generation() == generation {
                return Ok(Some(placed.host));
            }
            self.drop_guest_range(first, end);
        }
        // Every attempt lost the generation race, so the last translation was
        // dropped with the others and there is nothing to enter. The caller
        // does not take this as a guest fault for an executable page (see the
        // miss arm in `run_until_stop`); the line is here because the *rate* is
        // the only measure of how much churn this bound absorbs.
        tracing::debug!(
            "[vm] {TRANSLATE_ATTEMPTS} translations of {guest:#x} lost the code-generation race"
        );
        Ok(self
            .map
            .word_of(guest)
            .map(|word| self.vm.code_address(word)))
    }

    /// Translate the unit at `guest` and place it, returning its host address
    /// and the guest span its instructions live on.
    fn translate_and_place(&mut self, guest: u64) -> Result<Option<Placed>, CpuError> {
        if let Some(at) = self.map.word_of(guest) {
            return Ok(Some(Placed {
                host: self.vm.code_address(at),
                span: None,
            }));
        }
        let _translate = activity::enter(Activity::Translate);
        let begun = std::time::Instant::now();
        if let Err(reason) = self.executable(guest) {
            // The one path that turns "no translation" into a guest access
            // violation, and the reason is the only record of which layer refused
            // the fetch. `debug`, not `warn`: returning into the planted 0 return
            // address is how a thread exits, so this fires on the normal path too.
            tracing::debug!("[vm] no executable fetch at {guest:#x}: {reason}");
            return Ok(None);
        }
        if trace() {
            eprintln!("[vm] translate from {guest:#x}");
        }
        let recalled = self.recall(guest)?;
        let stored = recalled.is_some();
        let template = match recalled {
            Some(template) => template,
            None => {
                let mut template = self.translate_unit(guest)?;
                template.mark_image(|first, end| lock_rd(&self.mem).is_image(first, end));
                let template = Arc::new(template);
                self.vm.shared_arc().store.put(guest, &template);
                template
            }
        };
        if !self.map.fits(template.code().len()) {
            // Recycling is only worth it when a segment holds two of these
            // units: with one nearly a segment long, every new unit recycles
            // the one before it, nothing stays translated, and the guest pays
            // for a full translation at every entry — measured at 40 s against
            // 0.3 s for `cpp_threads` with a two-unit cache. A flush at least
            // keeps two units alive.
            if template.code().len() * 2 <= self.map.segment_size() {
                self.recycle()?;
            }
            if !self.map.fits(template.code().len()) {
                self.evict()?;
                if template.code().len() > self.limit {
                    return Err(CpuError::Message(format!(
                        "vm: a unit of {} words does not fit a {} word cache",
                        template.code().len(),
                        self.limit
                    )));
                }
            }
        }
        let at = self.map.words();
        if trace() {
            let list: Vec<String> = template
                .entries(at)
                .take(12)
                .map(|(ip, word)| format!("{ip:x}->{word}"))
                .collect();
            let code = template.code();
            eprintln!("[vm] entries {} words {}", list.join(" "), code.len());
            // A fault names a host address, so a small unit is the only way to
            // read the words that formed the address it faulted on.
            if code.len() <= 400 {
                let words: Vec<String> = code.iter().map(|w| format!("{w:08x}")).collect();
                eprintln!("[vm] code {}", words.join(" "));
            }
        }
        // The guest bytes these instructions were read from, `[first, end)`. The
        // unit's own span, not its entries: an instruction at the end of a page
        // decodes bytes on the next one, and those bytes are part of what these
        // words are made of.
        let code_span = template.span();
        debug_assert!(at.is_multiple_of(2), "the pool is aligned to the unit");
        let constants = template.constants(self.vm.table(), self.vm.ymm_hi_address());
        self.vm
            .write_unit(self.vm.code_offset(at), template.code(), constants);
        if let Some((counters, seen)) = self.counters.as_mut() {
            let first = seen.insert(guest);
            counters.translated(guest, first, template.instructions(), template.code().len());
        }
        let writes = self.map.insert(at, &template);
        self.write_all(&writes);
        self.units += 1;
        self.translations += 1;
        let word = self
            .map
            .word_of(guest)
            .ok_or_else(|| CpuError::Message(format!("vm: no translation for {guest:#x}")))?;
        let spent = u64::try_from(begun.elapsed().as_nanos()).unwrap_or(0);
        self.translate_ns += spent;
        activity::placed(stored, spent);
        // Sizing the maps visits every chunk of addresses.
        if self.translations.is_power_of_two() || self.translations.is_multiple_of(4096) {
            activity::cache_size(self.map.words() * 4, self.map.footprint());
        }
        if let Some((counters, _)) = &self.counters {
            counters.spent(spent, stored);
        }
        Ok(Some(Placed {
            host: self.vm.code_address(word),
            span: Some(code_span),
        }))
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

    /// One console line for every instruction the interpreter has to run: each
    /// one costs a VM exit, so any line here is a translator gap to close.
    fn report_fallback(&mut self, guest: u64) {
        let mut bytes = [0_u8; 15];
        let got = lock_rd(&self.mem)
            .fetch_into(guest, &mut bytes)
            .unwrap_or(0);
        let instr = Decoder::with_ip(64, &bytes, guest, DecoderOptions::NONE).decode();
        let encoding: Vec<String> = bytes
            .iter()
            .take(instr.len().min(got))
            .map(|byte| format!("{byte:02x}"))
            .collect();
        tracing::warn!(
            "[vm] interpreter fallback at {guest:#x}: {:?} [{}]",
            instr.code(),
            encoding.join(" ")
        );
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
    fn release_hw_context_if_scarce(&mut self) -> bool {
        if !crate::vm::hv::vcpu_pressure() {
            return false;
        }
        match self.vm.release_vcpu() {
            Ok(released) => released,
            Err(e) => {
                tracing::warn!(error = %e, "vm: could not give the vCPU back; keeping it");
                false
            }
        }
    }

    fn reclaim_hw_context(&mut self, wait: std::time::Duration) -> Result<bool, CpuError> {
        self.vm
            .reclaim_vcpu(wait)
            .map_err(|e| Self::error("reclaim vCPU", e))
    }

    fn mem_reclaim_host_maps(&mut self) -> usize {
        use std::sync::OnceLock;
        use std::sync::atomic::{AtomicU64, Ordering};
        /// Minimum spacing between two passes, in ms. One pass is two
        /// `mprotect`s per large arena (~3 ms for 2 GiB of address space), and
        /// the next host touch re-faults only the pages it needs.
        const INTERVAL_MS: u64 = 1000;
        static LAST_MS: AtomicU64 = AtomicU64::new(0);
        static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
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

    fn mem_map_image_file(
        &mut self,
        address: u64,
        size: usize,
        perms: RwxPerms,
        file: &std::fs::File,
    ) -> Result<bool, CpuError> {
        {
            let mem = Arc::clone(&self.mem);
            lock_wr(&mem).map_image_file(address, size, perms, file)?;
        }
        self.sync_usize(address, size)?;
        Ok(true)
    }

    fn mem_write(&mut self, address: u64, bytes: &[u8]) -> Result<(), CpuError> {
        lock_rd(&self.mem).write(address, bytes)
    }

    fn mem_atomic_swap_u32(&mut self, address: u64, value: u32) -> Result<u32, CpuError> {
        lock_rd(&self.mem).atomic_swap_u32(address, value)
    }

    fn mem_atomic_cas_u64(
        &mut self,
        address: u64,
        expected: u64,
        new: u64,
    ) -> Result<(bool, u64), CpuError> {
        lock_rd(&self.mem).atomic_cas_u64(address, expected, new)
    }

    fn mem_atomic_cas_u128(
        &mut self,
        address: u64,
        expected: u128,
        new: u128,
    ) -> Result<(bool, u128), CpuError> {
        lock_rd(&self.mem).atomic_cas_u128(address, expected, new)
    }

    fn mem_atomic_i32(
        &mut self,
        address: u64,
        op: &mut dyn FnMut(&std::sync::atomic::AtomicI32) -> i32,
    ) -> Result<i32, CpuError> {
        lock_rd(&self.mem).atomic_with_i32(address, op)
    }

    fn mem_atomic_i64(
        &mut self,
        address: u64,
        op: &mut dyn FnMut(&std::sync::atomic::AtomicI64) -> i64,
    ) -> Result<i64, CpuError> {
        lock_rd(&self.mem).atomic_with_i64(address, op)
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

    fn map_shared(
        &mut self,
        pages: &Arc<crate::SharedPages>,
        offset: u64,
        len: usize,
        protect: u32,
    ) -> Result<u64, CpuError> {
        let base = {
            let mem = Arc::clone(&self.mem);
            lock_wr(&mem).map_shared(pages, offset, len, protect)?
        };
        // Nothing is attached in stage 1 yet: the first guest touch of a view
        // faults, and the mirror attaches the arena's own host pages — the same
        // bytes every other view of the section maps.
        self.sync_usize(base, len)?;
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
            self.drop_if_code(base, len);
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
        // Two transitions leave translations stale and neither is announced by a
        // flush: taking execute away, and *ending* a writable range. The second
        // is the one x86-64 hides — a guest patches code while it could write
        // the page and then protects it back (`RWX -> RX`, `RW -> RX`), and no
        // `FlushInstructionCache` follows because none is needed there. A store
        // the guest makes to a page of translated code faults and is handled
        // where it happens (`fault_in`); this covers what never faults, a write
        // the host makes on the guest's behalf.
        if loses_execute(new_protect) || was_writable(old) {
            self.drop_if_code(addr, u64::try_from(size).unwrap_or(u64::MAX));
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
        // the flush. `size == 0` is the whole-cache form;
        // anything else names a range, and a guest that patches one page should
        // pay for one page. Dropping the map also takes the lookup table with it
        // (a slot would otherwise reach a translation this engine no longer
        // has), and the shadow stack only when the words themselves go.
        if size == 0 {
            self.drop_all()
        } else {
            self.drop_if_code(addr, u64::try_from(size).unwrap_or(u64::MAX));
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

    fn cpu_stats(&self) -> Option<CpuStats> {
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
            translations: self.translations,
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
            Some(slice) if slice.entered == begin => {
                self.vm
                    .resume_slice(&slice.parked)
                    .map_err(|e| Self::error("slice resume", e))?;
                true
            }
            _ => false,
        };
        if !resumed {
            // A rewind this engine was asked for while it had a slice parked:
            // the words it hands back are the ones that slice resumed inside,
            // and this is the first entry since that is not a resume.
            self.apply_pending_rewind()?;
        }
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
            let retired = self.map.instructions_at(rip).unwrap_or(1);
            if let Some(hot) = self.hot.as_mut() {
                hot.record(rip, retired);
            }
            if trace()
                && let Some(word) = self.map.word_of(rip)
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
            let fresh = !resumed && !resume_in_place;
            if resumed {
                resumed = false;
            } else if resume_in_place {
                resume_in_place = false;
            } else {
                // A peer thread patched or freed code since our last unit: drop
                // what this engine holds of it before looking anything up.
                self.apply_pending_rewind()?;
                self.catch_up()?;
                let Some(host) = self.lookup(rip)? else {
                    // A miss is the guest's to take only when the address is not
                    // executable: returning into the planted 0 return address,
                    // or into the fake-API window, is how a thread exits, and
                    // iced reports that as `InvalidMemory(Fetch)` at `rip`.
                    //
                    // An *executable* address with no translation is this
                    // engine's own hiccup, never a guest fault. The one path
                    // that produces it is `host_address` exhausting
                    // `TRANSLATE_ATTEMPTS`: the code generation is global, a
                    // peer's code drop bumps it for any page, and a thread that
                    // loses that race four times running has already dropped
                    // its own fresh translation by the time it gives up. The
                    // address is valid `.text` and the fetch just succeeded, so
                    // a `#PF` here kills a thread that did nothing wrong (the
                    // measured `[FAULT] … access=exec size=1 … reprobe=ok`).
                    // Run the one instruction in the interpreter instead — the
                    // same handling an instruction the translator refuses gets
                    // — and let the next entry translate again.
                    if self.executable(rip).is_ok() {
                        self.legs.record(crate::vm::LegEnd::Fallback);
                        tracing::debug!(
                            "[vm] no translation for executable {rip:#x}: interpreting one \
                             instruction"
                        );
                        executed = executed.saturating_add(retired);
                        if let Some(fault) = self.iced_step(rip)? {
                            return Ok(fault);
                        }
                        continue;
                    }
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
            // A kick is not guaranteed to reach the `Exit::Kicked` arm: one that
            // lands inside a stub run restarts the stub and is spent there (the
            // TLB flush `mark_code` triggers is one). A generation that moved
            // since this engine last caught up stands in for it — otherwise a
            // thread that only leaves its loop through slices, which resume in
            // place, keeps running code a peer patched.
            let missed_kick = self.vm.code_generation() != self.code_seen;
            if missed_kick && fresh {
                // Nothing of the unit has run yet: look it up again.
                self.catch_up()?;
                continue;
            }
            let exit = if missed_kick {
                Ok(Exit::Kicked)
            } else {
                let _guest = activity::enter(Activity::Guest);
                self.vm.resume()
            };
            let exit = match exit {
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
                    Exit::Kicked => "kicked".into(),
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
                    self.report_fallback(guest);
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
                // A guest trap (`ud2`, `int3`, `int 0x29`): the exception is
                // raised at the trap's own address, so that is where the
                // context has to stand and what SEH reports. `int 0x29` is the
                // CRT's fail-fast, and it reaches the host as the stack buffer
                // overrun Windows would report.
                Exit::Call(code, ip) if code & 0x0F == EXIT_TRAP => {
                    self.rip = ip;
                    return Ok(RunUntilHook {
                        code: CodeHookOutcome::default(),
                        invalid_memory: InvalidMemoryAccess {
                            hit: true,
                            exception_code: match decode_trap(code) {
                                TRAP_BREAKPOINT => exception_code::BREAKPOINT,
                                TRAP_STACK_BUFFER_OVERRUN => exception_code::STACK_BUFFER_OVERRUN,
                                _ => exception_code::ILLEGAL_INSTRUCTION,
                            },
                            access_type: 0,
                            address: ip,
                            size: 0,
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
                // A peer thread dropped translations and kicked this vCPU out of
                // its run, so that the drop is applied before this engine runs
                // any more of what it names. The apply is a `catch_up`, and then
                // the unit we are inside is *continued* where it stood: a write
                // another thread makes to code this one is executing does not
                // change the instructions it already fetched, and resuming the
                // parked words is the only way to avoid re-running an x86
                // instruction whose lowering the vCPU stopped in the middle of.
                // What the drop does change is every route out of the unit — the
                // direct branches (`CodeMap::drop_range` repoints them at
                // trampolines), the lookup slots and the shadow return pairs —
                // so execution reaches the guest's current bytes at the next
                // branch, not at some later entry.
                Exit::Kicked if fresh && self.vm.take_unentered_kick() => {
                    // `Vm::resume` saw a drop before running any of the unit:
                    // look the address up again, as for a missed kick. Only
                    // then: a kick that lands after the run chained on through
                    // other units has executed guest code since `rip`.
                    self.catch_up()?;
                    continue;
                }
                Exit::Kicked => {
                    let pc = self.vm.pc().map_err(|e| Self::error("kick pc", e))?;
                    let pstate = self
                        .vm
                        .pstate()
                        .map_err(|e| Self::error("kick pstate", e))?;
                    // The guest instruction the vCPU stands at the *start* of,
                    // read before the drop takes the map entry that answers it.
                    // A kick stops the vCPU between two host words, which is
                    // usually inside a guest instruction's lowering.
                    let boundary = pc
                        .checked_sub(self.vm.code_address(0))
                        .and_then(|off| usize::try_from(off / 4).ok())
                        .and_then(|word| self.map.instruction_start(word));
                    let whole = self.catch_up()?;
                    if whole && let Some(ip) = boundary {
                        // The whole cache went and none of `ip` has run:
                        // re-enter it, translated from the bytes the guest has.
                        self.rip = ip;
                        continue;
                    }
                    // Mid-instruction, re-entering would run again the part
                    // that already ran — a store, a push, a `lock xadd` — so
                    // the vCPU finishes in place even after a whole-cache drop.
                    // That is safe: the words are only handed out again by a
                    // translation, which this thread makes at a unit entry, and
                    // the drop has already emptied the lookup table and the
                    // shadow stack, so the next indirect branch or `ret` comes
                    // back to the host instead of into what went.
                    // [`Vm::resume_at`], not a slice resume: a drop spends no
                    // register, so the scratch is still what the vCPU held, and
                    // a kick is common enough — every code drop reaches every
                    // vCPU of the process — that ten reads and ten writes of it
                    // here is the difference between this suite's tests running
                    // in 0.1 s and running long enough for a slice deadline to
                    // cut one of them.
                    self.vm
                        .resume_at(pc, pstate)
                        .map_err(|e| Self::error("kick resume", e))?;
                    resume_in_place = true;
                }
                Exit::Slice => {
                    let parked = self
                        .vm
                        .park_slice()
                        .map_err(|e| Self::error("slice park", e))?;
                    self.slice = Some(Slice { entered, parked });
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
                            self.map.words(),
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
                    match self.fault_in(syndrome, far, pc)? {
                        Staged::Retry => {
                            self.faults += 1;
                            self.vm.retry_fault().map_err(|e| Self::error("retry", e))?;
                            resume_in_place = true;
                            continue;
                        }
                        // Self-modifying code: the store is the guest's, the
                        // page it names has no translations left, and it runs
                        // here instead of resuming at the fault.
                        //
                        // Resuming is what the guard and demand faults do, and
                        // it is wrong for this one: the unit is still sitting in
                        // the cache with the direct branches it compiled, and
                        // `drop_guest_range` evicts rather than leave one
                        // pointing into a translation it just dropped — but an
                        // evicted cache does not rewrite the words of a unit
                        // that is mid-flight, so a resumed unit would branch
                        // into exactly the stale body the store invalidated.
                        // Abandoning it makes the next instruction, and any
                        // branch it takes, a fresh lookup against the patched
                        // page.
                        //
                        // The store itself re-enters translated: the page is
                        // writable now, so a unit translated from the store
                        // runs it natively instead of paying an interpreter
                        // round trip. Not when that unit would protect the
                        // page again — the store sits on the page it writes,
                        // or (the guard) the same store faulted straight back
                        // because its unit reaches into that page.
                        Staged::Store { guest, page } => {
                            self.faults += 1;
                            executed = executed.saturating_add(retired);
                            self.vm.restore_fault_flags().ok();
                            // The last byte an x86 instruction can reach.
                            let own_page = [guest, guest.saturating_add(14)]
                                .iter()
                                .any(|at| at & !(crate::mem::PAGE_SIZE - 1) == page);
                            if own_page || self.smc_reentry == Some((guest, page)) {
                                self.smc_reentry = None;
                                let fault = self.iced_step(guest)?;
                                self.reclaim_code(page)?;
                                if let Some(fault) = fault {
                                    return Ok(fault);
                                }
                            } else {
                                self.smc_reentry = Some((guest, page));
                                self.rip = guest;
                            }
                        }
                        Staged::Refused => {
                            // An atomic on a misaligned operand, which x86 allows and
                            // the CPU does not: nothing has changed yet. A locked
                            // integer form runs here — the LSE atomic the translated
                            // form uses, like the exclusive pair of an LDXR/STXR loop,
                            // refuses the straddle — and anything else interpreted.
                            if misaligned(syndrome)
                                && let Some(guest) = self.origin(pc)
                            {
                                self.vm.restore_fault_flags().ok();
                                if !self.locked_rmw(guest, far)? {
                                    self.report_fallback(guest);
                                    if let Some(fault) = self.iced_step(guest)? {
                                        return Ok(fault);
                                    }
                                }
                                continue;
                            }
                            self.legs.record(crate::vm::LegEnd::Violation);
                            return Ok(self.access_violation(syndrome, pc, far));
                        }
                    }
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

    /// The guest instruction the slice cut, from the parked host `pc`; the
    /// `rip` [`Self::read_rip`] answers with is the unit entry either way.
    fn parked_rip(&mut self) -> Option<u64> {
        let pc = self.slice.as_ref()?.parked.pc();
        self.origin(pc)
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
            ctx.ymm_hi = self.vm.ymm_hi();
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
        self.vm.set_ymm_hi(&ctx.ymm_hi);
        if let Err(e) = self
            .vm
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

    /// A `MEM_DECOMMIT` names pages, and a range that ends inside one takes it.
    #[test]
    fn a_decommit_names_whole_pages() {
        assert_eq!(decommit_span(0x1010, 0x20), Some((0x1000, 0x1000)));
        assert_eq!(decommit_span(0x1ff0, 0x20), Some((0x1000, 0x2000)));
        assert_eq!(decommit_span(0x2000, 0x1000), Some((0x2000, 0x1000)));
        assert_eq!(decommit_span(0x2000, 0), None);
    }

    /// Publishing an event may advance the generation this engine has seen past
    /// that event, and never past one a peer published in between.
    ///
    /// The difference is not cosmetic: a peer's drop that lands between this
    /// engine's own drop and the generation load is applied by nobody if it is
    /// recorded as seen, and the translation it names then outlives the write
    /// that made it stale — no later entry asks for it again.
    #[test]
    fn a_publish_advances_past_its_own_event_only() {
        assert_eq!(seen_after_publish(7, 8), 8, "own event, nothing unseen");
        assert_eq!(
            seen_after_publish(7, 9),
            7,
            "a peer's event in between must stay unseen"
        );
        assert_eq!(seen_after_publish(9, 8), 9, "never goes backwards");
    }

    /// The `VirtualProtect` trigger: only a protect that takes execute away
    /// drops translations, which is what makes the patching sequence (drop
    /// execute, write, re-add execute, flush) work.
    #[test]
    fn only_a_protect_that_loses_execute_drops_translations() {
        // PAGE_EXECUTE_READWRITE and PAGE_EXECUTE_READ keep execute.
        assert!(!loses_execute(0x40));
        assert!(!loses_execute(0x20));
        // PAGE_READWRITE, PAGE_READONLY, PAGE_NOACCESS.
        assert!(loses_execute(0x04));
        assert!(loses_execute(0x02));
        assert!(loses_execute(0x01));
        // Unsupported values, as `PageProtect::allows_execute` treats them.
        assert!(loses_execute(0x1234));
        assert!(loses_execute(0));
    }

    /// The second `VirtualProtect` trigger: the *old* protection was writable,
    /// so the guest may have patched the range and `RWX -> RX` / `RW -> RX` has
    /// to drop it. This is the half `loses_execute` cannot see, and it is the
    /// one V8 relies on (`FlushICache` is a no-op on x86-64, so it never calls
    /// `FlushInstructionCache` after patching a code page).
    #[test]
    fn a_protect_that_ends_a_writable_range_drops_translations() {
        // The four writable protections, and their modifiers.
        for writable in [0x04, 0x08, 0x40, 0x80, 0x40 | 0x100, 0x04 | 0x400] {
            assert!(was_writable(writable), "{writable:#x}");
        }
        // RX, R, X, no access: nothing could have been written.
        for read_only in [0x02, 0x01, 0x10, 0x20, 0] {
            assert!(!was_writable(read_only), "{read_only:#x}");
        }
        // Not a protection at all — `VirtualProtect` rejects it before an `old`
        // can come back — reads as writable, which only ever costs a drop.
        assert!(was_writable(0x1234));
    }

    const TEST_CODE: u64 = 0x10_0000;
    const TEST_STACK: u64 = 0x20_0000;
    const TEST_DATA: u64 = 0x30_0000;
    const TEST_SENTINEL: u64 = 0xDEAD_0000;

    /// A whole-cache flush that arrives while a slice is parked must not rewind
    /// the words that slice resumes *inside*.
    ///
    /// `FlushInstructionCache(0, 0)` is the whole-cache form, and it reaches
    /// [`VmCpu::evict`] from a WinAPI handler — i.e. with the guest stopped at
    /// a park the pump has not resumed yet. A park is a host word in the middle
    /// of a guest instruction's lowering, so there is no boundary to restart
    /// that instruction from: rewinding there resumes the vCPU in whatever the
    /// next translation writes. The drop waits for the next entry instead.
    ///
    /// Skips without the hypervisor entitlement (`0xfae94007`), like every test
    /// that needs a real vCPU.
    #[test]
    fn a_whole_cache_flush_waits_for_a_parked_slice() {
        let mut engine = match VmCpu::open() {
            Ok(engine) => engine,
            Err(e) if e.contains("0xfae94007") => return,
            Err(e) => panic!("open VmCpu: {e}"),
        };
        // One placement at word 0, standing in for the unit a slice is parked
        // in: the words themselves are this test's to make up, and what matters
        // is that the map holds them and the drop would hand them back.
        let unit = crate::a64::Unit {
            code: vec![0; 4],
            entries: vec![(TEST_CODE, 0)],
            span: (TEST_CODE, TEST_CODE + 4),
            cross_sites: Default::default(),
            patch_sites: Default::default(),
            ..crate::a64::Unit::default()
        };
        let unit = Arc::new(Template::at(0, unit));
        assert!(engine.map.insert(0, &unit).is_empty());
        let parked = engine.vm.park_slice().expect("park a slice");
        engine.slice = Some(Slice {
            entered: TEST_CODE,
            parked,
        });
        engine.slice_live = true;

        engine
            .flush_instruction_cache(0, 0)
            .expect("whole-cache flush");
        assert_eq!(
            engine.map.resident(),
            1,
            "the flush took the words the parked slice resumes inside"
        );
        assert!(engine.rewind_pending, "the drop has to wait");

        // The next entry that is not a resume: a unit boundary, where nothing
        // is standing inside the words the drop hands back.
        engine.slice = None;
        engine
            .run_until_stop(TEST_SENTINEL, TEST_SENTINEL, 0, 0, 0, 0)
            .expect("a run at the sentinel");
        assert_eq!(engine.map.resident(), 0, "the deferred drop applied");
        assert_eq!(engine.map.words(), 0, "and the cache was rewound");
    }

    /// Run `ctx`'s program on both engines and return the register files.
    ///
    /// Preemption is switched off for the process first. These tests compare the
    /// state a *whole program* leaves, and a slice deadline that expires while
    /// the host is between legs ends the leg early — with the guest halfway
    /// through the program and both engines' registers legitimately different.
    /// That is a boundary of the runtime, not of the translator, so it is not
    /// what a differential case is asking about; `vm_trap_and_pop_…` states the
    /// same thing for itself.
    fn run_slot(
        vm: &mut VmCpu,
        iced: &mut IcedCpu,
        entry: u64,
        ctx: &ThreadContext,
    ) -> (ThreadContext, ThreadContext) {
        SLICE_UNSUPPORTED.store(true, std::sync::atomic::Ordering::Relaxed);
        let rsp = TEST_STACK + 0x3000;
        let mut run_ctx = ctx.clone();
        run_ctx.gpr[4] = rsp;
        run_ctx.rip = entry;
        for cpu in [&mut *vm as &mut dyn CpuEngine, &mut *iced] {
            cpu.mem_write(rsp, &TEST_SENTINEL.to_le_bytes())
                .expect("write return sentinel");
            cpu.restore_thread_context(&run_ctx);
        }
        vm.run_until_stop(
            entry,
            TEST_SENTINEL,
            0,
            0,
            TEST_SENTINEL,
            TEST_SENTINEL + 0x1000,
        )
        .expect("vm run");
        iced.run_until_stop(
            entry,
            TEST_SENTINEL,
            0,
            0,
            TEST_SENTINEL,
            TEST_SENTINEL + 0x1000,
        )
        .expect("iced run");
        (vm.snapshot_thread_context(), iced.snapshot_thread_context())
    }

    /// Differential VM-vs-Iced test for `vpmaskmovd`/`vpmaskmovq` (loads +
    /// fault suppression) and `pcmpestri`/`vpcmpestri` (all 128 `imm8` modes,
    /// length edge cases, flags, and memory/VEX forms) in a single `VmCpu`
    /// instance (macOS Hypervisor.framework permits one VM per process).
    ///
    /// Skips cleanly when run from an unsigned `cargo test` binary without the
    /// hypervisor entitlement (`0xfae94007`); signing the test binary with
    /// `tools/hv-probe/hypervisor.plist` executes all checks on hardware.
    #[test]
    fn vm_vpmaskmov_and_pcmpestri_match_iced_without_fallback() {
        let mut vm = match VmCpu::open() {
            Ok(vm) => vm,
            Err(err) if err.contains("0xfae94007") => return,
            Err(err) => panic!("open VmCpu: {err}"),
        };
        let mut iced = IcedCpu::open_x86_64();
        for cpu in [&mut vm as &mut dyn CpuEngine, &mut iced] {
            cpu.mem_map(TEST_CODE, 0x4000, RwxPerms::ALL)
                .expect("map code");
            cpu.mem_map(TEST_STACK, 0x4000, RwxPerms::READ_WRITE)
                .expect("map stack");
            cpu.mem_map(TEST_DATA, 0x2000, RwxPerms::READ_WRITE)
                .expect("map data");
        }

        // ── 1. vpmaskmovd / vpmaskmovq (256-bit, 128-bit, aliasing, flags) ──
        let mut data = [0_u8; 64];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(7).wrapping_add(3);
        }
        let vpmask_entry = TEST_CODE;
        let vpmask_code = [
            0xc4, 0xe2, 0x6d, 0x8c, 0x01, // vpmaskmovd ymm0, ymm2, [rcx]
            0xc4, 0xe2, 0x69, 0x8c, 0x19, // vpmaskmovd xmm3, xmm2, [rcx]
            0xc4, 0xe2, 0xed, 0x8c, 0x21, // vpmaskmovq ymm4, ymm2, [rcx]
            0xc4, 0xe2, 0xe9, 0x8c, 0x29, // vpmaskmovq xmm5, xmm2, [rcx]
            0xc4, 0xe2, 0x6d, 0x8c, 0x11, // vpmaskmovd ymm2, ymm2, [rcx]
            0xc3, // ret
        ];
        for cpu in [&mut vm as &mut dyn CpuEngine, &mut iced] {
            cpu.mem_write(vpmask_entry, &vpmask_code)
                .expect("write vpmask");
            cpu.mem_write(TEST_DATA, &data).expect("write data");
        }
        let masks: &[(u128, u128)] = &[
            (0, 0),
            (u128::MAX, u128::MAX),
            (
                0x7fff_ffff_8000_0000_7fff_ffff_8000_0000,
                0x8000_0001_7fff_ffff_8000_0000_0000_0001,
            ),
            (
                0x8000_0000_0000_0000_0000_0000_8000_0000,
                0x0000_0000_8000_0000_8000_0000_0000_0000,
            ),
        ];
        let nzcv_mask: u64 = (1 << 0) | (1 << 6) | (1 << 7) | (1 << 11);
        for &(mask_lo, mask_hi) in masks {
            let mut ctx = ThreadContext::new();
            ctx.gpr[1] = TEST_DATA; // rcx
            ctx.rflags = crate::Rflags::from(0x202 | nzcv_mask);
            // Pre-fill upper halves of xmm3/xmm5 to confirm VEX.128 zeroes them.
            ctx.ymm_hi[3] = 0xDEAD_BEEF_CAFE_BABE_1122_3344_5566_7788;
            ctx.ymm_hi[5] = 0xDEAD_BEEF_CAFE_BABE_1122_3344_5566_7788;
            ctx.xmm[2] = mask_lo;
            ctx.ymm_hi[2] = mask_hi;

            let (vm_ctx, iced_ctx) = run_slot(&mut vm, &mut iced, vpmask_entry, &ctx);
            assert_eq!(vm.steps, 0, "vpmaskmovd/q triggered interpreter fallback");
            for reg in [0, 2, 3, 4, 5] {
                assert_eq!(
                    vm_ctx.xmm[reg], iced_ctx.xmm[reg],
                    "xmm{reg} mismatch for mask ({mask_lo:#x}, {mask_hi:#x})"
                );
                assert_eq!(
                    vm_ctx.ymm_hi[reg], iced_ctx.ymm_hi[reg],
                    "ymm{reg}_hi mismatch for mask ({mask_lo:#x}, {mask_hi:#x})"
                );
            }
            assert_eq!(
                u64::from(vm_ctx.rflags) & nzcv_mask,
                u64::from(iced_ctx.rflags) & nzcv_mask,
                "vpmaskmovd/q clobbered flags"
            );
        }

        // ── 2. vpmaskmovd fault suppression on masked-out unmapped lanes ──
        let fault_entry = TEST_CODE + 0x100;
        let fault_code = [
            0xc4, 0xe2, 0x6d, 0x8c, 0x01, // vpmaskmovd ymm0, ymm2, [rcx]
            0xc3, // ret
        ];
        vm.mem_write(fault_entry, &fault_code)
            .expect("write fault code");
        let tail_addr = TEST_DATA + 0x1ff0;
        let expected_lo: [u8; 16] = [
            0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
            0xff, 0x01,
        ];
        vm.mem_write(tail_addr, &expected_lo).expect("write tail");
        let rsp = TEST_STACK + 0x3000;
        vm.mem_write(rsp, &TEST_SENTINEL.to_le_bytes())
            .expect("sentinel");
        let mut fctx = ThreadContext::new();
        fctx.gpr[4] = rsp;
        fctx.rip = fault_entry;
        fctx.gpr[1] = tail_addr; // rcx: lanes 4..8 lie in unmapped page at TEST_DATA + 0x2000
        fctx.xmm[2] = 0x0000_0000_8000_0000_7fff_ffff_8000_0000;
        fctx.ymm_hi[2] = 0x7fff_ffff_7fff_ffff_7fff_ffff_7fff_ffff;
        fctx.ymm_hi[0] = u128::MAX;
        vm.restore_thread_context(&fctx);
        let stop = vm
            .run_until_stop(
                fault_entry,
                TEST_SENTINEL,
                0,
                0,
                TEST_SENTINEL,
                TEST_SENTINEL + 0x1000,
            )
            .expect("masked-out unmapped lanes must not fault");
        assert!(
            !stop.invalid_memory.hit,
            "unexpected fault on masked-out lanes: {:?}",
            stop.invalid_memory
        );
        assert_eq!(vm.steps, 0, "vpmaskmovd triggered interpreter fallback");
        let out = vm.snapshot_thread_context();
        let got_lo = out.xmm[0].to_le_bytes();
        assert_eq!(&got_lo[0..4], &expected_lo[0..4]);
        assert_eq!(&got_lo[4..8], &[0; 4]);
        assert_eq!(&got_lo[8..12], &expected_lo[8..12]);
        assert_eq!(&got_lo[12..16], &[0; 4]);
        assert_eq!(out.ymm_hi[0], 0);

        // ── 3. pcmpestri across all 128 imm8 modes + length edge cases ──
        let a_val = u128::from_le_bytes([
            b'a', b'z', 0x80, 0x7f, 0x00, b'b', 0xff, 0x01, b'c', b'd', 0xf0, 0x10, b'x', b'y',
            0x00, b'm',
        ]);
        let b_val = u128::from_le_bytes([
            b'b', b'c', b'a', b'z', 0x80, 0x7f, 0x00, 0xfe, 0x02, b'm', 0x05, b'a', b'z', 0x80,
            0x7f, 0x00,
        ]);
        let lengths: &[(u64, u64)] = &[
            (0, 0),
            (0, 5),
            (5, 0),
            (4, 16),
            (16, 16),
            (25, 30),
            ((-3_i32) as u32 as u64, (-7_i32) as u32 as u64),
            (i32::MIN as u32 as u64, 8),
        ];
        let flag_mask: u64 = (1 << 0) | (1 << 2) | (1 << 4) | (1 << 6) | (1 << 7) | (1 << 11);
        for cpu in [&mut vm as &mut dyn CpuEngine, &mut iced] {
            cpu.mem_write(TEST_DATA, &b_val.to_le_bytes())
                .expect("write b_val");
        }
        let pcmp_base = TEST_CODE + 0x1000;
        for imm in 0_u8..128 {
            let entry = pcmp_base + u64::from(imm) * 16;
            let code_reg = [0x66, 0x0f, 0x3a, 0x61, 0xf0, imm, 0xc3];
            for cpu in [&mut vm as &mut dyn CpuEngine, &mut iced] {
                cpu.mem_write(entry, &code_reg).expect("write pcmpestri");
            }
            for &(rax, rdx) in lengths {
                let mut ctx = ThreadContext::new();
                ctx.gpr[0] = rax;
                ctx.gpr[2] = rdx;
                // Non-zero upper 32 bits of RCX to verify zero-extension.
                ctx.gpr[1] = 0xDEAD_BEEF_1234_5678;
                // Pre-set AF and PF to confirm pcmpestri clears them.
                ctx.rflags = crate::Rflags::from(0x202 | (1 << 2) | (1 << 4));
                ctx.xmm[6] = a_val;
                ctx.xmm[0] = b_val;

                let (vm_ctx, iced_ctx) = run_slot(&mut vm, &mut iced, entry, &ctx);
                assert_eq!(
                    vm.steps, 0,
                    "pcmpestri imm={imm:#04x} triggered interpreter fallback"
                );
                assert_eq!(
                    vm_ctx.gpr[1], iced_ctx.gpr[1],
                    "RCX mismatch for imm={imm:#04x} rax={rax:#x} rdx={rdx:#x}"
                );
                assert_eq!(
                    u64::from(vm_ctx.rflags) & flag_mask,
                    u64::from(iced_ctx.rflags) & flag_mask,
                    "RFLAGS mismatch for imm={imm:#04x} rax={rax:#x} rdx={rdx:#x}"
                );
            }
        }

        // Memory operand (`pcmpestri xmm6, [rsi], 0x0c`) and VEX (`vpcmpestri xmm6, xmm0, 0x3b`).
        for (i, (name, code)) in [
            (
                "pcmpestri mem",
                &[0x66, 0x0f, 0x3a, 0x61, 0x36, 0x0c, 0xc3][..],
            ),
            (
                "vpcmpestri reg",
                &[0xc4, 0xe3, 0x79, 0x61, 0xf0, 0x3b, 0xc3][..],
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let entry = TEST_CODE + 0x2000 + (i as u64) * 16;
            for cpu in [&mut vm as &mut dyn CpuEngine, &mut iced] {
                cpu.mem_write(entry, code).expect("write code");
            }
            let mut ctx = ThreadContext::new();
            ctx.gpr[6] = TEST_DATA; // rsi
            ctx.gpr[0] = 4; // rax
            ctx.gpr[2] = 16; // rdx
            ctx.gpr[1] = u64::MAX; // rcx
            ctx.xmm[6] = a_val;
            ctx.xmm[0] = b_val;

            let (vm_ctx, iced_ctx) = run_slot(&mut vm, &mut iced, entry, &ctx);
            assert_eq!(vm.steps, 0, "{name} triggered interpreter fallback");
            assert_eq!(vm_ctx.gpr[1], iced_ctx.gpr[1], "{name} RCX mismatch");
            assert_eq!(
                u64::from(vm_ctx.rflags) & flag_mask,
                u64::from(iced_ctx.rflags) & flag_mask,
                "{name} RFLAGS mismatch"
            );
        }
    }

    /// Differential VM-vs-Iced test for `vpermq`/`vpermpd`: memory and register
    /// forms, `dest == src` aliasing, `vpermpd` (same lowering, opcode `01`),
    /// every `imm8` selector on a register form, and flags untouched, with no
    /// interpreter fallback.
    ///
    /// Skips cleanly when run from an unsigned `cargo test` binary without the
    /// hypervisor entitlement (`0xfae94007`); signing the test binary with
    /// `tools/hv-probe/hypervisor.plist` executes all checks on hardware.
    #[test]
    fn vm_vpermq_vpermpd_match_iced_without_fallback() {
        let mut vm = match VmCpu::open() {
            Ok(vm) => vm,
            Err(err) if err.contains("0xfae94007") => return,
            Err(err) => panic!("open VmCpu: {err}"),
        };
        let mut iced = IcedCpu::open_x86_64();
        for cpu in [&mut vm as &mut dyn CpuEngine, &mut iced] {
            cpu.mem_map(TEST_CODE, 0x4000, RwxPerms::ALL)
                .expect("map code");
            cpu.mem_map(TEST_STACK, 0x4000, RwxPerms::READ_WRITE)
                .expect("map stack");
            cpu.mem_map(TEST_DATA, 0x2000, RwxPerms::READ_WRITE)
                .expect("map data");
        }

        let mut data = [0_u8; 32];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(13).wrapping_add(101);
        }
        let entry = TEST_CODE;
        let code = [
            0xc4, 0xe3, 0xfd, 0x00, 0x09, 0x4e, // vpermq ymm1, [rcx], 0x4e
            0xc4, 0xe3, 0xfd, 0x00, 0xc9, 0x1b, // vpermq ymm1, ymm1, 0x1b
            0xc4, 0xe3, 0xfd, 0x00, 0xd2, 0xd8, // vpermq ymm2, ymm2, 0xd8 (dest == src)
            0xc4, 0xe3, 0xfd, 0x01, 0xdd, 0x00, // vpermpd ymm3, ymm5, 0x00
            0xc4, 0xe3, 0xfd, 0x00, 0xcd, 0xff, // vpermq ymm1, ymm5, 0xff
            0xc4, 0xe3, 0xfd, 0x01, 0x09, 0xd8, // vpermpd ymm1, [rcx], 0xd8
            0xc3, // ret
        ];
        for cpu in [&mut vm as &mut dyn CpuEngine, &mut iced] {
            cpu.mem_write(entry, &code).expect("write vpermq");
            cpu.mem_write(TEST_DATA, &data).expect("write data");
        }
        let nzcv_mask: u64 = (1 << 0) | (1 << 6) | (1 << 7) | (1 << 11);
        let mut ctx = ThreadContext::new();
        ctx.gpr[1] = TEST_DATA; // rcx
        ctx.rflags = crate::Rflags::from(0x202 | nzcv_mask);
        ctx.xmm[1] = 0x1111_1111_2222_2222_3333_3333_4444_4444;
        ctx.ymm_hi[1] = 0x5555_5555_6666_6666_7777_7777_8888_8888;
        ctx.xmm[2] = 0x9999_9999_aaaa_aaaa_bbbb_bbbb_cccc_cccc;
        ctx.ymm_hi[2] = 0xdddd_dddd_eeee_eeee_ffff_ffff_0000_0000;
        ctx.xmm[5] = 0x1234_5678_9abc_def0_0fed_cba9_8765_4321;
        ctx.ymm_hi[5] = 0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10;

        let (vm_ctx, iced_ctx) = run_slot(&mut vm, &mut iced, entry, &ctx);
        assert_eq!(vm.steps, 0, "vpermq/vpermpd triggered interpreter fallback");
        for reg in [1, 2, 3, 5] {
            assert_eq!(
                vm_ctx.xmm[reg], iced_ctx.xmm[reg],
                "xmm{reg} mismatch for vpermq/vpermpd sequence"
            );
            assert_eq!(
                vm_ctx.ymm_hi[reg], iced_ctx.ymm_hi[reg],
                "ymm{reg}_hi mismatch for vpermq/vpermpd sequence"
            );
        }
        assert_eq!(
            u64::from(vm_ctx.rflags) & nzcv_mask,
            u64::from(iced_ctx.rflags) & nzcv_mask,
            "vpermq/vpermpd clobbered flags"
        );

        // Every selector on one register form: `vpermq ymm4, ymm6, imm8`.
        let all_entry = TEST_CODE + 0x100;
        ctx.xmm[6] = 0x0f0e_0d0c_0b0a_0908_0706_0504_0302_0100;
        ctx.ymm_hi[6] = 0xf7f6_f5f4_f3f2_f1f0_e7e6_e5e4_e3e2_e1e0;
        for imm in 0_u8..=255 {
            let code = [0xc4, 0xe3, 0xfd, 0x00, 0xe6, imm, 0xc3];
            let at = all_entry + u64::from(imm) * 16;
            for cpu in [&mut vm as &mut dyn CpuEngine, &mut iced] {
                cpu.mem_write(at, &code).expect("write vpermq imm sweep");
            }
            let (vm_ctx, iced_ctx) = run_slot(&mut vm, &mut iced, at, &ctx);
            assert_eq!(
                vm.steps, 0,
                "vpermq imm={imm:#04x} triggered interpreter fallback"
            );
            assert_eq!(
                vm_ctx.xmm[4], iced_ctx.xmm[4],
                "xmm4 mismatch for imm={imm:#04x}"
            );
            assert_eq!(
                vm_ctx.ymm_hi[4], iced_ctx.ymm_hi[4],
                "ymm4_hi mismatch for imm={imm:#04x}"
            );
        }
    }

    /// Differential VM-vs-Iced test for `shld`/`shrd`: both widths, immediate
    /// and `cl` counts, a zero count (flags untouched), and a memory
    /// destination, with no interpreter fallback.
    #[test]
    fn vm_shld_shrd_match_iced_without_fallback() {
        let mut vm = match VmCpu::open() {
            Ok(vm) => vm,
            Err(err) if err.contains("0xfae94007") => return,
            Err(err) => panic!("open VmCpu: {err}"),
        };
        let mut iced = IcedCpu::open_x86_64();
        for cpu in [&mut vm as &mut dyn CpuEngine, &mut iced] {
            cpu.mem_map(TEST_CODE, 0x4000, RwxPerms::ALL)
                .expect("map code");
            cpu.mem_map(TEST_STACK, 0x4000, RwxPerms::READ_WRITE)
                .expect("map stack");
            cpu.mem_map(TEST_DATA, 0x2000, RwxPerms::READ_WRITE)
                .expect("map data");
        }
        let forms: &[&[u8]] = &[
            &[0x41, 0x0f, 0xa4, 0xd8, 0x01], // shld r8d, ebx, 1
            &[0x0f, 0xa4, 0xf8, 0x01],       // shld eax, edi, 1
            &[0x0f, 0xa4, 0xd0, 0x0d],       // shld eax, edx, 13
            &[0x0f, 0xac, 0xd0, 0x07],       // shrd eax, edx, 7
            &[0x0f, 0xa5, 0xd0],             // shld eax, edx, cl
            &[0x0f, 0xad, 0xd0],             // shrd eax, edx, cl
            &[0x48, 0x0f, 0xa4, 0xd0, 0x01], // shld rax, rdx, 1
            &[0x48, 0x0f, 0xa4, 0xd0, 0x29], // shld rax, rdx, 41
            &[0x48, 0x0f, 0xac, 0xd0, 0x3f], // shrd rax, rdx, 63
            &[0x48, 0x0f, 0xa5, 0xd0],       // shld rax, rdx, cl
            &[0x48, 0x0f, 0xad, 0xd0],       // shrd rax, rdx, cl
            &[0x0f, 0xa4, 0x13, 0x05],       // shld [rbx], edx, 5
            &[0x48, 0x0f, 0xad, 0x13],       // shrd [rbx], rdx, cl
        ];
        // (rax, rdx, cl); rbx points at the memory operand, which starts as rax.
        let inputs: &[(u64, u64, u64)] = &[
            (0x8123_4567_89ab_cdef, 0xf00d_beef_1234_5678, 0),
            (0x0000_0000_8000_0001, 0x8000_0000_0000_0001, 1),
            (0x7fff_ffff_ffff_ffff, 0x0123_4567_89ab_cdef, 31),
            (0xffff_ffff_0000_0001, 0x0000_0000_ffff_fffe, 33),
            (0x4000_0000_0000_0000, 0xffff_ffff_ffff_ffff, 63),
        ];
        let flag_mask: u64 = 0x8c5; // CF PF ZF SF OF; AF is undefined
        for (n, form) in forms.iter().enumerate() {
            let entry = TEST_CODE + 0x40 * n as u64;
            let mut code = form.to_vec();
            code.push(0xc3);
            for cpu in [&mut vm as &mut dyn CpuEngine, &mut iced] {
                cpu.mem_write(entry, &code).expect("write form");
            }
            for &(rax, rdx, cl) in inputs {
                for flags_in in [0x202_u64, 0x202 | flag_mask] {
                    for cpu in [&mut vm as &mut dyn CpuEngine, &mut iced] {
                        cpu.mem_write(TEST_DATA, &rax.to_le_bytes())
                            .expect("write data");
                    }
                    let mut ctx = ThreadContext::new();
                    ctx.gpr[0] = rax;
                    ctx.gpr[1] = cl;
                    ctx.gpr[2] = rdx;
                    ctx.gpr[3] = TEST_DATA;
                    ctx.gpr[7] = !rdx;
                    ctx.gpr[8] = rax.rotate_right(9);
                    ctx.rflags = crate::Rflags::from(flags_in);
                    let (v, i) = run_slot(&mut vm, &mut iced, entry, &ctx);
                    let what = format!("{form:02x?} rax={rax:#x} rdx={rdx:#x} cl={cl}");
                    assert_eq!(vm.steps, 0, "{what}: interpreter fallback");
                    assert_eq!(v.gpr, i.gpr, "{what}: registers");
                    // `OF` is defined for a count of one only.
                    let prefixed = matches!(form[0], 0x41 | 0x48);
                    let opcode = form[usize::from(prefixed) + 1];
                    let raw = if matches!(opcode, 0xa4 | 0xac) {
                        u64::from(form[form.len() - 1])
                    } else {
                        cl
                    };
                    let count = raw & if form[0] == 0x48 { 63 } else { 31 };
                    let checked = if count == 1 {
                        flag_mask
                    } else {
                        flag_mask & !0x800
                    };
                    assert_eq!(
                        u64::from(v.rflags) & checked,
                        u64::from(i.rflags) & checked,
                        "{what}: flags (in {flags_in:#x})"
                    );
                    let (mut vd, mut id) = ([0_u8; 8], [0_u8; 8]);
                    vm.mem_read(TEST_DATA, &mut vd).expect("vm data");
                    iced.mem_read(TEST_DATA, &mut id).expect("iced data");
                    assert_eq!(vd, id, "{what}: memory");
                }
            }
        }
    }

    /// Differential VM-vs-Iced test for `vpclmulqdq`: 128-bit and 256-bit forms,
    /// all four `imm8` lane selectors, register/memory sources, and dst==src2
    /// aliasing, with no interpreter fallback.
    #[test]
    fn vm_vpclmulqdq_match_iced_without_fallback() {
        let mut vm = match VmCpu::open() {
            Ok(vm) => vm,
            Err(err) if err.contains("0xfae94007") => return,
            Err(err) => panic!("open VmCpu: {err}"),
        };
        let mut iced = IcedCpu::open_x86_64();
        for cpu in [&mut vm as &mut dyn CpuEngine, &mut iced] {
            cpu.mem_map(TEST_CODE, 0x4000, RwxPerms::ALL)
                .expect("map code");
            cpu.mem_map(TEST_STACK, 0x4000, RwxPerms::READ_WRITE)
                .expect("map stack");
            cpu.mem_map(TEST_DATA, 0x2000, RwxPerms::READ_WRITE)
                .expect("map data");
        }
        let forms: &[&[u8]] = &[
            // Exact encoding from VSCodium/BoringSSL: vpclmulqdq xmm2, xmm2, xmm15, 0x00
            &[0xc4, 0xc3, 0x69, 0x44, 0xd7, 0x00],
            // All four imm8 lane selectors (0x00, 0x01, 0x10, 0x11)
            &[0xc4, 0xe3, 0x71, 0x44, 0xc2, 0x00], // vpclmulqdq xmm0, xmm1, xmm2, 0x00
            &[0xc4, 0xe3, 0x71, 0x44, 0xc2, 0x01], // vpclmulqdq xmm0, xmm1, xmm2, 0x01
            &[0xc4, 0xe3, 0x71, 0x44, 0xc2, 0x10], // vpclmulqdq xmm0, xmm1, xmm2, 0x10
            &[0xc4, 0xe3, 0x71, 0x44, 0xc2, 0x11], // vpclmulqdq xmm0, xmm1, xmm2, 0x11
            // dst == src2 aliasing
            &[0xc4, 0xe3, 0x71, 0x44, 0xd2, 0x10], // vpclmulqdq xmm2, xmm1, xmm2, 0x10
            // 128-bit memory operand [rbx]
            &[0xc4, 0xe3, 0x71, 0x44, 0x03, 0x01], // vpclmulqdq xmm0, xmm1, [rbx], 0x01
            // 256-bit YMM register and memory operands
            &[0xc4, 0xe3, 0x75, 0x44, 0xc2, 0x11], // vpclmulqdq ymm0, ymm1, ymm2, 0x11
            &[0xc4, 0xe3, 0x75, 0x44, 0x03, 0x10], // vpclmulqdq ymm0, ymm1, [rbx], 0x10
        ];
        let mem_bytes: [u8; 32] = [
            0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54,
            0x32, 0x10, 0x13, 0x57, 0x9b, 0xdf, 0x24, 0x68, 0xac, 0xf0, 0xaa, 0x55, 0xcc, 0x33,
            0x99, 0x66, 0xff, 0x01,
        ];
        for (n, form) in forms.iter().enumerate() {
            let entry = TEST_CODE + 0x40 * n as u64;
            let mut code = form.to_vec();
            code.push(0xc3);
            for cpu in [&mut vm as &mut dyn CpuEngine, &mut iced] {
                cpu.mem_write(entry, &code).expect("write form");
                cpu.mem_write(TEST_DATA, &mem_bytes).expect("write data");
            }
            let mut ctx = ThreadContext::new();
            ctx.gpr[3] = TEST_DATA; // rbx
            ctx.xmm[0] = 0xdead_beef_cafe_babe_0123_4567_89ab_cdef;
            ctx.ymm_hi[0] = 0xffff_ffff_ffff_ffff_ffff_ffff_ffff_ffff;
            ctx.xmm[1] = 0x8000_0000_0000_0003_7fff_ffff_ffff_fffe;
            ctx.ymm_hi[1] = 0x1234_5678_9abc_def0_0fed_cba9_8765_4321;
            ctx.xmm[2] = 0x0000_0001_0000_0005_a5a5_5a5a_f00d_face;
            ctx.ymm_hi[2] = 0x55aa_55aa_33cc_33cc_0f0f_f0f0_8181_1818;
            ctx.xmm[15] = 0xc200_0000_0000_0000_0000_0000_0000_0001;
            ctx.ymm_hi[15] = 0x1111_2222_3333_4444_5555_6666_7777_8888;
            let (v, i) = run_slot(&mut vm, &mut iced, entry, &ctx);
            let what = format!("{form:02x?}");
            assert_eq!(vm.steps, 0, "{what}: interpreter fallback");
            assert_eq!(v.xmm, i.xmm, "{what}: xmm mismatch");
            assert_eq!(v.ymm_hi, i.ymm_hi, "{what}: ymm_hi mismatch");
        }
    }

    /// `int 0x29` (`__fastfail`) and `pop qword [rsp+0xa0]`: the two
    /// instructions Audacity's Qt startup used to hand to the interpreter on
    /// every hit.
    ///
    /// The trap has to arrive as the exception the reference interpreter raises
    /// — `STACK_BUFFER_OVERRUN`, at the trap's own address — and the pop has to
    /// store where `pop` stores: at an address formed from the *incremented*
    /// `rsp`, so `pop [rsp+0xa0]` writes to `old_rsp + 0xa8`. Skips without the
    /// hypervisor entitlement, like its neighbours.
    #[test]
    fn vm_trap_and_pop_to_memory_match_iced_without_fallback() {
        SLICE_UNSUPPORTED.store(true, std::sync::atomic::Ordering::Relaxed);
        let mut vm = match VmCpu::open() {
            Ok(vm) => vm,
            Err(err) if err.contains("0xfae94007") => return,
            Err(err) => panic!("open VmCpu: {err}"),
        };
        let mut iced = IcedCpu::open_x86_64();
        for cpu in [&mut vm as &mut dyn CpuEngine, &mut iced] {
            cpu.mem_map(TEST_CODE, 0x4000, RwxPerms::ALL)
                .expect("map code");
            cpu.mem_map(TEST_STACK, 0x4000, RwxPerms::READ_WRITE)
                .expect("map stack");
        }

        // ── 1. `int 0x29` is a trap, not an interpreter step ──
        let trap_entry = TEST_CODE;
        let trap_code = [0xcd, 0x29];
        for cpu in [&mut vm as &mut dyn CpuEngine, &mut iced] {
            cpu.mem_write(trap_entry, &trap_code)
                .expect("write int 0x29");
        }
        let mut ctx = ThreadContext::new();
        ctx.gpr[4] = TEST_STACK + 0x3000;
        ctx.rip = trap_entry;
        let mut hooks = Vec::new();
        for cpu in [&mut vm as &mut dyn CpuEngine, &mut iced] {
            cpu.restore_thread_context(&ctx);
            hooks.push(
                cpu.run_until_stop(
                    trap_entry,
                    TEST_SENTINEL,
                    0,
                    0,
                    TEST_SENTINEL,
                    TEST_SENTINEL + 0x1000,
                )
                .expect("run int 0x29"),
            );
        }
        assert_eq!(vm.steps, 0, "int 0x29 hit the interpreter fallback");
        for (name, hook) in ["vm", "iced"].into_iter().zip(&hooks) {
            assert!(hook.invalid_memory.hit, "{name}: int 0x29 must raise");
            assert_eq!(
                hook.invalid_memory.exception_code,
                exception_code::STACK_BUFFER_OVERRUN,
                "{name}: __fastfail is a stack buffer overrun"
            );
            assert_eq!(
                hook.invalid_memory.address, trap_entry,
                "{name}: the exception belongs to the trap's address"
            );
        }

        // ── 2. `pop qword [rsp+0xa0]` stores through the popped `rsp` ──
        let pop_entry = TEST_CODE + 0x100;
        let pop_value: u64 = 0x1111_2222_3333_4444;
        let rsp = TEST_STACK + 0x3000;
        for cpu in [&mut vm as &mut dyn CpuEngine, &mut iced] {
            cpu.mem_write(pop_entry, &[0x8f, 0x84, 0x24, 0xa0, 0x00, 0x00, 0x00, 0xc3])
                .expect("write pop [rsp+0xa0]");
            // The popped value, then the return address `ret` stops on.
            cpu.mem_write(rsp, &pop_value.to_le_bytes())
                .expect("write popped value");
            cpu.mem_write(rsp + 8, &TEST_SENTINEL.to_le_bytes())
                .expect("write return sentinel");
        }
        let mut ctx = ThreadContext::new();
        ctx.gpr[4] = rsp;
        ctx.rip = pop_entry;
        let mut after = Vec::new();
        for cpu in [&mut vm as &mut dyn CpuEngine, &mut iced] {
            cpu.restore_thread_context(&ctx);
            cpu.run_until_stop(
                pop_entry,
                TEST_SENTINEL,
                0,
                0,
                TEST_SENTINEL,
                TEST_SENTINEL + 0x1000,
            )
            .expect("run pop [rsp+0xa0]");
            after.push(cpu.snapshot_thread_context());
        }
        assert_eq!(
            vm.steps, 0,
            "pop qword [rsp+0xa0] hit the interpreter fallback"
        );
        // The pop moves `rsp` by 8 and the `ret` that ends the run by another
        // 8, so both engines must land the same 16 bytes up.
        assert_eq!(after[0].gpr[4], rsp + 16, "the pop still moves rsp by 8");
        assert_eq!(after[0].gpr[4], after[1].gpr[4], "rsp mismatch");
        let mut stored = [0_u8; 8];
        vm.mem_read(rsp + 0xa8, &mut stored)
            .expect("read the store");
        let mut iced_stored = [0_u8; 8];
        iced.mem_read(rsp + 0xa8, &mut iced_stored)
            .expect("read the store");
        assert_eq!(
            u64::from_le_bytes(stored),
            pop_value,
            "pop [rsp+0xa0] writes old_rsp + 0xa8, not old_rsp + 0xa0"
        );
        assert_eq!(stored, iced_stored, "store bytes differ from iced");
        let mut untouched = [0_u8; 8];
        vm.mem_read(rsp + 0xa0, &mut untouched)
            .expect("read the un-popped slot");
        assert_eq!(
            u64::from_le_bytes(untouched),
            0,
            "the pre-increment address must stay untouched"
        );
    }

    // ── Self-modifying code ────────────────────────────────────────────────
    //
    // What x86-64 promises and these three pin: a store to a page holding
    // translated code is seen by the next execution of that code, with no
    // `FlushInstructionCache` and (in two of the three) no `VirtualProtect` that
    // loses execute. `V8` is the guest that needs it — its `FlushICache` is a
    // no-op on x86-64, so it patches inline caches on pages it is still
    // executing from.

    /// `PAGE_EXECUTE_READWRITE`: what a JIT keeps its code pages at while it
    /// patches them, so it never loses execute and never flushes.
    const RWX_PROTECT: u32 = crate::mem::protect::PAGE_EXECUTE_READWRITE;
    /// `PAGE_EXECUTE_READ`: the protection a finished JIT page goes back to.
    const RX_PROTECT: u32 = crate::mem::protect::PAGE_EXECUTE_READ;

    /// A `VmCpu` with the code and stack pages mapped, or `None` because the
    /// test binary has no hypervisor entitlement — the skip every `VmCpu` test
    /// here shares.
    fn smc_setup() -> Option<VmCpu> {
        smc_setup_at(TEST_CODE)
    }

    /// [`smc_setup`] with the code pages at `code`. The store is one for the
    /// process, so a test that asks what it holds needs an address no test
    /// beside it runs code at.
    fn smc_setup_at(code: u64) -> Option<VmCpu> {
        let mut vm = match VmCpu::open() {
            Ok(vm) => vm,
            Err(err) if err.contains("0xfae94007") => return None,
            Err(err) => panic!("open VmCpu: {err}"),
        };
        vm.mem_map(code, 0x4000, RwxPerms::ALL).expect("map code");
        vm.mem_map(TEST_STACK, 0x4000, RwxPerms::READ_WRITE)
            .expect("map stack");
        Some(vm)
    }

    /// `mov eax, imm32; ret`: the stub under test. Its immediate is at
    /// `stub + 1`, which is what a patch overwrites.
    fn stub_code(imm: u32) -> Vec<u8> {
        let mut code = vec![0xb8];
        code.extend_from_slice(&imm.to_le_bytes());
        code.push(0xc3);
        code
    }

    /// `mov dword ptr [rip + disp32], imm32; call stub; ret`: the guest code
    /// that patches `stub`'s immediate and then runs it.
    fn patcher_code(at: u64, stub: u64, imm: u32) -> Vec<u8> {
        /// `i32` displacement from the end of the instruction at `next`.
        fn rel32(next: u64, to: u64) -> [u8; 4] {
            let delta = i64::try_from(to).expect("address") - i64::try_from(next).expect("address");
            i32::try_from(delta)
                .expect("displacement fits")
                .to_le_bytes()
        }
        // `mov dword ptr [rip+disp32], imm32` is 10 bytes, `call rel32` 5.
        let mut code = vec![0xc7, 0x05];
        code.extend_from_slice(&rel32(at + 10, stub + 1));
        code.extend_from_slice(&imm.to_le_bytes());
        code.push(0xe8);
        code.extend_from_slice(&rel32(at + 15, stub));
        code.push(0xc3);
        code
    }

    /// Run `entry` on the VM backend until the sentinel `ret`, and return what
    /// it left in `rax`.
    ///
    /// The VM alone: iced re-reads the guest's bytes for every instruction, so
    /// it has no translation to go stale and could only ever agree.
    fn run_guest(vm: &mut VmCpu, entry: u64) -> u64 {
        // As in [`run_slot`]: what these cases assert is where the program ends,
        // and a slice deadline that expires between two legs ends it early.
        SLICE_UNSUPPORTED.store(true, std::sync::atomic::Ordering::Relaxed);
        let rsp = TEST_STACK + 0x3000;
        let mut ctx = ThreadContext::new();
        ctx.gpr[4] = rsp;
        ctx.rip = entry;
        vm.mem_write(rsp, &TEST_SENTINEL.to_le_bytes())
            .expect("write return sentinel");
        vm.restore_thread_context(&ctx);
        let out = vm
            .run_until_stop(
                entry,
                TEST_SENTINEL,
                0,
                0,
                TEST_SENTINEL,
                TEST_SENTINEL + 0x1000,
            )
            .expect("vm run");
        assert!(
            !out.invalid_memory.hit,
            "run from {entry:#x} faulted at {:#x}",
            out.invalid_memory.address
        );
        vm.read_rax().expect("rax")
    }

    /// Self-modifying code on an `RWX` page, with no `VirtualProtect` and no
    /// `FlushInstructionCache` — V8 patching an inline cache.
    ///
    /// The page is read-only in stage 1 *because* it holds translated code, so
    /// the store faults, the engine drops the page and re-enters the store
    /// translated, and the next execution of it translates the new bytes.
    #[test]
    fn vm_sees_a_store_to_translated_code_on_an_rwx_page() {
        let Some(mut vm) = smc_setup() else { return };
        let stub = TEST_CODE;
        let patcher = TEST_CODE + 0x2000;
        assert_ne!(stub & !0xfff, patcher & !0xfff, "different pages");
        vm.mem_write(stub, &stub_code(1)).expect("write stub");
        vm.mem_write(patcher, &patcher_code(patcher, stub, 2))
            .expect("write patcher");

        assert_eq!(run_guest(&mut vm, stub), 1, "the stub before the patch");
        // The patcher's `call` was compiled as a direct branch into the stub —
        // so the drop has to evict, which is exactly the case a resumed unit
        // would run stale code from.
        assert_eq!(run_guest(&mut vm, patcher), 2, "the stub after the patch");
        assert!(vm.faults >= 1, "the store never faulted into stage 1");
    }

    /// `RX -> RWX -> RX` through `VirtualProtect`, patched while writable and
    /// executed after, with no `FlushInstructionCache`.    ///
    /// The write is the host's here (`mem_write`, the path a Win32 API call
    /// writing into guest memory takes) because it never faults, so the only
    /// thing that can notice is the old protection being writable when the
    /// guest protects the page back to `RX`.
    #[test]
    fn vm_sees_a_patch_written_while_the_page_was_writable() {
        let Some(mut vm) = smc_setup() else { return };
        let stub = TEST_CODE;
        vm.mem_write(stub, &stub_code(1)).expect("write stub");
        vm.virtual_protect(stub, 0x4000, RX_PROTECT).expect("rx");

        assert_eq!(run_guest(&mut vm, stub), 1, "the stub before the patch");
        assert!(
            vm.map.word_of(stub).is_some(),
            "the stub should be translated before the patch"
        );

        vm.virtual_protect(stub, 0x4000, RWX_PROTECT).expect("rwx");
        vm.mem_write(stub + 1, &2_u32.to_le_bytes())
            .expect("patch the immediate");
        vm.virtual_protect(stub, 0x4000, RX_PROTECT)
            .expect("rx again");
        assert!(
            vm.map.word_of(stub).is_none(),
            "protecting a writable range back to RX must drop its translations"
        );

        assert_eq!(
            run_guest(&mut vm, stub),
            2,
            "the stub after RX -> RWX -> RX"
        );
    }

    /// A block that starts at the end of one page and continues onto the next is
    /// stale when the guest patches the part on the second page.
    ///
    /// Two things have to hold, and neither did. The second page has to be
    /// read-only while those words are live: the unit's only instruction starts
    /// on the first page, so marking the pages its *entries* name leaves the
    /// bytes it was decoded from writable, and the store never faults at all.
    /// And the drop a fault causes has to take every unit that *overlaps* the
    /// written page, not only the ones whose entry is on it.
    #[test]
    fn vm_sees_a_patch_to_the_second_page_of_a_straddling_unit() {
        let Some(mut vm) = smc_setup() else { return };
        // `mov eax, 1` at the last byte of one page, its immediate running onto
        // the next. The `ret` after it is translated first, so this unit ends at
        // the straddle — what a unit that ran into an address already
        // translated looks like.
        let stub = TEST_CODE + 0x1000 - 1;
        let after = TEST_CODE + 0x1000 + 4;
        // The immediate's third byte, on the page the block runs into.
        let patched = TEST_CODE + 0x1000 + 2;
        let patcher = TEST_CODE + 0x2000;
        assert_eq!(stub & !0xfff, TEST_CODE, "the entry is on the first page");
        assert_eq!(patched & !0xfff, TEST_CODE + 0x1000, "and the patch beyond");

        vm.mem_write(stub, &[0xb8, 1, 0, 0, 0]).expect("write stub");
        vm.mem_write(after, &[0xc3]).expect("write ret");
        // `mov r11, patched; mov byte [r11], 1; call stub; ret`.
        let mut code = vec![0x49, 0xbb];
        code.extend_from_slice(&patched.to_le_bytes());
        code.extend([0x41, 0xc6, 0x03, 0x01]);
        let call_at = patcher + code.len() as u64;
        code.push(0xe8);
        code.extend_from_slice(
            &i32::try_from(stub as i64 - (call_at as i64 + 5))
                .expect("rel32")
                .to_le_bytes(),
        );
        code.push(0xc3);
        vm.mem_write(patcher, &code).expect("write patcher");

        run_guest(&mut vm, after);
        assert!(
            vm.map.word_of(after).is_some(),
            "the `ret` after the straddle has to be translated first"
        );
        assert_eq!(run_guest(&mut vm, stub), 1, "the block before the patch");
        let faults = vm.faults;
        assert_eq!(
            run_guest(&mut vm, patcher),
            0x0001_0001,
            "the block after a patch to the page it runs into"
        );
        assert!(
            vm.faults > faults,
            "the store to the second page never faulted into stage 1"
        );
        assert_eq!(vm.steps, 0, "interpreter fallback");
    }

    /// A write the host makes to a page between two translations from it, with
    /// no flush and nothing translated at the written address yet: the second
    /// translation reads the page again.
    #[test]
    fn vm_translates_the_bytes_a_page_holds_now() {
        let Some(mut vm) = smc_setup() else { return };
        let (first, second) = (TEST_CODE, TEST_CODE + 0x100);
        vm.mem_write(first, &stub_code(1)).expect("write first");
        vm.mem_write(second, &stub_code(2)).expect("write second");
        assert_eq!(run_guest(&mut vm, first), 1);
        assert!(vm.map.word_of(second).is_none(), "not translated yet");
        vm.mem_write(second, &stub_code(3))
            .expect("rewrite the page");
        assert_eq!(run_guest(&mut vm, second), 3);
        assert_eq!(vm.steps, 0, "interpreter fallback");
    }

    /// Run `peer` on a second vCPU of `vm`'s session, which ends before this
    /// returns.
    fn on_a_peer<T: Send>(vm: &VmCpu, peer: impl FnOnce(&mut VmCpu) -> T + Send) -> T {
        let (shared, mem) = (vm.shared_vm(), Arc::clone(vm.guest_mem_arc()));
        std::thread::scope(|scope| {
            let peer = scope.spawn(move || {
                peer(&mut VmCpu::attach(shared, mem).expect("attach a second vCPU"))
            });
            peer.join().expect("the peer's assertions")
        })
    }

    fn stored(vm: &VmCpu, guest: u64) -> Arc<Template> {
        let unit = vm.vm.shared_arc().store.get(guest);
        unit.expect("the store has the unit")
    }

    /// Two vCPUs take turns patching a stub and running it, each through units
    /// the other one translated: both see every patch.
    #[test]
    fn vm_sees_a_patch_a_peer_made_to_code_they_share() {
        const OWN_CODE: u64 = 0x3000_0000;
        let Some(mut vm) = smc_setup_at(OWN_CODE) else {
            return;
        };
        let (stub, patcher) = (OWN_CODE, OWN_CODE + 0x2000);
        // `mov cl, [data]; mov [stub + 1], cl; call stub; ret`: the value comes
        // from the stack page, so the patcher itself never changes.
        let data = TEST_STACK + 0x100;
        let rel = |next: u64, to: u64| (to.wrapping_sub(next) as u32).to_le_bytes();
        let mut code = vec![0x8a, 0x0d];
        code.extend(rel(patcher + 6, data));
        code.extend([0x88, 0x0d]);
        code.extend(rel(patcher + 12, stub + 1));
        code.push(0xe8);
        code.extend(rel(patcher + 17, stub));
        code.push(0xc3);
        vm.mem_write(stub, &stub_code(0)).expect("write stub");
        vm.mem_write(patcher, &code).expect("write patcher");
        assert_eq!(run_guest(&mut vm, stub), 0);
        let first = stored(&vm, stub);

        let (to_peer, from_here) = std::sync::mpsc::channel::<u8>();
        let (to_here, from_peer) = std::sync::mpsc::channel::<Arc<Template>>();
        let (shared, mem) = (vm.shared_vm(), Arc::clone(vm.guest_mem_arc()));
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let mut peer = VmCpu::attach(shared, mem).expect("attach a second vCPU");
                for value in from_here {
                    assert_eq!(run_guest(&mut peer, stub), u64::from(value), "here's patch");
                    if value == 0 {
                        assert!(Arc::ptr_eq(&first, &stored(&peer, stub)), "not shared");
                    }
                    peer.mem_write(data, &[value + 1]).expect("write data");
                    assert_eq!(run_guest(&mut peer, patcher), u64::from(value) + 1);
                    to_here.send(stored(&peer, stub)).expect("the other side");
                }
            });
            for value in (0..40).step_by(2) {
                to_peer.send(value).expect("the peer's assertions");
                let theirs = from_peer.recv().expect("the peer's assertions");
                assert_eq!(run_guest(&mut vm, stub), u64::from(value) + 1, "the peer's");
                assert!(Arc::ptr_eq(&theirs, &stored(&vm, stub)), "not shared");
                vm.mem_write(data, &[value + 2]).expect("write data");
                assert_eq!(run_guest(&mut vm, patcher), u64::from(value) + 2);
            }
            drop(to_peer);
        });
    }

    /// A write the host makes for the guest faults nowhere and drops nothing, so
    /// only comparing the bytes keeps the store's old unit from running.
    #[test]
    fn vm_does_not_run_a_stored_unit_after_an_untrapped_write() {
        const OWN_CODE: u64 = 0x3010_0000;
        let Some(mut vm) = smc_setup_at(OWN_CODE) else {
            return;
        };
        // The instruction that changes sits past a page edge.
        let stub = OWN_CODE + 0xffd;
        vm.mem_write(stub, &stub_code(1)).expect("write stub");
        assert_eq!(run_guest(&mut vm, stub), 1);
        let old = stored(&vm, stub);
        let generation = vm.vm.code_generation();
        vm.mem_write(stub + 3, &[1]).expect("write unnoticed");
        assert_eq!(vm.vm.code_generation(), generation, "nothing told the peer");
        on_a_peer(&vm, |peer| {
            assert_eq!(run_guest(peer, stub), 0x0001_0001);
            assert!(!Arc::ptr_eq(&old, &stored(peer, stub)), "replaced");
        });
        // The same on this vCPU once its cache has lost the unit.
        vm.evict().expect("evict");
        assert_eq!(run_guest(&mut vm, stub), 0x0001_0001);
    }

    /// The lookup table and the `ymm` page in a shared unit are those of the
    /// vCPU that runs it, not of the one that translated it.
    #[test]
    fn vm_a_shared_unit_uses_the_state_of_the_vcpu_it_runs_on() {
        const OWN_CODE: u64 = 0x3020_0000;
        let Some(mut vm) = smc_setup_at(OWN_CODE) else {
            return;
        };
        // `vpcmpeqb ymm0, ymm0, ymm0; ret`
        vm.mem_write(OWN_CODE, &[0xc5, 0xfd, 0x74, 0xc0, 0xc3])
            .expect("write");
        run_guest(&mut vm, OWN_CODE);
        assert_eq!(vm.vm.ymm_hi()[0], u128::MAX);
        let unit = stored(&vm, OWN_CODE);
        on_a_peer(&vm, |peer| {
            assert_eq!(peer.vm.ymm_hi()[0], 0);
            run_guest(peer, OWN_CODE);
            assert!(Arc::ptr_eq(&unit, &stored(peer, OWN_CODE)), "not shared");
            assert_eq!(peer.vm.ymm_hi()[0], u128::MAX);
            assert_eq!(peer.steps, 0, "interpreter fallback");
        });
    }

    /// Two guest processes have their own memory at one address: they share a
    /// unit while the bytes agree, and each runs its own when they do not.
    #[test]
    fn vm_guest_processes_share_a_unit_only_for_equal_bytes() {
        const OWN_CODE: u64 = 0x3030_0000;
        let Some(mut vm) = smc_setup_at(OWN_CODE) else {
            return;
        };
        vm.mem_write(OWN_CODE, &stub_code(1)).expect("write stub");
        assert_eq!(run_guest(&mut vm, OWN_CODE), 1);
        let unit = stored(&vm, OWN_CODE);
        std::thread::scope(|scope| {
            let other = scope.spawn(|| {
                let mut other = smc_setup_at(OWN_CODE).expect("a second session");
                other.mem_write(OWN_CODE, &stub_code(1)).expect("write");
                assert_eq!(run_guest(&mut other, OWN_CODE), 1);
                assert!(Arc::ptr_eq(&unit, &stored(&other, OWN_CODE)), "not shared");
                other.mem_write(OWN_CODE, &stub_code(2)).expect("write");
                other.evict().expect("evict");
                assert_eq!(run_guest(&mut other, OWN_CODE), 2);
            });
            other.join().expect("the other session's assertions");
        });
        vm.evict().expect("evict");
        assert_eq!(run_guest(&mut vm, OWN_CODE), 1);
    }

    /// Two guest processes that map one laid-out image see its bytes, and what
    /// either writes, from guest code or from the host, stays its own.
    #[test]
    fn vm_an_image_mapped_from_a_file_is_copied_on_write() {
        const IMAGE: u64 = 0x2100_0000;
        const SIZE: usize = 0x1_0000;
        let name = format!("wie-image-file-{}", std::process::id());
        let path = std::env::temp_dir().join(name);
        // `mov byte [rip + 0x4000 - 7], 9`, then the stub; 5s on the later pages.
        let mut bytes = vec![5_u8; SIZE];
        bytes[..7].copy_from_slice(&[0xc6, 0x05, 0xf9, 0x3f, 0, 0, 9]);
        bytes[7..7 + stub_code(1).len()].copy_from_slice(&stub_code(1));
        std::fs::write(&path, &bytes).expect("write the image");
        let file = std::fs::File::open(&path).expect("open the image");
        let load = |vm: &mut VmCpu| {
            let mapped = vm.mem_map_image_file(IMAGE, SIZE, RwxPerms::ALL, &file);
            assert!(mapped.expect("map the image"));
        };
        let byte = |vm: &mut VmCpu, at: u64| {
            let mut out = [0];
            vm.mem_read(IMAGE + at, &mut out).expect("read");
            out[0]
        };
        if let Some(mut vm) = smc_setup() {
            load(&mut vm);
            assert_eq!(byte(&mut vm, 0x4000), 5);
            std::thread::scope(|scope| {
                let other = scope.spawn(|| {
                    let mut other = smc_setup().expect("a second session");
                    load(&mut other);
                    // The guest writes one page and the host another.
                    assert_eq!(run_guest(&mut other, IMAGE), 1);
                    other.mem_write(IMAGE + 0x8000, &[8]).expect("write");
                    assert_eq!(byte(&mut other, 0x4000), 9);
                    assert_eq!(byte(&mut other, 0x8000), 8);
                });
                other.join().expect("the other session's assertions");
            });
            assert_eq!(byte(&mut vm, 0x4000), 5);
            assert_eq!(byte(&mut vm, 0x8000), 5);
            assert_eq!(run_guest(&mut vm, IMAGE), 1);
            assert_eq!(byte(&mut vm, 0x4000), 9);
        }
        assert!(std::fs::read(&path).expect("read back") == bytes, "written");
        std::fs::remove_file(path).expect("clean up");
    }

    /// A code page freed and allocated again at the same address runs the new
    /// bytes, and a free of a page that never held code publishes no drop.
    #[test]
    fn vm_sees_a_code_page_remapped_at_its_address() {
        use crate::mem::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE};
        let Some(mut vm) = smc_setup() else { return };
        let at = 0x2000_0000;
        let map = |vm: &mut VmCpu, at| {
            vm.virtual_alloc(at, 0x1_0000, MEM_RESERVE | MEM_COMMIT, RWX_PROTECT)
                .expect("alloc")
        };
        assert_eq!(map(&mut vm, at), at);
        vm.mem_write(at, &stub_code(1)).expect("write");
        assert_eq!(run_guest(&mut vm, at), 1);
        vm.virtual_free(at, 0, MEM_RELEASE).expect("free");
        assert_eq!(map(&mut vm, at), at);
        vm.mem_write(at, &stub_code(2)).expect("write again");
        assert_eq!(run_guest(&mut vm, at), 2, "the remapped page");

        let data = map(&mut vm, at + 0x10_0000);
        let generation = vm.vm.code_generation();
        vm.virtual_free(data, 0, MEM_RELEASE).expect("free data");
        assert_eq!(vm.vm.code_generation(), generation, "a data page's drop");
    }

    /// A callee that patches the code its caller returns to: the return runs the
    /// new bytes, although the call pushed the old translation's address on the
    /// shadow stack.
    #[test]
    fn vm_returns_into_the_bytes_a_callee_patched() {
        let Some(mut vm) = smc_setup() else { return };
        let (caller, callee) = (TEST_CODE, TEST_CODE + 0x2000);
        // `call callee; mov eax, 1; ret`
        let mut code = vec![0xe8];
        code.extend_from_slice(&0x1ffb_u32.to_le_bytes());
        code.extend(stub_code(1));
        vm.mem_write(caller, &code).expect("write caller");
        // `mov dword ptr [rip - 0x2004], 3; ret`: the immediate at `caller + 6`.
        let mut patch = vec![0xc7, 0x05];
        patch.extend_from_slice(&(-0x2004_i32).to_le_bytes());
        patch.extend_from_slice(&3_u32.to_le_bytes());
        patch.push(0xc3);
        vm.mem_write(callee, &patch).expect("write callee");
        assert_eq!(run_guest(&mut vm, caller), 3);
        assert_eq!(vm.steps, 0, "interpreter fallback");
    }

    /// Between losing its mark and the drop being published, a page still counts
    /// as code: a peer that frees it then must not skip its own drop.
    #[test]
    fn vm_counts_a_page_as_code_until_its_drop_is_published() {
        let Some(mut vm) = smc_setup() else { return };
        vm.mem_write(TEST_CODE, &stub_code(1)).expect("write");
        assert_eq!(run_guest(&mut vm, TEST_CODE), 1);
        let page = TEST_CODE & !(crate::mem::PAGE_SIZE - 1);
        let shared = vm.vm.shared_arc();
        let mut mirror = shared.mirror();
        assert!(mirror.reclaim_code(&mut vm.vm, page).expect("reclaim"));
        assert!(mirror.holds_code(TEST_CODE, 1), "not published yet");
        mirror.drop_published(page);
        assert!(!mirror.holds_code(TEST_CODE, 1));
    }

    /// An instruction across two pages is served from both copies, and a unit
    /// that visits more pages than are kept at once still reads each correctly.
    #[test]
    fn code_pages_serve_straddles_and_reuse_their_buffers() {
        let mut code = CodePages::default();
        let mut loads = Vec::new();
        let mut fetch = |code: &mut CodePages, ip: u64| {
            let mut out = [0_u8; 15];
            let got = code
                .fetch(ip, &mut out, |page, bytes| {
                    loads.push(page);
                    bytes.fill((page >> 12) as u8);
                    // Page 0x20 holds no code.
                    Ok(page != 0x2_0000)
                })
                .expect("fetch");
            out[..got].to_vec()
        };
        assert_eq!(fetch(&mut code, 0x1000), [1; 15]);
        let mut both = vec![1; 5];
        both.extend([2; 10]);
        assert_eq!(fetch(&mut code, 0x1ffb), both);
        assert_eq!(fetch(&mut code, 0x1fff), [&[1][..], &[2; 14]].concat());
        for page in 3..=0x1f_u64 {
            assert_eq!(fetch(&mut code, page << 12), [page as u8; 15]);
        }
        assert_eq!(fetch(&mut code, 0x1000), [1; 15], "replaced, so re-read");
        assert_eq!(fetch(&mut code, 0x1_fffc), [0x1f; 4], "ends at the edge");
        assert!(fetch(&mut code, 0x2_0000).is_empty());
        assert_eq!(loads.iter().filter(|&&page| page == 0x2000).count(), 1);
    }

    /// A publish must not swallow a peer's event it has not applied.
    ///
    /// [`VmCpu::publish_invalidation`] records the generation it has seen so its
    /// own event does not come back to it. Recording `code_generation()` instead
    /// moves past every event *between* its own drop and that load, and a peer's
    /// drop that lands there is applied by nobody: the translation it named
    /// stays live with nothing left to ask for it again, which is the one way a
    /// stale unit can outlive the write that made it stale.
    #[test]
    fn a_publish_keeps_a_peer_event_it_has_not_applied() {
        let Some(mut vm) = smc_setup() else { return };
        let stub = TEST_CODE;
        vm.mem_write(stub, &stub_code(1)).expect("write stub");
        assert_eq!(run_guest(&mut vm, stub), 1, "the stub runs");
        assert!(vm.map.word_of(stub).is_some(), "the stub is translated");

        // A peer thread drops the stub's page. This engine has not caught up.
        let page = stub & !(crate::mem::PAGE_SIZE - 1);
        vm.vm
            .publish_code_drop(CodeDrop::Ranges(vec![(page, page + crate::mem::PAGE_SIZE)]));

        // This engine publishes a drop of its own, of an unrelated page.
        vm.drop_range(TEST_CODE + 0x2000, crate::mem::PAGE_SIZE);

        vm.catch_up().expect("catch up");
        assert!(
            vm.map.word_of(stub).is_none(),
            "the peer's drop must still be applied after publishing our own"
        );
    }

    /// Code and data on one 4 KiB page: the patcher shares its page with the
    /// stub it patches, so the store's fault drops the translation of the block
    /// that is running.
    ///
    /// This is the case a resumed unit would corrupt: the ARM64 store trapped
    /// before it retired, and the code cache words are left alone
    /// ([`VmCpu::drop_range`]), so the store could be re-run in place — but the
    /// unit still holds the direct branches it compiled into what the store
    /// invalidated, so it is abandoned instead (see the `Staged::Store` arm in
    /// `run_until_stop`).
    #[test]
    fn vm_sees_a_store_to_code_on_the_page_it_is_running_from() {
        let Some(mut vm) = smc_setup() else { return };
        let stub = TEST_CODE;
        let patcher = TEST_CODE + 0x100;
        assert_eq!(stub & !0xfff, patcher & !0xfff, "same page");
        vm.mem_write(stub, &stub_code(1)).expect("write stub");
        vm.mem_write(patcher, &patcher_code(patcher, stub, 2))
            .expect("write patcher");

        assert_eq!(run_guest(&mut vm, stub), 1, "the stub before the patch");
        assert_eq!(
            run_guest(&mut vm, patcher),
            2,
            "the stub after the patch, from the page it shares with it"
        );
        assert!(vm.faults >= 1, "the store never faulted into stage 1");
    }

    /// Each store form a real guest patched translated code with — the
    /// encodings its interpreter-fallback warnings named — writes a stub on
    /// another page and runs natively: the fault drops the stub's page and the
    /// store re-enters translated, with no interpreter step. The `vmovdqu`
    /// straddles the page before the stub's, which holds no code, so only its
    /// upper half lands on the protected page.
    #[test]
    fn vm_runs_a_store_to_translated_code_on_another_page_natively() {
        let Some(mut vm) = smc_setup() else { return };
        let data = TEST_STACK;
        // `mov reg, imm64` for the REX.W `b8+r` form; `rex` picks the bank.
        fn mov_imm64(rex: u8, reg: u8, value: u64) -> Vec<u8> {
            let mut code = vec![rex, 0xb8 + reg];
            code.extend_from_slice(&value.to_le_bytes());
            code
        }
        // The stub's bytes after the patch: `mov eax, 2; ret`, then `nop`s so
        // an 8- or 32-byte store leaves a runnable stub behind it.
        let mut patched = stub_code(2);
        patched.resize(16, 0x90);
        let wide = u64::from_le_bytes(patched[1..9].try_into().expect("8 bytes"));
        let ymm_stub = TEST_CODE + 0x1000;
        let mut ymm_image = vec![0xcc_u8; 16];
        ymm_image.extend_from_slice(&patched);
        vm.mem_write(data, &ymm_image).expect("write ymm source");
        // (name, stub, setup + store). Every store writes `stub + 1` onwards,
        // except the `vmovdqu`, which writes `stub - 16 .. stub + 16`.
        let cases: [(&str, u64, Vec<u8>); 4] = [
            ("mov [rsi], r15", TEST_CODE + 0x1100, {
                let mut code = mov_imm64(0x48, 6, TEST_CODE + 0x1101);
                code.extend(mov_imm64(0x49, 7, wide));
                code.extend([0x4c, 0x89, 0x3e]);
                code
            }),
            ("mov byte [r11], imm8", TEST_CODE + 0x1200, {
                let mut code = mov_imm64(0x49, 3, TEST_CODE + 0x1201);
                code.extend([0x41, 0xc6, 0x03, 0x02]);
                code
            }),
            ("mov dword [rax], imm32", TEST_CODE + 0x1300, {
                let mut code = mov_imm64(0x48, 0, TEST_CODE + 0x1301);
                code.extend([0xc7, 0x00, 0x02, 0x00, 0x00, 0x00]);
                code
            }),
            ("vmovdqu [rcx+r9-0x40], ymm0", ymm_stub, {
                let mut code = mov_imm64(0x48, 2, data);
                code.extend([0xc5, 0xfe, 0x6f, 0x02]); // vmovdqu ymm0, [rdx]
                code.extend(mov_imm64(0x48, 1, ymm_stub - 16 + 0x40));
                code.extend([0x4d, 0x31, 0xc9]); // xor r9, r9
                code.extend([0xc4, 0xa1, 0x7e, 0x7f, 0x44, 0x09, 0xc0]);
                code
            }),
        ];
        for (index, (name, stub, store)) in cases.into_iter().enumerate() {
            let patcher = TEST_CODE + 0x2000 + 0x100 * index as u64;
            assert_ne!(stub & !0xfff, patcher & !0xfff, "{name}: different pages");
            let mut code = store;
            let call_at = patcher + code.len() as u64;
            let rel = i32::try_from(stub as i64 - (call_at as i64 + 5)).expect("rel32");
            code.push(0xe8);
            code.extend_from_slice(&rel.to_le_bytes());
            code.push(0xc3);
            vm.mem_write(stub, &stub_code(1)).expect("write stub");
            vm.mem_write(patcher, &code).expect("write patcher");

            assert_eq!(run_guest(&mut vm, stub), 1, "{name}: before the patch");
            let faults = vm.faults;
            assert_eq!(run_guest(&mut vm, patcher), 2, "{name}: after the patch");
            assert!(vm.faults > faults, "{name}: the store never faulted");
            assert_eq!(vm.steps, 0, "{name}: interpreter fallback");
        }
        let mut low = [0_u8; 16];
        vm.mem_read(ymm_stub - 16, &mut low).expect("read low half");
        assert_eq!(low, [0xcc; 16], "vmovdqu: the half below the code page");
    }

    /// The VEX encoding of one `vpmov` form in the `0F 38` map: `wide` picks the
    /// 256-bit width and `modrm` names the destination and the source.
    fn vex_pmov(opcode: u8, wide: bool, modrm: u8) -> [u8; 5] {
        [0xC4, 0xE2, if wide { 0x7D } else { 0x79 }, opcode, modrm]
    }

    /// `vperm2i128`/`vperm2f128` on `0F 3A`: `ymm{dest}, ymm{first},
    /// ymm{second}/m256, imm8`. The first source is `vvvv`, so its number is
    /// stored inverted.
    fn vex_perm2x128(
        opcode: u8,
        dest: u8,
        first: u8,
        second: u8,
        memory: bool,
        imm: u8,
    ) -> [u8; 6] {
        let modrm = if memory {
            (dest << 3) | 0x01
        } else {
            0xC0 | (dest << 3) | second
        };
        [0xC4, 0xE3, (!first & 0x0f) << 3 | 0x05, opcode, modrm, imm]
    }

    /// Differential VM-vs-iced test for `vpmovzx*`/`vpmovsx*` (all twelve, both
    /// VEX widths, both source shapes) and for `vperm2i128`.
    ///
    /// The 256-bit widenings are the forms the per-lane twin pass cannot do: the
    /// destination's high lane is widened from the *low* 128 bits of the source,
    /// so a lowering that read the source's own upper half would put garbage
    /// there. The source's upper half is therefore filled with a pattern the
    /// result would show, not with zero.
    #[test]
    fn vm_vex_pmov_and_perm2i128_match_iced_without_fallback() {
        let mut vm = match VmCpu::open() {
            Ok(vm) => vm,
            Err(err) if err.contains("0xfae94007") => return,
            Err(err) => panic!("open VmCpu: {err}"),
        };
        let mut iced = IcedCpu::open_x86_64();
        for cpu in [&mut vm as &mut dyn CpuEngine, &mut iced] {
            cpu.mem_map(TEST_CODE, 0x4000, RwxPerms::ALL)
                .expect("map code");
            cpu.mem_map(TEST_STACK, 0x4000, RwxPerms::READ_WRITE)
                .expect("map stack");
            cpu.mem_map(TEST_DATA, 0x2000, RwxPerms::READ_WRITE)
                .expect("map data");
        }
        // Every byte value appears, so a zero extension and a sign extension
        // cannot agree by accident.
        let mut data = [0_u8; 32];
        for (i, byte) in data.iter_mut().enumerate() {
            *byte = (0x80_u32 + i as u32 * 13) as u8;
        }
        let upper = 0xDEAD_BEEF_CAFE_BABE_1122_3344_5566_7788_u128;
        let entry = TEST_CODE;

        // ── vpmovzx/vpmovsx: six widening pairs, sign and zero, both widths ──
        for (suffix, zero_opcode, from_log2, to_log2) in [
            ("bw", 0x30, 0, 1),
            ("bd", 0x31, 0, 2),
            ("bq", 0x32, 0, 3),
            ("wd", 0x33, 1, 2),
            ("wq", 0x34, 1, 3),
            ("dq", 0x35, 2, 3),
        ] {
            for signed in [false, true] {
                let opcode = if signed {
                    zero_opcode - 0x10
                } else {
                    zero_opcode
                };
                for wide in [false, true] {
                    let elements = (if wide { 256 } else { 128 }) >> (to_log2 + 3);
                    let bytes = elements << from_log2;
                    let name = format!(
                        "VEX_Vpmov{}x{suffix}_{}_xmmm{}",
                        if signed { "s" } else { "z" },
                        if wide { "ymm" } else { "xmm" },
                        bytes * 8
                    );
                    for memory in [false, true] {
                        // `xmm2` is the destination, `xmm1` the source register,
                        // `[rcx]` the source memory.
                        let modrm = if memory {
                            (2 << 3) | 0x01
                        } else {
                            0xC0 | (2 << 3) | 1
                        };
                        let mut code = vex_pmov(opcode, wide, modrm).to_vec();
                        code.push(0xc3);
                        // The decode is what says these bytes are the form the
                        // case claims: otherwise a mis-encoded byte is compared
                        // as whatever it happens to be, and passes.
                        let decoded =
                            Decoder::with_ip(64, &code[..5], entry, DecoderOptions::NONE).decode();
                        assert_eq!(format!("{:?}", decoded.code()), name, "{signed} {memory}");
                        for cpu in [&mut vm as &mut dyn CpuEngine, &mut iced] {
                            cpu.mem_write(entry, &code).expect("write code");
                            cpu.mem_write(TEST_DATA, &data).expect("write data");
                        }
                        let mut ctx = ThreadContext::new();
                        ctx.gpr[1] = TEST_DATA; // rcx
                        ctx.xmm[1] = u128::from_le_bytes(data[..16].try_into().expect("16 bytes"));
                        ctx.ymm_hi[1] = upper;
                        ctx.xmm[2] = 0x5555_5555_5555_5555_5555_5555_5555_5555;
                        ctx.ymm_hi[2] = 0xAAAA_AAAA_AAAA_AAAA_AAAA_AAAA_AAAA_AAAA;
                        let (vm_ctx, iced_ctx) = run_slot(&mut vm, &mut iced, entry, &ctx);
                        let what =
                            format!("{name} ({})", if memory { "memory" } else { "register" });
                        assert_eq!(vm.steps, 0, "{what}: interpreter fallback");
                        assert_eq!(vm_ctx.xmm[2], iced_ctx.xmm[2], "{what}: low lane");
                        assert_eq!(vm_ctx.ymm_hi[2], iced_ctx.ymm_hi[2], "{what}: high lane");
                        assert_eq!(vm_ctx.xmm[1], iced_ctx.xmm[1], "{what}: source");
                        assert_eq!(vm_ctx.ymm_hi[1], iced_ctx.ymm_hi[1], "{what}: source upper");
                    }
                }
            }
        }

        // ── the destination is also the source: the low lane is written last ──
        for (name, bytes) in [
            ("vpmovzxbw ymm0,xmm0", vex_pmov(0x30, true, 0xC0).to_vec()),
            ("vpmovsxwd ymm0,xmm0", vex_pmov(0x23, true, 0xC0).to_vec()),
        ] {
            let mut code = bytes;
            code.push(0xc3);
            for cpu in [&mut vm as &mut dyn CpuEngine, &mut iced] {
                cpu.mem_write(entry, &code).expect("write code");
            }
            let mut ctx = ThreadContext::new();
            ctx.xmm[0] = u128::from_le_bytes(data[..16].try_into().expect("16 bytes"));
            ctx.ymm_hi[0] = upper;
            let (vm_ctx, iced_ctx) = run_slot(&mut vm, &mut iced, entry, &ctx);
            assert_eq!(vm.steps, 0, "{name}: interpreter fallback");
            assert_eq!(vm_ctx.xmm[0], iced_ctx.xmm[0], "{name}: low lane");
            assert_eq!(vm_ctx.ymm_hi[0], iced_ctx.ymm_hi[0], "{name}: high lane");
        }

        // ── the per-lane ops the twin pass now takes in their 256-bit form:
        // `movsldup`/`movshdup` (F3 0F 12/16) and `vpblendw` (0F 3A 0E) ──
        for (name, opcode) in [
            ("VEX_Vmovsldup_ymm_ymmm256", 0x12_u8),
            ("VEX_Vmovshdup_ymm_ymmm256", 0x16),
        ] {
            for memory in [false, true] {
                let modrm = if memory {
                    (0 << 3) | 0x01
                } else {
                    0xC0 | (0 << 3) | 1
                };
                // `vvvv` unused, `L` set, `pp` = F3.
                let mut code = [0xC4, 0xE1, 0x7E, opcode, modrm].to_vec();
                code.push(0xc3);
                let decoded =
                    Decoder::with_ip(64, &code[..5], entry, DecoderOptions::NONE).decode();
                assert_eq!(format!("{:?}", decoded.code()), name);
                for cpu in [&mut vm as &mut dyn CpuEngine, &mut iced] {
                    cpu.mem_write(entry, &code).expect("write code");
                    cpu.mem_write(TEST_DATA, &data).expect("write data");
                }
                let mut ctx = ThreadContext::new();
                ctx.gpr[1] = TEST_DATA; // rcx
                ctx.xmm[1] = u128::from_le_bytes(data[..16].try_into().expect("16 bytes"));
                ctx.ymm_hi[1] = upper;
                let (vm_ctx, iced_ctx) = run_slot(&mut vm, &mut iced, entry, &ctx);
                let what = format!("{name} ({memory})");
                assert_eq!(vm.steps, 0, "{what}: interpreter fallback");
                assert_eq!(vm_ctx.xmm[0], iced_ctx.xmm[0], "{what}: low lane");
                assert_eq!(vm_ctx.ymm_hi[0], iced_ctx.ymm_hi[0], "{what}: high lane");
            }
        }
        // `vpblendw`'s eight immediate bits are the eight words of each lane, so
        // the same imm runs in both passes; the ones chosen mix lanes and edges.
        for imm in [0x00_u8, 0x0f, 0xf0, 0xa5, 0x5a, 0xff] {
            for memory in [false, true] {
                let modrm = if memory {
                    (0 << 3) | 0x01
                } else {
                    0xC0 | (0 << 3) | 2
                };
                let mut code = [0xC4, 0xE3, 0x7D, 0x0E, modrm, imm].to_vec();
                code.push(0xc3);
                let decoded =
                    Decoder::with_ip(64, &code[..6], entry, DecoderOptions::NONE).decode();
                assert_eq!(
                    format!("{:?}", decoded.code()),
                    "VEX_Vpblendw_ymm_ymm_ymmm256_imm8"
                );
                for cpu in [&mut vm as &mut dyn CpuEngine, &mut iced] {
                    cpu.mem_write(entry, &code).expect("write code");
                    cpu.mem_write(TEST_DATA, &data).expect("write data");
                }
                let mut ctx = ThreadContext::new();
                ctx.gpr[1] = TEST_DATA; // rcx
                ctx.xmm[0] = u128::from_le_bytes(data[..16].try_into().expect("16 bytes"));
                ctx.ymm_hi[0] = upper;
                ctx.xmm[2] = u128::from_le_bytes(data[16..].try_into().expect("16 bytes"));
                ctx.ymm_hi[2] = upper ^ u128::MAX;
                let (vm_ctx, iced_ctx) = run_slot(&mut vm, &mut iced, entry, &ctx);
                let what = format!("vpblendw {imm:#04x} ({memory})");
                assert_eq!(vm.steps, 0, "{what}: interpreter fallback");
                assert_eq!(vm_ctx.xmm[0], iced_ctx.xmm[0], "{what}: low lane");
                assert_eq!(vm_ctx.ymm_hi[0], iced_ctx.ymm_hi[0], "{what}: high lane");
            }
        }

        // ── the 128-bit lane permutes: every selector pair, both zeroing bits,
        // both source shapes ──
        for (name, opcode) in [
            ("VEX_Vperm2i128_ymm_ymm_ymmm256_imm8", 0x46_u8),
            ("VEX_Vperm2f128_ymm_ymm_ymmm256_imm8", 0x06),
        ] {
            for memory in [false, true] {
                for low_sel in 0..4_u8 {
                    for high_sel in 0..4_u8 {
                        for zero in [0, 0x08, 0x80, 0x88_u8] {
                            let imm = low_sel | (high_sel << 4) | zero;
                            let bytes = vex_perm2x128(opcode, 0, 1, 2, memory, imm);
                            let mut code = bytes.to_vec();
                            code.push(0xc3);
                            let decoded =
                                Decoder::with_ip(64, &code[..6], entry, DecoderOptions::NONE)
                                    .decode();
                            assert_eq!(format!("{:?}", decoded.code()), name);
                            for cpu in [&mut vm as &mut dyn CpuEngine, &mut iced] {
                                cpu.mem_write(entry, &code).expect("write code");
                                cpu.mem_write(TEST_DATA, &data).expect("write data");
                            }
                            let mut ctx = ThreadContext::new();
                            ctx.gpr[1] = TEST_DATA; // rcx
                            ctx.xmm[1] =
                                u128::from_le_bytes(data[..16].try_into().expect("16 bytes"));
                            ctx.ymm_hi[1] = upper;
                            ctx.xmm[2] =
                                u128::from_le_bytes(data[16..].try_into().expect("16 bytes"));
                            ctx.ymm_hi[2] = upper ^ u128::MAX;
                            let (vm_ctx, iced_ctx) = run_slot(&mut vm, &mut iced, entry, &ctx);
                            let what = format!("{name} {imm:#04x} ({memory})");
                            assert_eq!(vm.steps, 0, "{what}: interpreter fallback");
                            assert_eq!(vm_ctx.xmm[0], iced_ctx.xmm[0], "{what}: low lane");
                            assert_eq!(vm_ctx.ymm_hi[0], iced_ctx.ymm_hi[0], "{what}: high lane");
                        }
                    }
                }
            }
        }

        // ── vperm2i128 whose destination is one of its own sources ──
        for (dest, first, second, imm) in [(1, 1, 2, 0x02), (2, 1, 2, 0x31), (1, 1, 2, 0x21)] {
            let mut code = vex_perm2x128(0x46, dest, first, second, false, imm).to_vec();
            code.push(0xc3);
            for cpu in [&mut vm as &mut dyn CpuEngine, &mut iced] {
                cpu.mem_write(entry, &code).expect("write code");
            }
            let mut ctx = ThreadContext::new();
            ctx.xmm[1] = u128::from_le_bytes(data[..16].try_into().expect("16 bytes"));
            ctx.ymm_hi[1] = upper;
            ctx.xmm[2] = u128::from_le_bytes(data[16..].try_into().expect("16 bytes"));
            ctx.ymm_hi[2] = upper ^ u128::MAX;
            let (vm_ctx, iced_ctx) = run_slot(&mut vm, &mut iced, entry, &ctx);
            let what = format!("vperm2i128 ymm{dest} = ymm{first}, ymm{second}, {imm:#04x}");
            assert_eq!(vm.steps, 0, "{what}: interpreter fallback");
            let d = usize::from(dest);
            assert_eq!(vm_ctx.xmm[d], iced_ctx.xmm[d], "{what}: low lane");
            assert_eq!(vm_ctx.ymm_hi[d], iced_ctx.ymm_hi[d], "{what}: high lane");
        }
    }

    /// An encoding the host CPU rejects is refused as an access violation, and
    /// the words at the faulting `pc` name it.
    ///
    /// This is the `EC` 0 refusal VSCodium produces: no data-abort status, `FAR`
    /// UNKNOWN, and a guest address that is not what the instruction touched.
    /// The instruction is the only evidence, so the diagnostic that logs it
    /// ([`VmCpu::code_around`]) is what the test pins.
    #[test]
    fn vm_refused_undefined_encoding_is_named_from_the_code_cache() {
        let mut vm = match VmCpu::open() {
            Ok(vm) => vm,
            Err(err) if err.contains("0xfae94007") => return,
            Err(err) => panic!("open VmCpu: {err}"),
        };
        let mut iced = IcedCpu::open_x86_64();
        for cpu in [&mut vm as &mut dyn CpuEngine, &mut iced] {
            cpu.mem_map(TEST_CODE, 0x4000, RwxPerms::ALL)
                .expect("map code");
            cpu.mem_map(TEST_STACK, 0x4000, RwxPerms::READ_WRITE)
                .expect("map stack");
            cpu.mem_map(TEST_DATA, 0x2000, RwxPerms::READ_WRITE)
                .expect("map data");
        }
        let code = [0x89, 0xc8, 0xc3]; // mov eax, ecx; ret
        vm.mem_write(TEST_CODE, &code).expect("write code");
        let mut ctx = ThreadContext::new();
        ctx.gpr[1] = 0x1234;
        let (vm_ctx, _) = run_slot(&mut vm, &mut iced, TEST_CODE, &ctx);
        assert_eq!(vm_ctx.gpr[0], 0x1234, "the unit did not run");

        // An `ushll` with the reserved bit 28 set: a word no CPU implements.
        let word = vm.map.word_of(TEST_CODE).expect("translated");
        let undefined = 0x3F08_A617;
        vm.vm.write_code(vm.vm.code_offset(word), &[undefined]);
        let rsp = TEST_STACK + 0x3000;
        vm.mem_write(rsp, &TEST_SENTINEL.to_le_bytes())
            .expect("sentinel");
        let mut run_ctx = ctx.clone();
        run_ctx.gpr[4] = rsp;
        run_ctx.rip = TEST_CODE;
        vm.restore_thread_context(&run_ctx);
        let hook = vm
            .run_until_stop(
                TEST_CODE,
                TEST_SENTINEL,
                0,
                0,
                TEST_SENTINEL,
                TEST_SENTINEL + 0x1000,
            )
            .expect("vm run");
        assert!(hook.invalid_memory.hit, "the refusal is the guest's");
        assert_eq!(
            hook.invalid_memory.access_type, 0,
            "no ISS to read a type from"
        );
        // `FAR` is UNKNOWN for this class, so the code cache is the evidence.
        let mut around = [0_u32; 6];
        let at = vm.code_around(vm.vm.last_exit_pc(), &mut around);
        assert_eq!(at, Some(0), "pc should be the first word of the unit");
        assert_eq!(around[0], undefined, "the word the host refused");
    }
}
