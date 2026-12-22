//! Process execution state: per-thread engine spawn/join and shared resources.
//!
//! Each guest thread runs on its own `CpuEngine` instance. Iced workers share
//! `Arc<RwLock<GuestMemory>>`; VM workers join the process's one `VmShared`
//! machine. WinAPI is always behind `Arc<Mutex<>>`. The
//! per-quantum state machine each worker drives lives in `crate::quantum`;
//! this module owns the worker loop, the shared `ProcessConfig` /
//! `ProcessResources`, and the spawn/join lifecycle.

use crate::hooks::{ResolvedFakeApi, SoftApiTable};
use crate::memory::RuntimeMemoryLayout;
use crate::quantum::{
    FastStop, QuantumCore, QuantumHooks, Reclaim, Step, dispatch_worker_policy, finish_tid,
    reclaim_after_park, release_before_park,
};
use crate::session::GuestTid;
use anyhow::{Context, Result};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use wie_cpu::activity::{self, Activity};
use wie_cpu::{CpuEngine, GuestMemory, IcedCpu, RunUntilHook};
use wie_winapi::port::{GuestHeap, PendingSpawn, WinApiState};

// ── Worker fault record ────────────────────────────────────────────────
//
// A worker that dies on an invalid guest access kills the guest's
// synchronization partners (they wait for a handshake that can never arrive),
// so the guest's own exit code is the *symptom* and the fault is the *cause*.
// Reporting only the exit code made one such bug look like a lost wake for two
// rounds of investigation: `mt_contention` exits 17 (“pingpong handshake
// mismatch”) because the worker that should have pinged was killed, and the
// 5-second wait that follows is the guest's own timeout, not the defect.
//
// So every worker fault is recorded once (count + the first fault's detail) and
// surfaced by the runtime profile report as well as at the site, which makes the
// cause readable without arithmetic on exit codes.

/// Worker faults observed in this process (atomics: bumped from worker threads).
static WORKER_FAULTS: AtomicU64 = AtomicU64::new(0);

/// Detail of the first worker fault (tid/rip/addr/size/direction/value).
static WORKER_FAULT_FIRST: Mutex<Option<String>> = Mutex::new(None);

/// How many workers have died on an invalid guest access.
#[must_use]
pub(crate) fn worker_fault_count() -> u64 {
    WORKER_FAULTS.load(Ordering::Relaxed)
}

/// The first worker fault's detail, if any worker has died on one.
#[must_use]
pub(crate) fn worker_fault_first() -> Option<String> {
    lock(&WORKER_FAULT_FIRST).clone()
}

/// Clear the fault record (a new guest run starts with a clean verdict).
pub(crate) fn reset_worker_faults() {
    WORKER_FAULTS.store(0, Ordering::Relaxed);
    *lock(&WORKER_FAULT_FIRST) = None;
}

/// Name a backend access-type code the way the guest sees it.
///
/// `wie_cpu` encodes these Unicorn-style (`exec::AccessType::as_i32`): 0 = read,
/// 1 = write, 16 = fetch. An unknown code is reported verbatim rather than
/// guessed, so a new encoding shows up in the log instead of being mislabelled.
/// `InvalidMemoryAccess::access_type` of an instruction fetch.
const ACCESS_FETCH: i32 = 16;

/// Whether a worker's invalid access is its ThreadProc returning into the
/// planted 0 return address: a *fetch* at 0. A data read or write at 0 is a
/// null-pointer fault, and taking it for a return exited the thread silently —
/// still holding whatever locks it had, which hung every peer waiting on them.
fn returned_into_zero(access: &wie_cpu::InvalidMemoryAccess) -> bool {
    access.hit && access.address == 0 && access.access_type == ACCESS_FETCH
}

fn access_direction(access_type: i32) -> String {
    match access_type {
        0 => "read".to_string(),
        1 => "write".to_string(),
        ACCESS_FETCH => "fetch".to_string(),
        other => format!("type={other}"),
    }
}

/// Record one worker fault and return its detail string.
fn record_worker_fault(detail: String) {
    WORKER_FAULTS.fetch_add(1, Ordering::Relaxed);
    let mut slot = lock(&WORKER_FAULT_FIRST);
    if slot.is_none() {
        *slot = Some(detail);
    }
}

/// Re-read the faulting address through the ordinary engine read path and
/// describe the answer in one token.
///
/// Reported as `ok` when the bytes read back fine, or `err:<reason>` with the
/// page map's own words (`unmapped`, `not committed`, `permission denied`) —
/// those three are different bugs and the log should not flatten them.
///
/// A read is used even when the fault was a write: the question is whether the
/// page *resolves* now, and a read answers it without touching guest state. The
/// probe runs microseconds after the verdict, so `ok` does not by itself prove
/// the page was mapped at fault time — it proves the refusal is not reproducible
/// from the same address through the same layer, which is what separates a
/// wrong verdict from a genuinely absent page.
fn re_probe_after_fault(engine: &mut dyn CpuEngine, address: u64, size: i32) -> String {
    let Ok(len) = usize::try_from(size) else {
        return format!("skip:size={size}");
    };
    if len == 0 || len > 64 || address == 0 {
        return format!("skip:size={size}");
    }
    let mut buf = [0u8; 64];
    match engine.mem_read(address, &mut buf[..len]) {
        Ok(()) => "ok".to_string(),
        Err(error) => {
            let text = error.to_string();
            // Keep the line one record long: the reason is the payload, the
            // repeated address is not.
            let reason: String = text.chars().take(80).collect();
            format!("err:{reason}")
        }
    }
}

// ── Lock helpers ───────────────────────────────────────────────────────

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Lock-free `shared_winapi` wait accumulators (Task 7 instrumentation).
///
/// Guest threads (primary pump + workers) and the host presenter contend
/// for the same `WinApiState` mutex. When runtime profiling is enabled each
/// **contended** acquisition (one that had to block; see [`lock_timed`]) times
/// its wait and records into the matching side's atomics; when disabled the
/// [`Self::enabled`] gate short-circuits before `Instant::now()`, so the hot
/// path pays one relaxed atomic load per lock acquisition and nothing else.
/// An uncontended acquisition records nothing in either mode, because it did
/// not wait — timing it measured the instrumentation, not the emulator.
#[derive(Debug)]
pub(crate) struct LockWaitStats {
    /// Profiling gate (set by the session when `WIE_RUNTIME_PROFILE` or
    /// `enable_frame_timing` activates).
    enabled: AtomicBool,
    /// Guest-side accumulated **blocking** wait nanoseconds (primary + worker
    /// threads). Uncontended acquisitions contribute zero, not their
    /// instrumentation cost.
    guest_total_ns: AtomicU64,
    /// Largest single guest-side wait (ns).
    guest_max_ns: AtomicU64,
    /// Guest-side **contended** acquisitions — every `lock_timed` that found
    /// the lock taken. `guest_total_ns / guest_waits` is their mean wait, which
    /// a total alone cannot state.
    guest_waits: AtomicU64,
    /// Fake VA of the handler that held `shared_winapi` when `guest_max_ns` was
    /// recorded (0 = the waiter observed no published holder).
    guest_max_holder_api_va: AtomicU64,
    /// Guest TID of that holder (0 = unnamed).
    guest_max_holder_tid: AtomicU64,
    /// Current holder of `shared_winapi`: fake VA of the handler running under
    /// the lock and the guest TID running it (both 0 when none is published).
    /// This is what makes a wait number attributable — see [`HolderMark`].
    holder_api_va: AtomicU64,
    holder_tid: AtomicU64,
    /// Presenter-side accumulated wait nanoseconds (host `GuestHandle`).
    presenter_total_ns: AtomicU64,
    /// Largest single presenter-side wait (ns).
    presenter_max_ns: AtomicU64,
}

impl LockWaitStats {
    /// Fresh, disabled accumulator (no timing until the session enables it).
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            enabled: AtomicBool::new(false),
            guest_total_ns: AtomicU64::new(0),
            guest_max_ns: AtomicU64::new(0),
            guest_waits: AtomicU64::new(0),
            guest_max_holder_api_va: AtomicU64::new(0),
            guest_max_holder_tid: AtomicU64::new(0),
            holder_api_va: AtomicU64::new(0),
            holder_tid: AtomicU64::new(0),
            presenter_total_ns: AtomicU64::new(0),
            presenter_max_ns: AtomicU64::new(0),
        }
    }

    /// Arm or disarm the timing gate.
    pub(crate) fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    /// Whether wait timing is active (the per-acquisition gate).
    #[must_use]
    pub(crate) fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Record one guest-side wait of `ns` nanoseconds whose holder is unknown.
    ///
    /// Test-only: production waits come from [`Self::record_guest_wait`], which
    /// carries the holder the report attributes them to.
    #[cfg(test)]
    pub(crate) fn record_guest(&self, ns: u64) {
        self.record_guest_wait(ns, 0, 0);
    }

    /// Record one guest-side wait of `ns` nanoseconds, attributed to the holder
    /// snapshot `(api_va, tid)` taken when the wait began.
    ///
    /// The holder travels with the **max**, not with every sample: only the
    /// attributing case is interesting, and storing on each wait would put two
    /// more stores on a path every contended acquisition takes. Two threads
    /// can race here and leave the max with either racer's holder — both were
    /// holding during this run, so the label stays honest.
    pub(crate) fn record_guest_wait(&self, ns: u64, api_va: u64, tid: u64) {
        self.guest_waits.fetch_add(1, Ordering::Relaxed);
        self.guest_total_ns.fetch_add(ns, Ordering::Relaxed);
        if bump_max(&self.guest_max_ns, ns) {
            self.guest_max_holder_api_va
                .store(api_va, Ordering::Relaxed);
            self.guest_max_holder_tid.store(tid, Ordering::Relaxed);
        }
    }

    /// Record one presenter-side wait of `ns` nanoseconds.
    pub(crate) fn record_presenter(&self, ns: u64) {
        self.presenter_total_ns.fetch_add(ns, Ordering::Relaxed);
        bump_max(&self.presenter_max_ns, ns);
    }

    /// The published holder of `shared_winapi` as `(api_va, tid)`, `(0, 0)`
    /// when no handler has published itself.
    #[must_use]
    pub(crate) fn holder(&self) -> (u64, u64) {
        (
            self.holder_api_va.load(Ordering::Relaxed),
            self.holder_tid.load(Ordering::Relaxed),
        )
    }

    fn set_holder(&self, api_va: u64, tid: u64) {
        self.holder_tid.store(tid, Ordering::Relaxed);
        // The VA last: a waiter that reads the VA has then also read the TID
        // it belongs to (`holder` loads them in that order, relaxed).
        self.holder_api_va.store(api_va, Ordering::Relaxed);
    }

    /// Publish `tid`'s handler at `api_va` as the `shared_winapi` holder for as
    /// long as the returned mark lives, so a waiter blocked right now can name
    /// it. `None` — and one relaxed atomic load, no stores — when profiling is
    /// off, and the handlers released by [`HolderMark::drop`] restore whatever
    /// was published before.
    pub(crate) fn mark_holder(&self, tid: u64, api_va: u64) -> Option<HolderMark<'_>> {
        self.enabled().then(|| {
            let previous = self.holder();
            self.set_holder(api_va, tid);
            HolderMark {
                stats: self,
                previous,
                api_va,
            }
        })
    }

    /// Relaxed snapshot of every accumulator (no lock taken).
    #[must_use]
    pub(crate) fn snapshot(&self) -> LockWaitSnapshot {
        LockWaitSnapshot {
            guest_total_ns: self.guest_total_ns.load(Ordering::Relaxed),
            guest_max_ns: self.guest_max_ns.load(Ordering::Relaxed),
            guest_waits: self.guest_waits.load(Ordering::Relaxed),
            max_holder_api_va: self.guest_max_holder_api_va.load(Ordering::Relaxed),
            max_holder_tid: self.guest_max_holder_tid.load(Ordering::Relaxed),
            presenter_total_ns: self.presenter_total_ns.load(Ordering::Relaxed),
            presenter_max_ns: self.presenter_max_ns.load(Ordering::Relaxed),
        }
    }
}

impl Default for LockWaitStats {
    fn default() -> Self {
        Self::new()
    }
}

/// Marks `(tid, api_va)` as the `shared_winapi` holder for its lifetime and
/// restores the previous holder on drop.
///
/// Taken around a locked handler dispatch (see `quantum::handle_hook`): the
/// mutex itself cannot say who owns it, so a waiter blocked inside
/// [`lock_timed`] would otherwise record a duration with no owner — which is
/// exactly the number that cannot be acted on. The mark is created while the
/// guard is held and dropped after the handler returns, so the published owner
/// is the API whose code is running under the lock.
pub(crate) struct HolderMark<'a> {
    stats: &'a LockWaitStats,
    /// Holder published before this mark (`(0, 0)` at the outermost handler).
    previous: (u64, u64),
    /// The VA this mark published, to recognise its own value at drop.
    api_va: u64,
}

impl Drop for HolderMark<'_> {
    fn drop(&mut self) {
        // Restore only while the mark is still the published holder: a peer
        // that took the lock (and published itself) after this handler released
        // it keeps its own attribution instead of being cleared by ours.
        if self.stats.holder_api_va.load(Ordering::Relaxed) == self.api_va {
            self.stats.set_holder(self.previous.0, self.previous.1);
        }
    }
}

/// Point-in-time copy of the lock-wait accumulators (read for the report).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct LockWaitSnapshot {
    /// Guest-side accumulated wait nanoseconds.
    pub guest_total_ns: u64,
    /// Largest single guest-side wait (ns).
    pub guest_max_ns: u64,
    /// Guest-side contended acquisitions (one per blocked `lock_timed`).
    pub guest_waits: u64,
    /// Fake VA of the handler holding the lock when `guest_max_ns` was set.
    pub max_holder_api_va: u64,
    /// Guest TID of that holder.
    pub max_holder_tid: u64,
    /// Presenter-side accumulated wait nanoseconds.
    pub presenter_total_ns: u64,
    /// Largest single presenter-side wait (ns).
    pub presenter_max_ns: u64,
}

// ── Worker engine wall-time accounting ────────────────────────────────

/// Worker-engine wall-time accumulators behind the `WIE_RUNTIME_PROFILE`
/// `workers:` report line.
///
/// The session profile's `emu_ms` / `handler_ms` fold the PRIMARY engine only
/// (the pump hooks are the primary's), so a multithreaded guest's worker
/// engines were invisible: `mt_stress` reported ~24 ms of wall with ~0.5 ms
/// accounted, the workers' whole busy time hiding inside the primary's
/// `idle_residency_ms`. Each worker's quantum loop records its emu / resolve /
/// handler / park wall into this shared accumulator (the same shape as
/// [`LockWaitStats`]) and the profile folds the snapshot out of it the same
/// way it folds the lock-wait numbers.
///
/// Relaxed atomics on purpose: the numbers are diagnostics, workers publish
/// from their own threads concurrently with the report's snapshot read, and
/// each counter is monotonic so a torn read costs at most one quantum of
/// latency, never a wrong total.
#[derive(Debug)]
pub(crate) struct WorkerTimeStats {
    /// Profiling gate (armed with the session's `profile_enabled`).
    enabled: AtomicBool,
    /// Accumulated guest-quantum (`run_until_stop`) wall across worker
    /// engines, the workers' share of what `emu_ms` reports for the primary.
    emu_ns: AtomicU64,
    /// Accumulated fake-API resolve wall across worker engines.
    resolve_ns: AtomicU64,
    /// Accumulated handler/dispatch wall across worker engines (the
    /// `QuantumHooks::dispatch` body; heap-fast handlers are not charged, the
    /// same convention the primary's `handler_ms` follows).
    handler_ns: AtomicU64,
    /// Accumulated park wall across worker engines — the worker-side idle
    /// residency (WaitObject / CS / pthread / Sleep parks).
    park_ns: AtomicU64,
    /// Worker host stops (fake-API resolutions on worker engines).
    stops: AtomicU64,
    /// Per-export `(count, handler_ns)` for worker handler runs — what the
    /// worker half of `handler_ms` was actually spent on. Lock-free: see
    /// [`WorkerExportTable`].
    exports: WorkerExportTable,
}

impl Default for WorkerTimeStats {
    fn default() -> Self {
        Self {
            enabled: AtomicBool::new(false),
            emu_ns: AtomicU64::new(0),
            resolve_ns: AtomicU64::new(0),
            handler_ns: AtomicU64::new(0),
            park_ns: AtomicU64::new(0),
            stops: AtomicU64::new(0),
            exports: WorkerExportTable::new(),
        }
    }
}

impl WorkerTimeStats {
    /// Fresh, disabled accumulator (no timing until the session enables it).
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Arm or disarm the timing gate.
    pub(crate) fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    /// Whether worker timing is active (the per-quantum gate).
    #[must_use]
    pub(crate) fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Record one worker emu quantum of `ns` wall nanoseconds.
    pub(crate) fn add_emu(&self, ns: u128) {
        self.emu_ns
            .fetch_add(u64::try_from(ns).unwrap_or(u64::MAX), Ordering::Relaxed);
    }

    /// Record one worker fake-API resolve of `ns` wall nanoseconds.
    pub(crate) fn add_resolve(&self, ns: u128) {
        self.resolve_ns
            .fetch_add(u64::try_from(ns).unwrap_or(u64::MAX), Ordering::Relaxed);
    }

    /// Record one worker handler dispatch of `ns` wall nanoseconds against the
    /// fake VA it stopped on: the aggregate `handler_ns` and the per-export row
    /// move together, so the `workers:` total and the export table can never
    /// disagree about how much handler wall there was.
    ///
    /// Callers gate on [`Self::enabled`] (the delegate reads the clock only then),
    /// so the disabled path never reaches here and pays nothing for the table.
    pub(crate) fn add_handler_for(&self, api_va: u64, ns: u128) {
        let ns = u64::try_from(ns).unwrap_or(u64::MAX);
        self.handler_ns.fetch_add(ns, Ordering::Relaxed);
        self.exports.record(api_va, ns);
    }

    /// Record one worker park of `ns` wall nanoseconds.
    pub(crate) fn add_park(&self, ns: u128) {
        self.park_ns
            .fetch_add(u64::try_from(ns).unwrap_or(u64::MAX), Ordering::Relaxed);
    }

    /// Count one worker host stop (fake-API resolution).
    pub(crate) fn add_stop(&self) {
        self.stops.fetch_add(1, Ordering::Relaxed);
    }

    /// Relaxed snapshot of all accumulators (no lock taken).
    #[must_use]
    pub(crate) fn snapshot(&self) -> WorkerTimeSnapshot {
        WorkerTimeSnapshot {
            emu_ns: self.emu_ns.load(Ordering::Relaxed),
            resolve_ns: self.resolve_ns.load(Ordering::Relaxed),
            handler_ns: self.handler_ns.load(Ordering::Relaxed),
            park_ns: self.park_ns.load(Ordering::Relaxed),
            stops: self.stops.load(Ordering::Relaxed),
        }
    }

    /// Every non-empty per-export row, read without taking the WinAPI lock so
    /// it is safe while guest workers are still running.
    #[must_use]
    pub(crate) fn worker_exports(&self) -> Vec<WorkerExportSample> {
        self.exports.snapshot()
    }
}

/// One worker export's `(count, handler_ns)`, keyed by the fake VA the worker
/// stopped on (the decode to `library!name` happens once, in the report fold).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WorkerExportSample {
    /// Fake-API VA the handler was dispatched for.
    pub api_va: u64,
    /// Handler invocations recorded against `api_va`.
    pub count: u64,
    /// Handler wall nanoseconds recorded against `api_va`.
    pub handler_ns: u64,
}

/// Lock-free `(count, handler_ns)` table for WORKER handler time, indexed by
/// the decoded fake VA.
///
/// The primary records its per-export numbers into the session profile map
/// (`RuntimeProfile::by_export`), which is `&mut` in the pump and therefore not
/// reachable from a worker thread. Workers publish into this instead, and the
/// report folds it into the same `library!name` shape.
///
/// Shape: open addressing over a fixed slot array of relaxed atomics — no
/// mutex, no allocation, and no clock (callers pass the measured `ns`). A VA
/// claims a slot with one CAS; the counters then belong to it. Two properties
/// are deliberate:
///
/// * **A lost sample is a bounded, honest loss.** When every slot is taken the
///   sample is dropped, so a guest with more concurrent exports than slots
///   undercounts that row rather than blocking a worker thread mid-handler. The
///   aggregate `handler_ns` still counts it, so the `workers:` total stays the
///   truth and the table is a breakdown of it.
/// * **Racy reads are fine.** The snapshot is diagnostics read while workers
///   run: a slot claimed but not yet counted is skipped (`count == 0`), which
///   costs at most one sample of latency.
#[derive(Debug)]
struct WorkerExportTable {
    slots: Box<[WorkerExportSlot]>,
}

impl WorkerExportTable {
    /// Slot count — one cache line of `(va, count, ns)` triples per 8 slots;
    /// the table is a few KiB, sized for every export a worker set touches.
    const SLOTS: usize = 256;

    fn new() -> Self {
        Self {
            slots: (0..Self::SLOTS)
                .map(|_| WorkerExportSlot::default())
                .collect(),
        }
    }

    /// First slot to probe for `api_va` (multiply-shift: encoded fake VAs are
    /// dense, so the low bits alone would cluster).
    fn start(api_va: u64) -> usize {
        let mixed = api_va.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        usize::try_from(mixed >> 32).unwrap_or(0) % Self::SLOTS
    }

    /// The slot owned by `api_va`, claiming a free one on the way. `None` when
    /// the table is full (see the type doc's bounded-loss note).
    fn slot(&self, api_va: u64) -> Option<&WorkerExportSlot> {
        if api_va == 0 {
            return None;
        }
        let start = Self::start(api_va);
        for offset in 0..Self::SLOTS {
            let slot = self.slots.get((start + offset) % Self::SLOTS)?;
            let mut owner = slot.api_va.load(Ordering::Relaxed);
            if owner == 0 {
                match slot
                    .api_va
                    .compare_exchange(0, api_va, Ordering::Relaxed, Ordering::Relaxed)
                {
                    Ok(_) => return Some(slot),
                    // Lost the claim: re-read the winner and retest.
                    Err(current) => owner = current,
                }
            }
            if owner == api_va {
                return Some(slot);
            }
        }
        None
    }

    /// Record one handler invocation of `ns` nanoseconds against `api_va`.
    fn record(&self, api_va: u64, ns: u64) {
        if let Some(slot) = self.slot(api_va) {
            slot.count.fetch_add(1, Ordering::Relaxed);
            slot.handler_ns.fetch_add(ns, Ordering::Relaxed);
        }
    }

    fn snapshot(&self) -> Vec<WorkerExportSample> {
        self.slots
            .iter()
            .filter_map(|slot| {
                let api_va = slot.api_va.load(Ordering::Relaxed);
                let count = slot.count.load(Ordering::Relaxed);
                (count > 0).then(|| WorkerExportSample {
                    api_va,
                    count,
                    handler_ns: slot.handler_ns.load(Ordering::Relaxed),
                })
            })
            .collect()
    }
}

/// One open-addressed [`WorkerExportTable`] slot (`api_va == 0` means free: no
/// fake-API stop VA is 0).
#[derive(Debug, Default)]
struct WorkerExportSlot {
    api_va: AtomicU64,
    count: AtomicU64,
    handler_ns: AtomicU64,
}

/// Point-in-time copy of the worker-engine wall-time accumulators (read for
/// the report).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct WorkerTimeSnapshot {
    /// Accumulated worker emu wall nanoseconds.
    pub emu_ns: u64,
    /// Accumulated worker resolve wall nanoseconds.
    pub resolve_ns: u64,
    /// Accumulated worker handler wall nanoseconds.
    pub handler_ns: u64,
    /// Accumulated worker park wall nanoseconds.
    pub park_ns: u64,
    /// Worker host stops.
    pub stops: u64,
}

/// Track the largest observed wait in `slot` (relaxed CAS loop); `true` when
/// `ns` became the new maximum, so the caller can store what belongs with it.
fn bump_max(slot: &AtomicU64, ns: u64) -> bool {
    let mut observed = slot.load(Ordering::Relaxed);
    while ns > observed {
        match slot.compare_exchange_weak(observed, ns, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(current) => observed = current,
        }
    }
    false
}

/// Nanoseconds since `t0`, saturating.
fn elapsed_ns(t0: Instant) -> u64 {
    u64::try_from(t0.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// Acquire `m`, timing the wait into `stats` when profiling is enabled.
///
/// Disabled path: one relaxed atomic load, then the plain [`lock`] — no
/// clock read, no accumulation. Poison is recovered exactly like [`lock`],
/// so lock ordering and poison behavior are unchanged.
/// Lock the shared `WinApiState` mutex, timing the wait when runtime
/// profiling is on.
///
/// Typed to `WinApiState` rather than generic on purpose: every caller passes
/// the big state, and naming the type here is what lets the acquisition carry
/// `Lock::State` (see [`wie_winapi::lock_order`]) instead of being able to
/// mislabel some other mutex. The order is asserted *before* the blocking
/// `lock`, so a channel→state cycle panics rather than parking the thread.
pub(crate) fn lock_wait<'a>(m: &'a Mutex<WinApiState>, stats: &LockWaitStats) -> OrderedState<'a> {
    let scope = wie_winapi::lock_order::enter(wie_winapi::lock_order::Lock::State);
    wie_winapi::lock_order::Ordered::wrap(scope, lock_timed(m, stats), m)
}

/// [`lock_wait`] without the lock-order record: the timing half, generic over
/// the guarded value so the wait-accounting tests can drive it with a plain
/// mutex instead of standing up a whole `WinApiState`.
///
/// # Why an uncontended acquisition reads no clock
///
/// Timing an acquisition the obvious way — `Instant::now()`, block, `elapsed()` —
/// costs two host clock reads *per acquisition*, contended or not. `lock_wait`
/// is taken several times per guest quantum and measured at **8.6 M acquisitions
/// per 60 s** on a DOOM Retro run, i.e. ~17 M clock reads for a statistic whose
/// interesting events are the contended ones (of which there were a handful).
/// That cost lands on the guest thread and shows up in a profile as
/// `mach_absolute_time`, not as lock contention.
///
/// So the clock is now read only on the path that actually waits: `try_lock`
/// first, and only a `WouldBlock` pays for the deadline. The blocking wait is
/// still the std `Mutex` (a futex-backed park), which takes its own deadline
/// internally — there is no spin loop here to re-read the clock per iteration,
/// and the OS primitive already does the waiting.
///
/// `try_lock` failure is the exact condition the recorded number means, so this
/// also makes the accumulator *more* meaningful than it was: `guest_total_ns`
/// used to sum each uncontended acquisition's ~30 ns of instrumentation, which
/// on 8.6 M acquisitions dwarfed the real contention.
///
/// Poison behaviour is unchanged: [`lock`] recovers a poisoned guard via
/// `into_inner()`, and `try_lock` reports a poisoned-but-acquired lock through
/// `TryLockError::Poisoned`, whose `into_inner()` is the same recovery.
pub(crate) fn lock_timed<'a, T>(m: &'a Mutex<T>, stats: &LockWaitStats) -> MutexGuard<'a, T> {
    match m.try_lock() {
        Ok(guard) => guard,
        Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            let _waiting = activity::enter(Activity::StateLock);
            // Contended: spin before parking. A handler holds this lock for
            // microseconds (`mt_stress` worst case 32 µs), while a park/wake
            // pair costs several syscalls — so a bounded spin absorbs the hold
            // inside the caller's own quantum. Past the spin the thread parks
            // like any mutex waiter, so a *long* hold (a handler blocked on
            // host I/O) costs no CPU either. The clock is read once, here, so
            // an uncontended acquisition still pays nothing.
            //
            // The holder is read at the same instant and for the same reason:
            // it names the handler that had the lock when this acquisition
            // first found it taken, i.e. the owner of exactly the interval
            // being timed.
            let timed = stats.enabled().then(|| {
                let (api_va, tid) = stats.holder();
                (Instant::now(), api_va, tid)
            });
            for _ in 0..LOCK_SPIN {
                std::hint::spin_loop();
                match m.try_lock() {
                    Ok(guard) => {
                        if let Some((t0, api_va, tid)) = timed {
                            stats.record_guest_wait(elapsed_ns(t0), api_va, tid);
                        }
                        return guard;
                    }
                    Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                        return poisoned.into_inner();
                    }
                    Err(std::sync::TryLockError::WouldBlock) => {}
                }
            }
            let guard = lock(m);
            if let Some((t0, api_va, tid)) = timed {
                stats.record_guest_wait(elapsed_ns(t0), api_va, tid);
            }
            guard
        }
    }
}

/// Spin attempts before a contended acquisition parks: enough to cover a
/// microsecond-scale critical section, short enough that a parked thread stops
/// competing for its core quickly.
const LOCK_SPIN: u32 = 128;

/// The big `WinApiState` guard, carrying its lock-order record; see
/// [`wie_winapi::lock_order`].
pub(crate) use wie_winapi::lock_order::OrderedState;

/// Process-wide registry of guest **worker** engine CPU-stat snapshots.
///
/// A guest worker owns its `Box<dyn CpuEngine>` and drops it on exit, so the
/// session cannot read its counters back through [`ProcessResources`]. Without
/// this registry every worker's `CpuStats` died with its engine and
/// `WIE_RUNTIME_PROFILE` reported the *primary* thread's work only — measured
/// on `micro-exes/cpp_threads`: 46 reported instructions against the 180 the
/// process-global interpreter counter had actually retired (~500x undercount on
/// a heavier run).
///
/// Each worker publishes its **own** live snapshot into its own slot (never a
/// delta, so publishing twice cannot double-count), and
/// [`ProcessResources::aggregate_cpu_stats`] folds every slot into the primary
/// engine's snapshot with [`wie_cpu::CpuStats::merge_engine`].
///
/// ## Why a process global
///
/// [`ProcessResources`] is constructed by struct literal in
/// `session/init.rs`, which this change must not touch, so the handle cannot
/// live there. Slots are therefore keyed by the identity of the session's
/// shared guest-memory object (both backends expose one) and
/// [`ProcessResources::aggregate_cpu_stats`] only merges slots whose key
/// matches its own — two sessions in one process cannot read each other's
/// numbers. Slots are never removed, so a worker may keep publishing for the
/// whole session; their count is bounded by the number of workers ever spawned.
static WORKER_CPU_SLOTS: std::sync::OnceLock<Mutex<Vec<WorkerCpuSlot>>> =
    std::sync::OnceLock::new();

/// One guest worker's published CPU counters.
struct WorkerCpuSlot {
    /// Session identity (see [`WORKER_CPU_SLOTS`]).
    key: usize,
    stats: Mutex<wie_cpu::CpuStats>,
    /// VM-backend counters, when the worker's engine is a `VmCpu` (`None`
    /// counter fields are simply absent — an all-zero `VmStats` means the
    /// worker has not published VM work).
    vm: Mutex<wie_cpu::VmStats>,
}

fn worker_cpu_slots() -> &'static Mutex<Vec<WorkerCpuSlot>> {
    WORKER_CPU_SLOTS.get_or_init(|| Mutex::new(Vec::new()))
}

/// Handle a worker uses to publish its engine's counters.
#[derive(Clone, Copy)]
pub(crate) struct WorkerCpuStats {
    index: usize,
}

impl WorkerCpuStats {
    /// Reserve a slot for a worker of the session identified by `key`
    /// (see [`WORKER_CPU_SLOTS`]).
    pub(crate) fn register(key: usize) -> Self {
        let mut slots = lock(worker_cpu_slots());
        slots.push(WorkerCpuSlot {
            key,
            stats: Mutex::new(wie_cpu::CpuStats::default()),
            vm: Mutex::new(wie_cpu::VmStats::default()),
        });
        Self {
            index: slots.len().saturating_sub(1),
        }
    }

    /// Publish this engine's current snapshot. Cheap enough for a quantum
    /// boundary: a `CpuStats` copy plus a few relaxed atomic loads, and one
    /// uncontended mutex in the common case.
    pub(crate) fn publish(&self, engine: &dyn CpuEngine) {
        let slots = lock(worker_cpu_slots());
        if let Some(slot) = slots.get(self.index) {
            if let Some(snapshot) = engine.cpu_stats() {
                *lock(&slot.stats) = snapshot;
            }
            if let Some(vm) = engine.vm_stats() {
                *lock(&slot.vm) = vm;
            }
        }
    }
}

// ── Shared config ──────────────────────────────────────────────────────

#[derive(Clone)]
pub(crate) struct ProcessConfig {
    /// Hook table the fake-API stop range resolves through.
    pub soft_apis: SoftApiTable,
    /// Process-wide environment (paths, command line) served to WinAPI.
    pub environment: wie_winapi::port::WinApiEnvironment,
    /// Fixed guest memory layout (stack, heaps, fake-API range, stub pages).
    pub layout: RuntimeMemoryLayout,
    /// Bitmap marking which fake-API VAs stop the host vs pass through.
    pub stop_bitmap: Arc<[u8]>,
    /// Process-wide request that every engine leave guest code, installed on
    /// each engine next to `stop_bitmap`. Raised by the process exit; see
    /// [`wie_cpu::StopSignal`].
    pub stop_signal: wie_cpu::StopSignal,
    /// Guest thread id of the primary (entry-point) thread.
    pub primary_tid: GuestTid,
    /// This process's guest pid, written into every worker TEB's
    /// `ClientId.UniqueProcess` so a worker's `GetCurrentProcessId` (served
    /// in-guest from the TEB) agrees with the process it runs in.
    pub process_id: u32,
    /// Statically-loaded guest DLLs awaiting `DllMain(PROCESS_ATTACH)`, in
    /// load order (dependencies before dependents). The session pump runs
    /// them before dispatching the exe entry point.
    pub static_dll_mains: Vec<wie_winapi::port::StaticDllMain>,
}

// ── Worker TEB pool ───────────────────────────────────────────────────

/// Shared allocator for distinct per-thread TEB pages.
///
/// Wraps the linear-bump [`wie_cpu::TebPool`] over the layout's
/// `worker_tebs` range plus a free list of pages returned by exited workers.
/// A page is only reusable after its worker's engine is dropped (the runtime
/// releases it as the last act of `worker_main`), so no live engine can
/// access a page that is handed to a new worker; [`wie_cpu::PerThreadTeb::init`]
/// zero-fills the page before reuse.
pub(crate) struct WorkerTebPool {
    /// Linear bump allocator over the layout's worker TEB range.
    pool: wie_cpu::TebPool,
    /// Pages returned by exited workers, ready for immediate reuse.
    free: Vec<wie_cpu::PerThreadTeb>,
}

impl WorkerTebPool {
    /// Build a pool over the layout's `worker_tebs` region.
    ///
    /// # Errors
    /// The layout range is not a valid pool geometry (misaligned, empty, or
    /// non-page-sized) — a layout bug caught at session start.
    pub(crate) fn new(layout: &RuntimeMemoryLayout) -> anyhow::Result<Self> {
        let pool = wie_cpu::TebPool::new(layout.worker_tebs.base, layout.worker_tebs.size)
            .context("worker TEB pool geometry is invalid (layout bug)")?;
        Ok(Self {
            pool,
            free: Vec::new(),
        })
    }

    /// Capacity of the underlying range (maximum concurrently live pages).
    #[must_use]
    pub(crate) fn capacity(&self) -> usize {
        self.pool.capacity()
    }

    /// Hand out the next distinct TEB page, preferring a freed one.
    ///
    /// `None` when every page is live (concurrent workers at capacity).
    pub(crate) fn allocate(&mut self) -> Option<wie_cpu::PerThreadTeb> {
        if let Some(teb) = self.free.pop() {
            return Some(teb);
        }
        self.pool.allocate()
    }

    /// Return a worker's TEB page to the pool for reuse.
    ///
    /// The caller guarantees the owning engine is dead (dropped) before this
    /// runs — the runtime releases in the last statement of `worker_main`,
    /// after the engine value is dropped.
    pub(crate) fn release(&mut self, teb: wie_cpu::PerThreadTeb) {
        self.free.push(teb);
    }
}

// ── ProcessResources: one struct for every backend ─────────────────────

/// Shared process state: config, primary engine, backend caches, WinAPI.
pub(crate) struct ProcessResources {
    pub config: ProcessConfig,
    /// Primary (guest-entry) engine; workers get their own engine at spawn.
    pub engine: Box<dyn CpuEngine>,
    /// `Some` when the backend maps guest memory through the shared object;
    /// workers clone this to share the arenas and page tables.
    pub guest_mem: Option<Arc<RwLock<GuestMemory>>>,
    /// `Some` when the VM backend is active: the machine a worker thread joins
    /// with its own vCPU, in its own slot of the code cache and lookup table.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub shared_vm: Option<Arc<wie_cpu::vm::VmShared>>,
    pub shared_winapi: Arc<Mutex<WinApiState>>,
    /// Session-level heap shard — hot `HeapAlloc`/`HeapFree` stops lock only
    /// this `Mutex<GuestHeap>` and the engine, bypassing the global
    /// `WinApiState` mutex (order `global -> heap` when both are taken).
    pub shared_heap: Arc<Mutex<wie_winapi::port::GuestHeap>>,
    /// Lock-free `shared_winapi` wait accumulators (Task 7). Shared with
    /// worker threads at spawn and with the presenter's `GuestHandle`.
    pub(crate) lock_wait_stats: Arc<LockWaitStats>,
    /// Lock-free worker-engine wall-time accumulators (the `WIE_RUNTIME_PROFILE`
    /// `workers:` line). Shared with every worker thread at spawn.
    pub(crate) worker_time: Arc<WorkerTimeStats>,
    /// Guest message queue behind its own mutex — host input posts through
    /// this without ever locking `shared_winapi`.
    pub shared_message_queue: Arc<Mutex<wie_winapi::port::MessageQueue>>,
    /// Join handles for spawned guest worker threads.
    pub worker_joins: Vec<JoinHandle<()>>,
    /// Armed by the headless capture driver (`--screenshot`): the pump stops
    /// once this many frames are published (0 = disabled). A PeekMessage
    /// guest never blocks in GetMessage, so a between-quanta GUI-loop check
    /// would never fire — the stop has to unwind inside the pump, like a
    /// host stop.
    pub(crate) frame_stop_target: std::sync::atomic::AtomicU64,
    /// What the primary thread keeps between two quanta. Here and not in the
    /// pump, which returns in between.
    pub(crate) primary_link: crate::quantum::ThreadLink,
    /// Distinct per-thread TEB pages for guest workers, shared with the
    /// worker threads (they return their page on exit).
    pub(crate) worker_teb_pool: Arc<Mutex<WorkerTebPool>>,
    /// Set while a spawn is queued (see [`Self::drain_spawns_if_due`]).
    pub(crate) spawns_waiting: Arc<AtomicBool>,
    /// When [`Self::drain_spawns`] last ran.
    pub(crate) drained_at: Option<Instant>,
}

/// Temporary exclusive access to engine + WinAPI.
pub(crate) struct ProcessGuard<'a> {
    pub eng: &'a mut dyn CpuEngine,
    pub win: OrderedState<'a>,
}

impl ProcessGuard<'_> {
    pub(crate) fn engine_and_state(&mut self) -> (&mut dyn CpuEngine, &mut WinApiState) {
        (&mut *self.eng, &mut *self.win)
    }
}

impl ProcessResources {
    pub(crate) fn lock_pair(&mut self) -> ProcessGuard<'_> {
        ProcessGuard {
            eng: &mut *self.engine,
            win: lock_wait(&self.shared_winapi, &self.lock_wait_stats),
        }
    }

    pub(crate) fn with_mut<R>(
        &mut self,
        f: impl FnOnce(&mut dyn CpuEngine, &mut WinApiState) -> R,
    ) -> R {
        let mut guard = self.lock_pair();
        let (e, w) = guard.engine_and_state();
        f(e, w)
    }

    pub(crate) fn with_winapi_ref<R>(&self, f: impl FnOnce(&WinApiState) -> R) -> R {
        f(&lock_wait(&self.shared_winapi, &self.lock_wait_stats))
    }

    /// Execution counters reported by this session's guest **worker** engines —
    /// the part of the coverage total the primary engine's own snapshot cannot
    /// see.
    ///
    /// All-zero when no worker has published yet (single-threaded guest, or a
    /// worker still inside its first quantum).
    pub(crate) fn worker_cpu_stats(&self) -> wie_cpu::ExecStats {
        let key = self.cpu_stats_key();
        let slots = lock(worker_cpu_slots());
        let mut out = wie_cpu::ExecStats::default();
        for slot in slots.iter().filter(|s| s.key == key) {
            let slot_stats = lock(&slot.stats);
            out.iced_insns = out.iced_insns.saturating_add(slot_stats.exec.iced_insns);
        }
        out
    }

    pub(crate) fn layout(&self) -> &RuntimeMemoryLayout {
        &self.config.layout
    }

    /// Session identity used to key [`WORKER_CPU_SLOTS`]: the address of the
    /// one shared backend object every engine in this session is built from.
    pub(crate) fn cpu_stats_key(&self) -> usize {
        if let Some(mem) = &self.guest_mem {
            return std::ptr::from_ref(mem.as_ref()) as usize;
        }
        0
    }

    /// CPU stats for the WHOLE process: the primary engine plus every guest
    /// worker that has published a snapshot.
    ///
    /// `None` when the backend reports no stats at all (keeps the caller's
    /// "profiling was never enabled" path intact). See
    /// [`wie_cpu::CpuStats::merge_engine`].
    pub(crate) fn aggregate_cpu_stats(&mut self) -> Option<wie_cpu::CpuStats> {
        let mut agg = self.with_mut(|e, _| e.cpu_stats())?;
        let key = self.cpu_stats_key();
        let slots = lock(worker_cpu_slots());
        for slot in slots.iter().filter(|s| s.key == key) {
            let worker = lock(&slot.stats);
            agg.merge_engine(&worker);
        }
        Some(agg)
    }

    /// VM-backend counters for the whole process: the primary engine plus
    /// every guest worker that published a VM snapshot.
    ///
    /// `None` when the backend is not the VM (keeps the caller's "not the VM"
    /// path intact). Wall fields sum across engines whose execution overlaps,
    /// so a merged total is an upper bound on busy wall — the same caveat the
    /// `workers:` line documents for its own sums.
    pub(crate) fn aggregate_vm_stats(&mut self) -> Option<wie_cpu::VmStats> {
        let mut agg = self.with_mut(|e, _| e.vm_stats())?;
        let key = self.cpu_stats_key();
        let slots = lock(worker_cpu_slots());
        for slot in slots.iter().filter(|s| s.key == key) {
            let worker = lock(&slot.vm);
            agg.merge(&worker);
        }
        Some(agg)
    }
    pub(crate) fn primary_tid(&self) -> u32 {
        self.config.primary_tid.0
    }

    pub(crate) fn static_dll_mains(&self) -> &[wie_winapi::port::StaticDllMain] {
        &self.config.static_dll_mains
    }

    pub(crate) fn winapi_arc(&self) -> Arc<Mutex<WinApiState>> {
        Arc::clone(&self.shared_winapi)
    }

    /// Clone of the session's guest-memory handle — its whole address space.
    ///
    /// `None` when the backend keeps its memory to itself, which no current
    /// backend does. The cross-process registry publishes this so a peer
    /// session can run `VirtualAllocEx` / `WriteProcessMemory` against THIS
    /// address space: an allocation in the wrong `GuestMemory` is an address the
    /// target cannot read.
    pub(crate) fn guest_mem_arc(&self) -> Option<Arc<RwLock<GuestMemory>>> {
        self.guest_mem.as_ref().map(Arc::clone)
    }

    #[allow(dead_code)]
    pub(crate) fn heap_arc(&self) -> Arc<Mutex<wie_winapi::port::GuestHeap>> {
        Arc::clone(&self.shared_heap)
    }

    /// Clone of the guest message-queue Arc — host posts without locking the
    /// big WinApiState mutex.
    pub(crate) fn message_queue_arc(&self) -> Arc<Mutex<wie_winapi::port::MessageQueue>> {
        Arc::clone(&self.shared_message_queue)
    }

    pub(crate) fn join_workers(&mut self) {
        join_worker_threads(
            &self.shared_winapi,
            &mut self.worker_joins,
            &self.lock_wait_stats,
        );
    }

    /// [`Self::drain_spawns`], for the boundary between two quanta of a busy
    /// guest: only when a spawn is queued or the clock may have moved a timer.
    /// Every other stop would take the state lock twice more to find nothing.
    pub(crate) fn drain_spawns_if_due(&mut self) -> Result<()> {
        /// The resolution of a Windows timer.
        const PERIOD: Duration = Duration::from_millis(1);
        if !self.spawns_waiting.load(Ordering::Acquire)
            && self.drained_at.is_some_and(|at| at.elapsed() < PERIOD)
        {
            return Ok(());
        }
        self.drain_spawns()
    }

    /// Spawn a host thread for each pending `CreateThread` spawn.
    pub(crate) fn drain_spawns(&mut self) -> Result<()> {
        // Threadpool timers and wait-handle callbacks fire on the clock, and a
        // fired callback manufactures a spawn like `CreateThread` does — so the
        // poll has to run before the queue is taken.
        self.drained_at = Some(Instant::now());
        let spawns: Vec<PendingSpawn> = self.with_mut(|engine, winapi_state| {
            wie_winapi::port::poll_threadpool(engine, winapi_state);
            winapi_state.scheduler().take_pending_spawns()
        });
        if spawns.is_empty() {
            return Ok(());
        }
        if crate::knobs::mt_debug() {
            tracing::error!(
                "[mt] drain_spawns count={} tids={:?}",
                spawns.len(),
                spawns
                    .iter()
                    .map(|s| format!("{:#x}", s.tid))
                    .collect::<Vec<_>>()
            );
        }
        let shared_winapi = Arc::clone(&self.shared_winapi);
        let shared_heap = Arc::clone(&self.shared_heap);
        let config = Arc::new(self.config.clone());
        let guest_mem = self.guest_mem.clone();
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let shared_vm = self.shared_vm.clone();
        let lock_wait_stats = Arc::clone(&self.lock_wait_stats);
        let worker_time = Arc::clone(&self.worker_time);
        let worker_teb_pool = Arc::clone(&self.worker_teb_pool);
        // Every worker TEB points at the one process PEB, which has its own
        // page above the primary TEB (see session init).
        let peb_va = self.layout().peb.base;

        // The process's pid, read once for every worker TEB in this drain.
        let process_id = self.config.process_id;
        for spawn in spawns {
            let tid = spawn.tid;
            // A worker must never start without a distinct TEB page: allocate
            // BEFORE building the engine and fail just this spawn (mark its
            // thread finished so joiners never hang) when the pool is full.
            let teb = lock(&worker_teb_pool).allocate();
            let Some(teb) = teb else {
                tracing::error!(
                    tid = spawn.tid,
                    capacity = lock(&worker_teb_pool).capacity(),
                    "worker TEB pool exhausted — refusing to start worker without a distinct TEB"
                );
                let winapi_state = lock_wait(&shared_winapi, &lock_wait_stats);
                finish_tid(&winapi_state, spawn.tid, 1);
                continue;
            };
            let cpu_stats = WorkerCpuStats::register(self.cpu_stats_key());
            // Where this worker's engine comes from. A VM vCPU can only be
            // created on the thread that runs it, so that one is built inside
            // the thread; the others are built here and moved in.
            let source = 'pick: {
                #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
                if let Some(ref shared) = shared_vm {
                    let mem = guest_mem
                        .as_ref()
                        .ok_or_else(|| anyhow::anyhow!("no shared memory for worker spawn"))?;
                    break 'pick WorkerEngine::Vm(Arc::clone(shared), Arc::clone(mem));
                }
                let mem = guest_mem
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("no shared memory for worker spawn"))?;
                let temp = IcedCpu::new_standalone_with_mem(Arc::clone(mem));
                WorkerEngine::Ready(Box::new(IcedCpu::new_shared(&temp)))
            };
            // The TEB page is initialized through the worker's OWN engine, so
            // that happens in the thread as well: zero-filled page + standard
            // x64 TEB fields (Self, stack bounds, PEB, zero last-error). Stack
            // bounds are per-thread; the PEB is process-wide.
            let stack_top = spawn
                .stack_base
                .saturating_add(u64::try_from(spawn.stack_size).unwrap_or(0));
            let teb_init = wie_cpu::TebInit {
                stack_top,
                stack_limit: spawn.stack_base,
                // `DeallocationStack` is the base of the whole allocation, so
                // it sits a guard gap below the committed stack.
                deallocation_stack: spawn
                    .stack
                    .map_or(spawn.stack_base, wie_winapi::port::StackAllocation::base),
                peb_va,
                client_process_id: u64::from(process_id),
                client_thread_id: u64::from(tid),
            };
            let winapi = Arc::clone(&shared_winapi);
            let heap = Arc::clone(&shared_heap);
            let cfg = Arc::clone(&config);
            let stats = Arc::clone(&lock_wait_stats);
            let timing = Arc::clone(&worker_time);
            let pool = Arc::clone(&worker_teb_pool);
            let early_winapi = Arc::clone(&shared_winapi);
            let early_stats = Arc::clone(&lock_wait_stats);
            // The guest stack this worker owns, released on every path that
            // still has an engine to unmap it with.
            let stack = spawn.stack;
            const STACK: usize = 8 * 1024 * 1024;
            let handle = std::thread::Builder::new()
                .name(format!("wie-guest-{tid}"))
                .stack_size(STACK)
                .spawn(move || {
                    let mut engine = match source.into_engine() {
                        Ok(engine) => engine,
                        Err(error) => {
                            tracing::error!(
                                tid,
                                error = %error,
                                "the worker could not get a CPU engine (its stack stays reserved)"
                            );
                            let winapi_state = lock_wait(&early_winapi, &early_stats);
                            finish_tid(&winapi_state, tid, 1);
                            lock(&pool).release(teb);
                            return;
                        }
                    };
                    if let Err(e) = teb.init(&mut *engine, &teb_init) {
                        tracing::error!(
                            tid,
                            teb = format_args!("{:#x}", teb.va()),
                            error = %e,
                            "failed to initialize worker TEB"
                        );
                        {
                            let winapi_state = lock_wait(&early_winapi, &early_stats);
                            finish_tid(&winapi_state, tid, 1);
                        }
                        release_worker_stack(&mut *engine, &early_winapi, &early_stats, tid, stack);
                        lock(&pool).release(teb);
                        return;
                    }
                    // This worker's per-thread heap cache, published through
                    // its own TEB before it runs a single guest instruction.
                    // Not fatal: a thread without a cache takes the shared
                    // lock-free free lists.
                    if let Err(e) = crate::guest_heap_accel::attach_thread_cache(
                        &mut *engine,
                        &cfg.layout,
                        teb.va(),
                    ) {
                        tracing::warn!(
                            tid,
                            teb = format_args!("{:#x}", teb.va()),
                            error = %e,
                            "failed to attach the worker heap cache"
                        );
                    }
                    // Static TLS: the worker needs a data block per image with
                    // a TLS directory, published in ITS TEB's slot array — a
                    // `__declspec(thread)` access in this thread reads
                    // `[gs:[0x58] + index*8]`.
                    let tls_attach = {
                        let mut winapi_state = lock_wait(&early_winapi, &early_stats);
                        wie_winapi::tls::attach_thread(&mut *engine, &mut winapi_state, teb.va())
                    };
                    if let Err(e) = tls_attach {
                        tracing::error!(
                            tid,
                            teb = format_args!("{:#x}", teb.va()),
                            error = %e,
                            "failed to attach the worker's static TLS"
                        );
                        {
                            let winapi_state = lock_wait(&early_winapi, &early_stats);
                            finish_tid(&winapi_state, tid, 1);
                        }
                        release_worker_stack(&mut *engine, &early_winapi, &early_stats, tid, stack);
                        lock(&pool).release(teb);
                        return;
                    }
                    worker_main(
                        engine, winapi, heap, cfg, tid, stats, teb, pool, cpu_stats, timing, stack,
                    );
                });
            match handle {
                Ok(handle) => {
                    tracing::debug!(
                        target: "wiegui",
                        tid = spawn.tid,
                        "guest worker thread started"
                    );
                    self.worker_joins.push(handle);
                }
                Err(error) => {
                    // The host thread never ran: return the TEB page to the
                    // pool (nothing can access it) and mark the thread
                    // finished so a waiter never hangs, then surface the
                    // failure through the existing spawn error path. The
                    // guest stack goes back too — no engine ever ran on it,
                    // and this thread can reach the primary's to unmap it.
                    lock(&worker_teb_pool).release(teb);
                    {
                        let winapi_state = lock_wait(&shared_winapi, &lock_wait_stats);
                        finish_tid(&winapi_state, spawn.tid, 1);
                    }
                    // The guest stack belongs to a thread that will never run:
                    // give it back through the primary's engine, which can
                    // still unmap it.
                    let tid = spawn.tid;
                    let released = self.with_mut(|engine, winapi_state| {
                        wie_winapi::port::retire_worker(engine, winapi_state, tid, spawn.stack)
                    });
                    if let Err(error) = released {
                        tracing::error!(
                            error = %error,
                            "failed to release the stack of a worker that never started"
                        );
                    }
                    return Err(error).context("failed to spawn guest worker");
                }
            }
        }
        Ok(())
    }
}

// ── Join workers ───────────────────────────────────────────────────────

fn join_worker_threads(
    winapi: &Arc<Mutex<WinApiState>>,
    joins: &mut Vec<JoinHandle<()>>,
    stats: &LockWaitStats,
) {
    {
        let mut winapi_state = lock_wait(winapi, stats);
        // Mark dying, then release every waiter: CS queues, and every waitable
        // kernel object (events signalled, semaphores notified, threads and
        // child processes finished, directory watches deactivated). The arms
        // live in `SyncState::wake_all_waiters` now, next to the enum.
        winapi_state.scheduler().mark_process_dying();
        winapi_state.scheduler().wake_all_waiters();
    }
    for j in joins.drain(..) {
        drop(j.join());
    }
}

/// Give a worker's guest stack back once its engine has stopped running guest
/// code.
///
/// Called from the host thread that ran the guest, with that thread's own
/// engine and only after the last quantum: nothing else ever reads a worker's
/// stack, so this is the earliest point that is also the safe one. Failures are
/// reported, not retried — a range that cannot be unmapped is left reserved
/// rather than handed to the next thread.
fn release_worker_stack(
    engine: &mut dyn CpuEngine,
    winapi: &Arc<Mutex<WinApiState>>,
    stats: &LockWaitStats,
    tid: u32,
    stack: Option<wie_winapi::port::StackAllocation>,
) {
    let mut winapi_state = lock_wait(winapi, stats);
    if let Err(error) = wie_winapi::port::retire_worker(engine, &mut winapi_state, tid, stack) {
        tracing::error!(error = %error, "failed to release the worker's guest stack");
    }
}

// ── Worker quantum hooks ───────────────────────────────────────────────

/// Worker-side `QuantumHooks`: the default impls already encode worker
/// behavior (no journaling, no callbacks, yield on pure compute); this
/// struct only adds the worker-specific run-fault exits (pthread return
/// trampoline, ret-to-0, hard faults), the per-activation GS-base
/// re-affirmation, and the `WIE_RUNTIME_PROFILE` worker-engine timing.
struct WorkerHooks {
    tid: u32,
    /// Guest VA of THIS worker's TEB page (its GS base).
    teb_va: u64,
    /// Shared worker-engine wall-time accumulators (`WIE_RUNTIME_PROFILE`).
    /// The gate is armed by the session; every override below reads it before
    /// touching a clock, so an unarmed run pays one relaxed atomic load per
    /// quantum and nothing else.
    timing: Arc<WorkerTimeStats>,
    /// In-flight bridged guest callbacks (e.g. `CreateWindowExW` WndProc or
    /// `InitOnceExecuteOnce` invoked on a worker thread).
    pending_callbacks: Vec<crate::quantum::WorkerPendingCallback>,
}

impl QuantumHooks for WorkerHooks {
    /// Runs under the WinAPI lock right after the thread activates. Re-affirm
    /// the engine's GS base every activation: the engine is 1:1 with this
    /// worker, so this is a re-assertion of the spawn-time binding, never a
    /// switch — it guards against any path that could have clobbered the
    /// engine's segment base since the last quantum.
    fn on_activated(
        &mut self,
        core: &mut QuantumCore<'_>,
        winapi_state: &mut WinApiState,
    ) -> Result<Option<Step>> {
        if winapi_state.is_thread_stopping(self.tid) {
            return Ok(Some(Step::ExitThread(1)));
        }
        // Where this engine stood when the last slice cut it, for the profile
        // report's `thread_rips:` block — the only record of a guest thread that
        // spins without ever making a host stop.
        crate::thread_rips::record(self.tid, core.engine(), winapi_state);
        core.engine().set_gs_base(self.teb_va);
        Ok(None)
    }

    /// Per-quantum timing observations for the `WIE_RUNTIME_PROFILE` workers
    /// line — the same measurements the primary's pump hooks feed its
    /// `emu_ms` / `resolve_ms` / `host_stops` with, accumulated per worker
    /// engine instead of per session.
    fn wants_timing(&self) -> bool {
        self.timing.enabled()
    }

    /// [`crate::thread_rips`] is sampled in [`Self::on_activated`].
    fn needs_activation(&self) -> bool {
        wie_winapi::port::frame_timing_enabled()
    }

    fn on_emu_time(&mut self, _core: &mut QuantumCore<'_>, ns: u128) {
        self.timing.add_emu(ns);
    }

    fn on_resolved(&mut self, _core: &mut QuantumCore<'_>, ns: u128) {
        self.timing.add_resolve(ns);
        self.timing.add_stop();
    }

    /// Handler wall time for a lock-free fast-path stop, the same measurement
    /// [`Self::dispatch`] records for a dispatched one — including the export it
    /// belongs to (`VirtualAlloc`/`Free`/`Protect` are exactly the stops a
    /// worker makes without the lock, so they would otherwise be missing from
    /// the per-export table).
    fn on_fast_stop(&mut self, stop: FastStop<'_>) {
        if let Some(ns) = stop.handler_ns {
            self.timing.add_handler_for(stop.hook_address, ns);
        }
    }

    fn on_callback_return(
        &mut self,
        core: &mut QuantumCore<'_>,
        mut guard: OrderedState<'_>,
        _address: u64,
        _api_index: usize,
    ) -> Result<Step> {
        let Some(pending) = self.pending_callbacks.pop() else {
            return Ok(Step::ExitThread(1));
        };
        let winapi_state = &mut *guard;
        let lresult = core.engine().read_rax()?;
        if let crate::quantum::WorkerCallbackKind::Enumeration { id, .. } = pending.kind
            && lresult != 0
            && let Some(next_request) =
                wie_winapi::port::advance_enumeration(core.engine(), winapi_state, id)?
        {
            let trampoline = core.layout().callback_return_trampoline_va;
            crate::guest_callback::install_guest_enum_callback_frame(
                core.engine(),
                &next_request,
                trampoline,
                pending.dispatch_rsp,
            )?;
            self.pending_callbacks
                .push(crate::quantum::WorkerPendingCallback {
                    dispatch_rsp: pending.dispatch_rsp,
                    kind: crate::quantum::WorkerCallbackKind::Enumeration {
                        request: next_request,
                        id,
                    },
                });
            return Ok(Step::Next);
        }
        let outer_return = match pending.kind {
            crate::quantum::WorkerCallbackKind::OneShot(req)
            | crate::quantum::WorkerCallbackKind::Enumeration { request: req, .. } => {
                req.outer_return
            }
            crate::quantum::WorkerCallbackKind::InitOnce(req) => {
                wie_winapi::port::OuterReturn::Fixed(wie_winapi::port::complete_init_once(
                    core.engine(),
                    req,
                    lresult,
                )?)
            }
        };
        // `CreateWindowEx` chains `WM_NCCREATE` → `WM_CREATE` on the same
        // outer frame (see the primary's `complete_guest_callback`): re-enter
        // for `WM_CREATE` instead of completing, so its return value is what
        // `CreateWindowEx` returns. A FALSE `WM_NCCREATE` owes no follow-up and
        // completes with NULL below. `DestroyWindow` chains its messages the
        // same way.
        if let Some(request) = wie_winapi::port::callback_follow_up(
            winapi_state,
            core.engine(),
            outer_return,
            lresult,
        )? {
            let trampoline = core.layout().callback_return_trampoline_va;
            crate::guest_callback::install_guest_callback_continuation_frame(
                core.engine(),
                &request,
                trampoline,
                pending.dispatch_rsp,
            )?;
            self.pending_callbacks
                .push(crate::quantum::WorkerPendingCallback {
                    dispatch_rsp: pending.dispatch_rsp,
                    kind: crate::quantum::WorkerCallbackKind::OneShot(request),
                });
            return Ok(Step::Next);
        }
        let _ = crate::guest_callback::finish_guest_callback(
            core.engine(),
            pending.dispatch_rsp,
            outer_return,
        )?;
        core.publish_last_error(winapi_state);
        Ok(Step::Next)
    }

    /// Worker dispatch, timed: the policy is the trait default (shared with
    /// `dispatch_worker_policy` so it cannot drift); this override only adds
    /// the wall clock the primary's `handler_ms` equivalent needs. Heap-fast
    /// handlers bypass `dispatch` and are not charged — the same convention
    /// the primary's handler accounting follows.
    fn dispatch(
        &mut self,
        core: &mut QuantumCore<'_>,
        guard: OrderedState<'_>,
        resolved: &ResolvedFakeApi,
        hook_address: u64,
        api_index: usize,
    ) -> Result<Step> {
        let t0 = self.timing.enabled().then(Instant::now);
        let step = dispatch_worker_policy(
            core,
            guard,
            resolved,
            hook_address,
            api_index,
            Some(&mut self.pending_callbacks),
        );
        if let Some(t0) = t0 {
            self.timing
                .add_handler_for(hook_address, t0.elapsed().as_nanos());
        }
        step
    }

    fn on_run_fault(
        &mut self,
        core: &mut QuantumCore<'_>,
        run: &RunUntilHook,
        error: Option<&wie_cpu::CpuError>,
    ) -> Result<Option<Step>> {
        if let Some(error) = error {
            // Emulation backend failure — same hard-exit as the primary's
            // RuntimeStop, but for a worker thread it is a thread failure.
            // Never silent: a worker that dies here leaves every peer parked on
            // a guest barrier (the count never reaches N, the gate is never
            // set) and the process hangs at 0% CPU with nothing in the log.
            tracing::error!(
                target: "wiegui",
                tid = format_args!("{:#x}", self.tid),
                error = %error,
                "worker thread hit an emulation error — failing the run (was a silent thread exit)"
            );
            // A worker fault is a RUN failure, not a per-thread event. Exiting
            // just this thread leaves every peer parked on whatever guest
            // synchronization it was in (a barrier count that can never reach
            // N, a manual-reset gate nobody will set) and the primary joining
            // them: process wedged at 0% CPU with nothing in the log. Windows
            // would raise the exception process-wide; do the same.
            core.with_locked(|_, winapi_state| winapi_state.scheduler().mark_process_dying());
            return Ok(Some(Step::ExitThread(1)));
        }
        // Pthread return trampoline: the start routine returned. RAX holds
        // the `void *` result. Mark the pthread finished, wake joiners, exit.
        // Checked BEFORE the generic invalid-memory handler so the trampoline
        // fault is recognised as a normal thread completion.
        // A start routine that returned may owe DLL thread detaches first.
        let returned_to = if run.invalid_memory.hit {
            let address = run.invalid_memory.address;
            (address != 0 || returned_into_zero(&run.invalid_memory)).then_some(address)
        } else {
            (core.engine().read_rip().unwrap_or(1) == 0).then_some(0)
        };
        if let Some(sentinel) = returned_to
            && (sentinel == 0 || sentinel == wie_winapi::port::pthread_return_trampoline_va())
        {
            let tid = self.tid;
            let detaching = core.with_locked(|engine, winapi_state| {
                winapi_state.activate_thread(tid);
                wie_winapi::dll_lifecycle::thread_returned(engine, winapi_state, tid, sentinel)
            });
            match detaching {
                Ok(true) => return Ok(Some(Step::Next)),
                Ok(false) => {}
                Err(error) => tracing::error!(tid, %error, "failed to send DLL thread detach"),
            }
        }
        if run.invalid_memory.hit
            && run.invalid_memory.address == wie_winapi::port::pthread_return_trampoline_va()
        {
            let return_value = core.engine().read_rax().unwrap_or(0);
            if crate::knobs::mt_debug() {
                tracing::error!(
                    "[mt] worker tid={:#x} pthread return value={return_value:#x}",
                    self.tid
                );
            }
            core.with_locked(|_, winapi_state| {
                winapi_state.activate_thread(self.tid);
                wie_winapi::port::bind_current_tid(self.tid);
                if let Some(pt) = winapi_state.pthread().by_tid.get(&self.tid).copied()
                    && let Some(thread) = winapi_state.pthread().threads.get_mut(&pt)
                {
                    thread.exit_value = return_value;
                    thread.finished = true;
                    thread.queue.wake();
                }
            });
            return Ok(Some(Step::ExitThread(0)));
        }
        // ThreadProc that `ret`s to the planted 0 return address: RIP becomes
        // 0, or the next fetch faults at VA 0. Both mean normal exit (code in
        // RAX). A null *data* access falls through to the fault arm below.
        let rip_now = core.engine().read_rip().unwrap_or(0);
        if rip_now == 0 || returned_into_zero(&run.invalid_memory) {
            let code = u32::try_from(core.engine().read_rax().unwrap_or(0) & u64::from(u32::MAX))
                .unwrap_or(0);
            if crate::knobs::mt_debug() {
                tracing::error!(
                    "[mt] worker_main exit tid={:#x} code={code} (ret-to-0)",
                    self.tid
                );
            }
            return Ok(Some(Step::ExitThread(code)));
        }
        // Invalid guest access must not soft-yield forever (same RIP retried).
        // Primary session path treats this as a hard stop; workers must too.
        // Logged for the same reason as the emulation-error arm above.
        if run.invalid_memory.hit {
            let direction = access_direction(run.invalid_memory.access_type);
            // A write carries the value it tried to store, which is how a
            // corrupted-pointer fault is told from a partial-width one.
            let stored = if run.invalid_memory.access_type == 1 {
                format!(" value={:#x}", run.invalid_memory.value)
            } else {
                String::new()
            };
            // Re-probe the same address through the ordinary engine read path,
            // immediately after the verdict, and report the answer beside it.
            // This is the split that decides which layer owns the bug: a page
            // that reads back fine microseconds later means the *resolve chain*
            // that produced the verdict was wrong (stale generation / bad
            // refill), while a page still refused means it really was absent
            // from the page map at that instant (a VAD/free walking into a
            // neighbour). Nothing here changes behaviour — the probe is a read
            // of `size` bytes into a scratch buffer, and every failure of the
            // probe itself is reported rather than propagated.
            let probe = re_probe_after_fault(
                core.engine(),
                run.invalid_memory.address,
                run.invalid_memory.size,
            );
            // Guest stack and registers, the same capture the primary emits. A
            // worker fault has no other record of where it came from: the
            // unhandled access is reported by tid and RIP only, and for a
            // compiler-emitted trap (`int3`/`ud2` past a noreturn path,
            // exc 0x80000003) the caller frames are the whole diagnosis — the
            // guest prints no FATAL line for a trap reached without a log call.
            let soft_apis = core.soft_apis().clone();
            core.with_locked(|engine, winapi_state| {
                crate::session::fault_capture(
                    engine,
                    winapi_state,
                    self.tid,
                    &run.invalid_memory,
                    &soft_apis,
                );
            });
            let detail = format!(
                "tid={:#x} rip={:#x} access={direction} addr={:#x} size={}{stored} exc={:#x} reprobe={probe}",
                self.tid,
                rip_now,
                run.invalid_memory.address,
                run.invalid_memory.size,
                run.invalid_memory.exception_code,
            );
            tracing::error!(
                target: "wiegui",
                tid = format_args!("{:#x}", self.tid),
                addr = format_args!("{:#x}", run.invalid_memory.address),
                exc = format_args!("{:#x}", run.invalid_memory.exception_code),
                size = run.invalid_memory.size,
                access = %direction,
                value = format_args!("{:#x}", run.invalid_memory.value),
                rip = format_args!("{:#x}", rip_now),
                reprobe = %probe,
                "worker thread invalid guest memory — failing the run (was a silent thread exit)"
            );
            // The consequence line, because this is the arm whose absence cost
            // two rounds: a dead worker does not report itself, the *guest*
            // does — as a handshake mismatch or a timeout minutes later.
            tracing::error!(
                target: "wiegui",
                "{detail} — worker {:#x} is dead; guest synchronization waiting on it \
                 will now time out or mismatch, and that timeout is a symptom, not the cause",
                self.tid
            );
            record_worker_fault(detail);
            // Same reasoning as the emulation-error arm: a dead worker must not
            // leave the process deadlocked on guest synchronization that
            // expects it to arrive.
            core.with_locked(|_, winapi_state| winapi_state.scheduler().mark_process_dying());
            return Ok(Some(Step::ExitThread(1)));
        }
        Ok(None)
    }
}

// ── Single worker main (every backend) ─────────────────────────────────

/// Where a worker's engine comes from.
///
/// The VM is the exception to "build it and move it in": Hypervisor.framework
/// allows one vCPU per thread, so `hv_vcpu_create` has to happen on the worker
/// thread itself, over the machine the primary engine already opened.
enum WorkerEngine {
    Ready(Box<dyn CpuEngine>),
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    Vm(Arc<wie_cpu::vm::VmShared>, Arc<RwLock<GuestMemory>>),
}

impl WorkerEngine {
    fn into_engine(self) -> Result<Box<dyn CpuEngine>, String> {
        match self {
            Self::Ready(engine) => Ok(engine),
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            Self::Vm(shared, mem) => {
                match wie_cpu::vm::VmCpu::attach(Arc::clone(&shared), Arc::clone(&mem)) {
                    Ok(cpu) => Ok(Box::new(cpu) as Box<dyn CpuEngine>),
                    Err(error) => {
                        // Out of the machine's vCPU slots, not broken: a guest
                        // may hold more threads than the VM has slots for. Run
                        // this one interpreted on the same memory rather than
                        // failing a thread the guest expects to start.
                        tracing::warn!(
                            error = %error,
                            "no vCPU for this guest thread — running it interpreted"
                        );
                        let temp = IcedCpu::new_standalone_with_mem(mem);
                        Ok(Box::new(IcedCpu::new_shared(&temp)))
                    }
                }
            }
        }
    }
}

/// One worker's lifecycle: run its quantum loop, then release its TEB page
/// back to the pool.
///
/// The TEB release is deliberately the LAST act: the engine is dropped before
/// the page returns to the pool, so no live engine can access a page that a
/// future worker reuses.
#[expect(
    clippy::too_many_arguments,
    reason = "worker lifecycle entry point: each parameter is a distinct per-worker resource whose ownership moves onto the host thread"
)]
// The wide signature is a worker-lifecycle helper: every resource is
// per-worker and ownership moves onto this host thread for its whole life.
#[allow(clippy::too_many_arguments)]
fn worker_main(
    engine: Box<dyn CpuEngine>,
    shared_winapi: Arc<Mutex<WinApiState>>,
    shared_heap: Arc<Mutex<GuestHeap>>,
    config: Arc<ProcessConfig>,
    tid: u32,
    lock_wait_stats: Arc<LockWaitStats>,
    teb: wie_cpu::PerThreadTeb,
    worker_teb_pool: Arc<Mutex<WorkerTebPool>>,
    cpu_stats: WorkerCpuStats,
    worker_time: Arc<WorkerTimeStats>,
    stack: Option<wie_winapi::port::StackAllocation>,
) {
    let mut engine = run_worker(
        engine,
        Arc::clone(&shared_winapi),
        Arc::clone(&shared_heap),
        config,
        tid,
        Arc::clone(&lock_wait_stats),
        teb,
        cpu_stats,
        Arc::clone(&worker_time),
    );
    // Last publish before the engine dies: this is what makes a *finished*
    // worker's work visible to the session profile (the common case — a guest
    // that joins its threads has no live worker left to publish).
    cpu_stats.publish(engine.as_ref());
    // Every exit path (guest `ExitThread`, the thread function returning,
    // `TerminateThread`, a fault, the process dying) lands here, so this is the
    // one place a thread's heap cache can be returned to the shared free lists.
    // The thread is stopped and its engine is still alive, which is exactly the
    // condition the host is allowed to touch another thread's cache under.
    {
        let mut heap = lock(&shared_heap);
        let flushed =
            crate::guest_heap_accel::flush_thread_cache(engine.as_mut(), &mut heap, teb.va());
        if flushed > 0 {
            tracing::debug!(tid, flushed, "flushed the worker's heap cache");
        }
    }
    // The guest stack goes back before the engine does: this is the one point
    // where the thread that ran on it has left guest code for good (every exit
    // — `ExitThread`, a returning thread proc, `TerminateThread`, a fault, the
    // process dying — converges here) and the engine that can unmap it is still
    // alive. Nothing else reads a worker's stack: its `TEB.StackBase`/`Limit`
    // live in the TEB page, and a joiner waits on the thread object.
    release_worker_stack(
        engine.as_mut(),
        &shared_winapi,
        &lock_wait_stats,
        tid,
        stack,
    );
    // Engine is dead: its TEB page cannot be accessed anymore. Return the
    // page to the pool for the next worker (re-init zero-fills it).
    drop(engine);
    if crate::knobs::mt_debug() {
        tracing::error!(
            "[mt] worker_main release teb tid={tid:#x} teb={:#x}",
            teb.va()
        );
    }
    lock(&worker_teb_pool).release(teb);
}

/// The worker's quantum loop; returns the engine so the caller can drop it
/// before the TEB page is released.
// The wide signature is a load-bearing worker-lifecycle helper: every resource
// is per-worker and ownership moves onto the host thread.
#[allow(clippy::too_many_arguments)]
fn run_worker(
    mut engine: Box<dyn CpuEngine>,
    shared_winapi: Arc<Mutex<WinApiState>>,
    shared_heap: Arc<Mutex<GuestHeap>>,
    config: Arc<ProcessConfig>,
    tid: u32,
    lock_wait_stats: Arc<LockWaitStats>,
    teb: wie_cpu::PerThreadTeb,
    cpu_stats: WorkerCpuStats,
    worker_time: Arc<WorkerTimeStats>,
) -> Box<dyn CpuEngine> {
    if crate::knobs::mt_debug() {
        tracing::error!("[mt] worker_main start tid={tid:#x} teb={:#x}", teb.va());
    }
    let layout = &config.layout;
    let fake_api_end = layout.fake_api_end();

    if let Err(e) = engine.install_runtime_hooks(
        layout.fake_api.base,
        fake_api_end,
        config.stop_bitmap.clone(),
    ) {
        tracing::error!(tid, error = %e, "failed to install runtime hooks for worker");
        if crate::knobs::mt_debug() {
            tracing::error!("[mt] worker_main hooks failed tid={tid:#x}: {e}");
        }
        // Always mark finished so joiners do not hang forever.
        let winapi_state = lock_wait(&shared_winapi, &lock_wait_stats);
        finish_tid(&winapi_state, tid, 1);
        return engine;
    }
    // The process exit raises this to get this thread out of guest code; see
    // `wie_cpu::StopSignal`.
    engine.install_stop_signal(config.stop_signal.clone());

    // Load initial thread context set by CreateThread.
    {
        let winapi_state = lock_wait(&shared_winapi, &lock_wait_stats);
        if let Some(ctx) = winapi_state.saved_thread_context(tid) {
            drop(winapi_state);
            engine.restore_thread_context(&ctx);
            engine.on_thread_switch();
        }
    }

    // Bind THIS engine to THIS worker's TEB page. Must run AFTER
    // `restore_thread_context`: the stored context carries the creator's GS
    // base (the primary's GS_BASE) and would otherwise clobber the
    // per-thread binding.
    engine.set_gs_base(teb.va());

    // DLLs hear of the thread before its start routine runs, on its own TEB.
    {
        let mut winapi_state = lock_wait(&shared_winapi, &lock_wait_stats);
        winapi_state.activate_thread(tid);
        if let Err(error) =
            wie_winapi::dll_lifecycle::thread_started(&mut *engine, &mut winapi_state, tid)
        {
            tracing::error!(tid, %error, "failed to send DLL thread attach");
        }
    }

    let mut link = crate::quantum::ThreadLink::default();
    let mut core = match QuantumCore::new(
        &mut *engine,
        &config,
        &shared_winapi,
        &shared_heap,
        tid,
        &lock_wait_stats,
        &mut link,
    ) {
        Ok(core) => core,
        Err(e) => {
            tracing::error!(tid, error = %e, "failed to build worker quantum executor");
            let winapi_state = lock_wait(&shared_winapi, &lock_wait_stats);
            finish_tid(&winapi_state, tid, 1);
            return engine;
        }
    };
    let mut hooks = WorkerHooks {
        tid,
        teb_va: teb.va(),
        timing: Arc::clone(&worker_time),
        pending_callbacks: Vec::new(),
    };
    loop {
        let step = match core.step(&mut hooks) {
            Ok(step) => step,
            Err(e) => {
                tracing::warn!(tid, error = %e, "worker step error");
                let winapi_state = lock_wait(&shared_winapi, &lock_wait_stats);
                finish_tid(&winapi_state, tid, 1);
                return engine;
            }
        };
        match step {
            Step::Next => {}
            Step::PureCompute => {
                // Pure-compute quantum exhausted — yield so peers can run.
                // Also a natural (and rare) publish point, so a worker that is
                // still alive when the session finalizes its profile is not
                // invisible to the coverage numbers.
                cpu_stats.publish(core.engine());
                // A thread spinning in guest code makes no API call, so this
                // is the only place it can see the process exit (or its own
                // termination): without it, `join_workers` waits on it forever.
                {
                    let winapi_state = lock_wait(&shared_winapi, &lock_wait_stats);
                    if winapi_state.is_process_dying() || winapi_state.is_thread_stopping(tid) {
                        finish_tid(&winapi_state, tid, 1);
                        return engine;
                    }
                }
                std::thread::yield_now();
            }
            Step::Park(reason) => {
                // Block outside the WinAPI lock. The primary's drain covers
                // CreateThread spawns for the whole process, so the worker
                // passes no-op drains; `process_dying` mid-wait finishes the
                // thread (joiners never hang). Parked wall time is the
                // worker-side idle residency for the `WIE_RUNTIME_PROFILE`
                // workers line.
                let park_t0 = worker_time.enabled().then(Instant::now);
                // Under vCPU pressure a blocked thread lends its vCPU to a
                // starved one and takes a fresh one back when it wakes.
                release_before_park(core.engine(), &reason);
                let api_result = core.park(reason, &mut || {}, &mut || {
                    let winapi_state = lock_wait(&shared_winapi, &lock_wait_stats);
                    finish_tid(&winapi_state, tid, 1);
                });
                let reclaimed = reclaim_after_park(core.engine(), tid, &mut || {
                    let winapi_state = lock_wait(&shared_winapi, &lock_wait_stats);
                    winapi_state.is_process_dying() || winapi_state.is_thread_stopping(tid)
                });
                match reclaimed {
                    Ok(Reclaim::Ready) => {}
                    Ok(Reclaim::Stop) => {
                        let winapi_state = lock_wait(&shared_winapi, &lock_wait_stats);
                        finish_tid(&winapi_state, tid, 1);
                        return engine;
                    }
                    Err(e) => {
                        tracing::warn!(tid, error = %e, "worker lost its vCPU");
                        let winapi_state = lock_wait(&shared_winapi, &lock_wait_stats);
                        finish_tid(&winapi_state, tid, 1);
                        return engine;
                    }
                }
                if let Some(t0) = park_t0 {
                    worker_time.add_park(t0.elapsed().as_nanos());
                }
                if let Some(result) = api_result {
                    let winapi_state = lock_wait(&shared_winapi, &lock_wait_stats);
                    if winapi_state.is_process_dying() {
                        finish_tid(&winapi_state, tid, 1);
                        return engine;
                    }
                    let _ = core
                        .engine()
                        .return_from_win64_api(u64::from(result))
                        .map_err(|e| tracing::error!("guest stack corrupted on wait park: {e}"));
                }
            }
            Step::ExitThread(code) => {
                tracing::debug!(tid, code, "worker thread exited");
                let winapi_state = lock_wait(&shared_winapi, &lock_wait_stats);
                finish_tid(&winapi_state, tid, code);
                return engine;
            }
            Step::Stop(term) => {
                // Worker-side hard stop: unresolved fake API, SEH failure, or
                // emulation error. Same finish as a thread failure.
                tracing::warn!(tid, error = %format!("{term:?}"), "worker quantum stopped");
                let winapi_state = lock_wait(&shared_winapi, &lock_wait_stats);
                finish_tid(&winapi_state, tid, 1);
                return engine;
            }
        }
    }
}

// ── Common helpers ────────────────────────────────────────────────────

#[cfg(test)]
#[allow(clippy::expect_used, clippy::indexing_slicing, clippy::as_conversions)]
mod tests {
    use super::{
        LockWaitStats, WorkerExportSample, WorkerTebPool, WorkerTimeStats, lock, lock_timed,
        lock_wait,
    };
    use crate::memory::DEFAULT_LAYOUT;
    use crate::mt_runtime::{ProcessConfig, ProcessResources};
    use crate::session::GuestTid;
    use std::sync::{Arc, Mutex, RwLock};
    use wie_cpu::guest_layout::TEB_PAGE_SIZE;
    use wie_cpu::{CpuEngine, GuestMemory, IcedCpu, RwxPerms, ThreadContext};
    use wie_pe::ProcessIdentity;
    use wie_winapi::port::PendingSpawn;

    /// A fresh pool over the default layout's worker TEB range.
    fn test_pool() -> WorkerTebPool {
        WorkerTebPool::new(&DEFAULT_LAYOUT).expect("default worker TEB pool")
    }

    /// The pool hands out distinct, page-aligned TEB pages and reuses a page
    /// after `release` (spawn/join cycles must not exhaust the range).
    #[test]
    fn worker_teb_pool_allocates_distinct_and_reuses_released() {
        let mut pool = test_pool();
        let capacity = pool.capacity();
        assert!(capacity >= 2, "layout must hold at least two worker TEBs");

        let first = pool.allocate().expect("first page");
        let second = pool.allocate().expect("second page");
        assert_ne!(
            first.va(),
            second.va(),
            "concurrent workers get distinct pages"
        );
        assert_eq!(first.va(), DEFAULT_LAYOUT.worker_tebs.base);
        assert_eq!(
            second.va(),
            DEFAULT_LAYOUT.worker_tebs.base + TEB_PAGE_SIZE as u64,
            "linear bump: second page is one page past the first"
        );

        // Release: the page returns for immediate reuse, distinct from the
        // still-live page.
        pool.release(first);
        let reused = pool.allocate().expect("reused page");
        assert_eq!(reused.va(), first.va(), "released page is reused");
        let _ = second;
    }

    /// Allocation reports exhaustion instead of reusing a live page, and a
    /// release unblocks the next allocation.
    #[test]
    fn worker_teb_pool_exhausts_then_unblocks_on_release() {
        let mut pool = test_pool();
        let capacity = pool.capacity();
        let mut live = Vec::new();
        for _ in 0..capacity {
            live.push(pool.allocate().expect("page within capacity"));
        }
        assert!(
            pool.allocate().is_none(),
            "no free pages while every page is live"
        );
        pool.release(live.remove(0));
        let unblocked = pool.allocate().expect("release unblocks allocation");
        assert_eq!(unblocked.va(), live[0].va() - TEB_PAGE_SIZE as u64);
    }

    /// End-to-end: `drain_spawns` allocates a distinct TEB per worker,
    /// initializes it with the worker's own stack bounds and the process PEB,
    /// and the exited worker's page returns to the pool for the next spawn.
    ///
    /// Uses the real iced backend + shared `GuestMemory`, so the TEB writes
    /// are plain soft-translated guest stores exactly as in a live session.
    #[test]
    fn drain_spawns_initializes_distinct_worker_tebs_and_reuses_after_exit() {
        let process = ProcessIdentity {
            module_file_name: "teb-test.exe".to_owned(),
            module_path: r"C:\teb-test.exe".to_owned(),
            current_directory: r"C:\".to_owned(),
            command_line: "teb-test.exe".to_owned(),
        };
        let winapi_state = crate::memory::default_winapi_state(
            &DEFAULT_LAYOUT,
            Arc::default(),
            &process,
            wie_cpu::guest_layout::ROOT_GUEST_PROCESS_ID,
            0,
        )
        .expect("winapi state");
        // The shared guest memory: primary engine + every worker share it.
        let primary_cpu = IcedCpu::open_x86_64();
        let mem = Arc::clone(primary_cpu.guest_mem_arc());
        let mut engine: Box<dyn wie_cpu::CpuEngine> = Box::new(primary_cpu);
        // Map the pages drain_spawns writes: the worker TEB pool (init target)
        // and the primary TEB page (last-error mirror publish target).
        engine
            .mem_map(
                DEFAULT_LAYOUT.worker_tebs.base,
                DEFAULT_LAYOUT.worker_tebs.size,
                RwxPerms::READ_WRITE,
            )
            .expect("map worker TEB pool");
        engine
            .mem_map(
                DEFAULT_LAYOUT.teb_low.base,
                DEFAULT_LAYOUT.teb_low.size,
                RwxPerms::READ_WRITE,
            )
            .expect("map primary TEB page");

        let config = ProcessConfig {
            soft_apis: crate::hooks::SoftApiTable::default(),
            environment: crate::memory::default_winapi_environment(
                &DEFAULT_LAYOUT,
                0x1400_0000,
                0,
                0,
                0,
                0,
                0,
            ),
            layout: DEFAULT_LAYOUT,
            // Fake-API window bitmap: worker hook install validates its size
            // against the 4 MiB window before the worker can run a quantum.
            stop_bitmap: Arc::<[u8]>::from(vec![0_u8; DEFAULT_LAYOUT.fake_api.size / 8]),
            stop_signal: winapi_state.stop_signal(),
            primary_tid: GuestTid(wie_winapi::port::PRIMARY_THREAD_ID),
            process_id: wie_cpu::guest_layout::ROOT_GUEST_PROCESS_ID,
            static_dll_mains: Vec::new(),
        };
        let heap = winapi_state.heap_arc();
        let spawns_waiting = winapi_state.spawns_waiting();
        let mut resources = ProcessResources {
            config,
            engine,
            guest_mem: Some(Arc::clone(&mem)),
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            shared_vm: None,
            spawns_waiting,
            drained_at: None,
            shared_winapi: Arc::new(Mutex::new(winapi_state)),
            shared_heap: heap,
            lock_wait_stats: Arc::new(LockWaitStats::new()),
            worker_time: Arc::new(WorkerTimeStats::new()),
            shared_message_queue: Arc::new(Mutex::new(wie_winapi::port::MessageQueue::default())),
            worker_joins: Vec::new(),
            frame_stop_target: std::sync::atomic::AtomicU64::new(0),
            primary_link: crate::quantum::ThreadLink::default(),
            worker_teb_pool: Arc::new(Mutex::new(test_pool())),
        };

        // One pending spawn: fresh worker thread with its own stack range. The
        // range is the test's own `mem_map`, not an allocator span, so the
        // spawn owns nothing to hand back (`stack: None`).
        let spawn = |tid: u32, handle: u64, stack_base: u64, stack_size: usize| PendingSpawn {
            tid,
            handle,
            start_address: 0x1400_1000,
            parameter: 0,
            stack_base,
            stack_size,
            stack: None,
        };
        let stack_a = 0x0000_0000_2200_0000_u64;
        let stack_size = 0x10_0000_usize;
        let worker_a = {
            let tid = 0x5679_u32;
            resources.with_mut(|_, state| {
                state.scheduler().register_thread(tid, ThreadContext::new());
                state
                    .scheduler()
                    .queue_spawn(spawn(tid, 0x8000_0001, stack_a, stack_size));
            });
            tid
        };
        resources.drain_spawns().expect("spawn worker A");
        // Join before reading: the page is initialized on the worker thread,
        // through that worker's OWN engine (a VM vCPU only exists on the thread
        // that runs it), so a drained spawn does not order the init against
        // this read. Init still comes before the worker's first guest
        // instruction, and the fields stay put when the page returns to the
        // pool.
        resources.join_workers();
        let teb_a = read_worker_teb(&mem, worker_a, DEFAULT_LAYOUT.worker_tebs.base);
        assert_eq!(
            teb_a.self_ptr, DEFAULT_LAYOUT.worker_tebs.base,
            "TEB.Self points at this worker's own page"
        );
        assert_eq!(
            teb_a.stack_top,
            stack_a + stack_size as u64,
            "TEB.StackBase is this worker's stack top"
        );
        assert_eq!(
            teb_a.stack_limit, stack_a,
            "TEB.StackLimit is this worker's stack base"
        );
        assert_eq!(
            teb_a.peb, DEFAULT_LAYOUT.peb.base,
            "every TEB points at the process PEB"
        );
        assert_eq!(teb_a.last_error, 0, "fresh TEB starts with zero last-error");

        // Second spawn: the exited worker's page returns to the pool and is
        // handed to the next worker (same VA — release → reuse).
        let worker_b = {
            let tid = 0x567A_u32;
            resources.with_mut(|_, state| {
                state.scheduler().register_thread(tid, ThreadContext::new());
                state.scheduler().queue_spawn(spawn(
                    tid,
                    0x8000_0002,
                    stack_a + 0x20_0000,
                    stack_size,
                ));
            });
            tid
        };
        resources.drain_spawns().expect("spawn worker B");
        // Same ordering as worker A, and it is what makes the read meaningful:
        // B's own init has to land on the page before the snapshot, or the
        // values could still be A's.
        resources.join_workers();
        let teb_b = read_worker_teb(&mem, worker_b, DEFAULT_LAYOUT.worker_tebs.base);
        assert_eq!(
            teb_b.self_ptr, teb_a.self_ptr,
            "the exited worker's page is reused by the next worker"
        );
        assert_eq!(
            teb_b.stack_top,
            stack_a + 0x20_0000 + stack_size as u64,
            "reused page is re-initialized with the NEW worker's stack"
        );
    }

    /// Snapshot of the standard TEB fields at the FIRST page of the pool
    /// (the deterministic allocation order for the test above).
    struct TebSnapshot {
        self_ptr: u64,
        stack_top: u64,
        stack_limit: u64,
        peb: u64,
        last_error: u32,
    }

    fn read_worker_teb(mem: &Arc<RwLock<GuestMemory>>, _tid: u32, teb_va: u64) -> TebSnapshot {
        use wie_cpu::guest_layout::{
            TEB_LAST_ERROR_OFFSET, TEB_PEB_OFFSET, TEB_SELF_OFFSET, TEB_STACK_BASE_OFFSET,
            TEB_STACK_LIMIT_OFFSET,
        };
        // Read through a temporary engine over the SAME shared memory the
        // worker wrote (plain soft-translated guest memory access).
        let mut cpu = IcedCpu::new_standalone_with_mem(Arc::clone(mem));
        let read_u64 = |cpu: &mut IcedCpu, va: u64| -> u64 {
            let mut bytes = [0_u8; 8];
            cpu.mem_read(va, &mut bytes).expect("read TEB field");
            u64::from_le_bytes(bytes)
        };
        let mut err_bytes = [0_u8; 4];
        cpu.mem_read(teb_va + TEB_LAST_ERROR_OFFSET, &mut err_bytes)
            .expect("read TEB last-error");
        TebSnapshot {
            self_ptr: read_u64(&mut cpu, teb_va + TEB_SELF_OFFSET),
            stack_top: read_u64(&mut cpu, teb_va + TEB_STACK_BASE_OFFSET),
            stack_limit: read_u64(&mut cpu, teb_va + TEB_STACK_LIMIT_OFFSET),
            peb: read_u64(&mut cpu, teb_va + TEB_PEB_OFFSET),
            last_error: u32::from_le_bytes(err_bytes),
        }
    }

    /// The worker TEB pool region holds whole TEB pages and never overlaps
    /// the primary TEB at `GS_BASE` (a compile-time gate; asserted here for
    /// the default layout too so a future layout edit is caught in tests).
    #[test]
    fn worker_teb_layout_is_page_aligned_and_disjoint_from_primary() {
        let region = DEFAULT_LAYOUT.worker_tebs;
        assert!(region.size.is_multiple_of(TEB_PAGE_SIZE));
        assert!(!region.contains(wie_cpu::GS_BASE));
        // The primary page is exactly one TEB_PAGE_SIZE; the pool never
        // aliases it (PerThreadTeb::primary lives at GS_BASE).
        assert_ne!(region.base, wie_cpu::GS_BASE);
    }

    /// **The plan's assertion, through the real funnel.** `channel → state` is
    /// the cycle the `PresentChannel` doc comment says cannot happen: a thread
    /// holding the present channel must not be able to take the big
    /// `WinApiState`, because the UI thread takes them the other way round.
    ///
    /// This goes through [`lock_wait`], not through `lock_order::enter`, so it
    /// fails if the wiring is dropped — the assertion firing here is the whole
    /// point, and an assertion nobody has seen fire is indistinguishable from a
    /// no-op.
    #[test]
    fn lock_wait_panics_while_the_present_channel_is_held() {
        use wie_winapi::lock_order::{Lock, enter};

        let process = wie_pe::ProcessIdentity {
            module_file_name: "lock-order-test.exe".to_owned(),
            module_path: r"C:\lock-order-test.exe".to_owned(),
            current_directory: r"C:\".to_owned(),
            command_line: "lock-order-test.exe".to_owned(),
        };
        let state = crate::memory::default_winapi_state(
            &crate::DEFAULT_LAYOUT,
            Arc::default(),
            &process,
            wie_cpu::guest_layout::ROOT_GUEST_PROCESS_ID,
            0,
        )
        .expect("winapi state");
        let state = Mutex::new(state);
        let stats = LockWaitStats::new();

        // The guest side: state → channel is the documented order.
        {
            let _state = lock_wait(&state, &stats);
            let channel = enter(Lock::Channel);
            drop(channel);
        }

        // The presenter side, one step too far: holding the channel, reaching
        // for the state. This is the deadlock, and it must panic before the
        // blocking `lock`.
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _channel = enter(Lock::Channel);
            let _state = lock_wait(&state, &stats);
        }));
        assert!(
            panicked.is_err(),
            "channel → state through lock_wait must panic, not deadlock"
        );
    }

    /// `lock_wait` records total + max into the guest side of the stats
    /// while profiling is enabled; a held lock makes the recorded wait
    /// non-trivial so the max path is exercised.
    #[test]
    fn lock_wait_accumulates_guest_total_and_max_when_enabled() {
        let stats = LockWaitStats::new();
        stats.set_enabled(true);
        let state = Arc::new(Mutex::new(42_u32));
        let (tx, rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn({
            let state = Arc::clone(&state);
            move || {
                let _guard = lock(&state);
                let _ = tx.send(());
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        });
        let _ = rx.recv();
        let guard = lock_timed(&state, &stats);
        assert_eq!(*guard, 42);
        drop(guard);
        drop(holder.join());

        let snap = stats.snapshot();
        assert!(
            snap.guest_total_ns >= 5_000_000,
            "the 10 ms held lock must be observed (got {} ns)",
            snap.guest_total_ns
        );
        assert!(
            snap.guest_max_ns >= 5_000_000,
            "the max counter must capture the same wait (got {} ns)",
            snap.guest_max_ns
        );
        assert_eq!(snap.presenter_total_ns, 0);
        assert_eq!(snap.presenter_max_ns, 0);
    }

    /// Disabled mode: `lock_wait` returns the guard without recording —
    /// the snapshot stays zero even across acquisitions, so the hot path
    /// pays only the atomic gate load.
    #[test]
    fn lock_wait_disabled_records_nothing() {
        let stats = LockWaitStats::new();
        assert!(!stats.enabled(), "stats start disabled");
        let state = Arc::new(Mutex::new(7_u32));
        {
            let guard = lock_timed(&state, &stats);
            assert_eq!(*guard, 7);
        }
        {
            let guard = lock_timed(&state, &stats);
            assert_eq!(*guard, 7);
        }
        let snap = stats.snapshot();
        assert_eq!(snap.guest_total_ns, 0);
        assert_eq!(snap.guest_max_ns, 0);
        assert_eq!(snap.presenter_total_ns, 0);
        assert_eq!(snap.presenter_max_ns, 0);
    }

    /// **An uncontended acquisition must not be timed at all.**
    ///
    /// `lock_wait` is taken several times per guest quantum; on a DOOM Retro
    /// run that is 8.6 M acquisitions per 60 s. Timing each one with
    /// `Instant::now()`/`elapsed()` put ~17 M host clock reads on the guest
    /// thread for a statistic that only means anything when the lock actually
    /// blocked, which profiled as `mach_absolute_time` overhead rather than as
    /// contention. The contract is therefore: enabled profiling plus a free
    /// lock records nothing, and a *contended* acquisition still records (the
    /// sibling test above covers that half).
    #[test]
    fn lock_timed_uncontended_records_no_wait() {
        let stats = LockWaitStats::new();
        stats.set_enabled(true);
        let state = Mutex::new(11_u32);
        for _ in 0..100 {
            let guard = lock_timed(&state, &stats);
            assert_eq!(*guard, 11);
        }
        let snap = stats.snapshot();
        assert_eq!(snap.guest_total_ns, 0, "a free lock has no wait to record");
        assert_eq!(snap.guest_max_ns, 0);
    }

    /// A poisoned-but-free lock must still yield its guard: `try_lock` reports
    /// that case as `Poisoned`, and the recovery has to match [`lock`]'s
    /// (`into_inner`), otherwise enabling profiling would turn a recoverable
    /// poison into a panic on a path that used to recover.
    #[test]
    fn lock_timed_recovers_a_poisoned_guard() {
        let stats = LockWaitStats::new();
        stats.set_enabled(true);
        let state = Arc::new(Mutex::new(3_u32));
        let poisoner = Arc::clone(&state);
        let panicked = std::thread::spawn(move || {
            let _guard = poisoner.lock().expect("first lock");
            panic!("poison the mutex");
        })
        .join();
        assert!(panicked.is_err(), "the holder must have panicked");

        let guard = lock_timed(&state, &stats);
        assert_eq!(*guard, 3, "the value survives the poisoning thread");
    }

    /// The `record_presenter` side accumulates independently of the guest
    /// side (the two never mix).
    #[test]
    fn record_presenter_is_independent_from_guest() {
        let stats = LockWaitStats::new();
        stats.set_enabled(true);
        stats.record_guest(1_000);
        stats.record_guest(3_000);
        stats.record_presenter(5_000);
        let snap = stats.snapshot();
        assert_eq!(snap.guest_total_ns, 4_000);
        assert_eq!(snap.guest_max_ns, 3_000);
        assert_eq!(snap.presenter_total_ns, 5_000);
        assert_eq!(snap.presenter_max_ns, 5_000);
    }

    /// A guest wait is attributed to the handler that published itself as the
    /// `shared_winapi` holder while the waiter blocked, and the report's wait
    /// count tracks the contended acquisitions — the two things `guest_ms` alone
    /// cannot say (who, and one stall or many).
    ///
    /// The wait is real (a peer holds the mutex for 10 ms), so the recorded
    /// `ns` is non-zero and the max path is the one exercised.
    #[test]
    fn lock_wait_attributes_the_max_wait_to_its_holder() {
        const HOLDER_VA: u64 = 0x7ff0_0000_0abc;
        const HOLDER_TID: u64 = 0x1234;
        let stats = Arc::new(LockWaitStats::new());
        stats.set_enabled(true);
        assert_eq!(stats.holder(), (0, 0), "nobody published yet");

        let state = Arc::new(Mutex::new(5_u32));
        let (tx, rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn({
            let state = Arc::clone(&state);
            let stats = Arc::clone(&stats);
            move || {
                let _guard = lock(&state);
                let _mark = stats
                    .mark_holder(HOLDER_TID, HOLDER_VA)
                    .expect("enabled stats publish the holder");
                let _ = tx.send(());
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        });
        let _ = rx.recv();
        assert_eq!(
            stats.holder(),
            (HOLDER_VA, HOLDER_TID),
            "the holding handler is published while it runs"
        );
        let guard = lock_timed(&state, &stats);
        assert_eq!(*guard, 5);
        drop(guard);
        drop(holder.join());

        let snap = stats.snapshot();
        assert_eq!(snap.guest_waits, 1, "one contended acquisition");
        assert!(
            snap.guest_max_ns >= 5_000_000,
            "the 10 ms held lock must be the max (got {} ns)",
            snap.guest_max_ns
        );
        assert_eq!(
            snap.max_holder_api_va, HOLDER_VA,
            "the max wait names the handler that held the lock"
        );
        assert_eq!(snap.max_holder_tid, HOLDER_TID);
        assert_eq!(
            stats.holder(),
            (0, 0),
            "the mark restores the previous (empty) holder on drop"
        );
    }

    /// Only a **new max** re-attributes: a shorter wait recorded while some
    /// other handler is published keeps the label the max earned, and every
    /// recorded wait still counts toward the contended total.
    #[test]
    fn lock_wait_keeps_the_max_holder_when_a_shorter_wait_follows() {
        const MAX_VA: u64 = 0x7ff0_0000_0100;
        let stats = LockWaitStats::new();
        stats.set_enabled(true);
        stats.record_guest_wait(2_000_000, MAX_VA, 0x11);
        stats.record_guest_wait(1_000, 0x7ff0_0000_0200, 0x22);

        let snap = stats.snapshot();
        assert_eq!(snap.guest_waits, 2);
        assert_eq!(snap.guest_total_ns, 2_001_000);
        assert_eq!(snap.guest_max_ns, 2_000_000);
        assert_eq!(
            snap.max_holder_api_va, MAX_VA,
            "the attribution belongs to the wait that set the max"
        );
        assert_eq!(snap.max_holder_tid, 0x11);
    }

    /// Disabled profiling publishes no holder: the gate short-circuits before
    /// any store, so a stale holder can never leak into a later enabled run.
    #[test]
    fn mark_holder_is_a_no_op_when_disabled() {
        let stats = LockWaitStats::new();
        assert!(stats.mark_holder(0x1234, 0x7ff0_0000_0100).is_none());
        assert_eq!(stats.holder(), (0, 0));
    }

    /// Worker handler time accumulates per export, concurrently, with no lock:
    /// four threads record into two exports and the folded rows are exact
    /// (count and nanoseconds), while the aggregate stays the sum of the rows.
    #[test]
    fn worker_time_stats_accumulate_per_export_lock_free() {
        const SLEEP_VA: u64 = 0x7ff0_0000_0100;
        const WAIT_VA: u64 = 0x7ff0_0000_0200;
        const PER_THREAD: u64 = 250;
        const THREADS: u64 = 4;
        let stats = Arc::new(WorkerTimeStats::new());
        stats.set_enabled(true);

        let workers: Vec<_> = (0..THREADS)
            .map(|_| {
                let stats = Arc::clone(&stats);
                std::thread::spawn(move || {
                    for _ in 0..PER_THREAD {
                        stats.add_handler_for(SLEEP_VA, 10);
                        stats.add_handler_for(WAIT_VA, 3);
                    }
                })
            })
            .collect();
        for worker in workers {
            drop(worker.join());
        }

        let mut rows = stats.worker_exports();
        rows.sort_by_key(|row| row.api_va);
        assert_eq!(
            rows,
            vec![
                WorkerExportSample {
                    api_va: SLEEP_VA,
                    count: PER_THREAD * THREADS,
                    handler_ns: PER_THREAD * THREADS * 10,
                },
                WorkerExportSample {
                    api_va: WAIT_VA,
                    count: PER_THREAD * THREADS,
                    handler_ns: PER_THREAD * THREADS * 3,
                },
            ],
            "each export's row is exact under concurrent writers"
        );
        let row_total: u64 = rows.iter().map(|row| row.handler_ns).sum();
        assert_eq!(
            stats.snapshot().handler_ns,
            row_total,
            "the worker handler total must equal the sum of its rows"
        );
    }

    /// The table's capacity is a bound, not a panic: past 256 distinct exports
    /// the extra rows are dropped while the aggregate total keeps counting them,
    /// so `workers: handler_ms=` stays the truth the breakdown divides.
    #[test]
    fn worker_export_table_drops_rows_past_capacity_without_losing_the_total() {
        let stats = WorkerTimeStats::new();
        stats.set_enabled(true);
        for index in 0..300_u64 {
            stats.add_handler_for(0x7ff0_0000_0000 + index * 0x10, 100);
        }
        let rows = stats.worker_exports();
        assert_eq!(rows.len(), 256, "the table holds exactly its slot count");
        assert_eq!(stats.snapshot().handler_ns, 30_000, "every call counted");
        let row_total: u64 = rows.iter().map(|row| row.handler_ns).sum();
        assert_eq!(
            row_total,
            256 * 100,
            "the retained rows are the dropped ones"
        );
    }

    /// The required acceptance test for the cross-engine merge: a
    /// multithreaded guest's coverage total must account for its WORKER
    /// threads.
    ///
    /// Before the merge, `cpu_stats` read the primary engine only, so every
    /// worker engine's counters died with the worker: `cpp_threads` reported
    /// `iced=46` while the process-global interpreter counter had retired 180
    /// instructions (~500x undercount on a heavier run), and `mt_stress`
    /// reported 32 against 14389.
    ///
    /// The identity asserted here is exact, not a threshold: the aggregate is
    /// the primary engine's snapshot plus every published worker snapshot.
    /// Before the fix the left side was the primary alone, so it was strictly
    /// *less* than the worker sum and this test failed.
    #[test]
    fn cpp_threads_coverage_accounts_for_worker_engines() {
        let Some(path) = micro_exe_fixture("cpp_threads.exe") else {
            return; // fixture absent: reported by micro_exe_fixture
        };
        let mut session = crate::session::RuntimeSession::new_with_options(
            &path,
            wie_winapi::port::MessageQueueIdlePolicy::ExitOnIdle,
            crate::DEFAULT_LAYOUT,
            crate::SessionOptions::default(),
        )
        .expect("session");
        // Arm the profile without the env var: `finalize_profile` only fills
        // the CPU-stats snapshot when profiling is enabled.
        session.enable_frame_timing();
        let run = session.run_until_stop(4_096).expect("run to completion");
        assert!(
            matches!(
                run.termination,
                crate::EntryTraceTermination::ExitProcess { code: 0 }
            ),
            "cpp_threads must exit cleanly, got {:?}",
            run.termination
        );
        session.finalize_profile(0, 0, 0);

        let workers = session.worker_cpu_stats();
        let primary = session
            .primary_cpu_stats()
            .expect("primary engine stats")
            .exec;
        let aggregate = session.cpu_stats().expect("aggregate stats").exec;

        assert!(
            workers.iced_insns > 0,
            "the guest's worker threads must have retired instructions"
        );
        assert_eq!(
            aggregate.iced_insns,
            primary.iced_insns.saturating_add(workers.iced_insns),
            "aggregate iced_insns must be the primary engine plus every worker"
        );
        // The report the user actually reads must show the merged total.
        let line = session.profile().insn_coverage_line();
        assert!(
            line.contains(&format!("iced={}", aggregate.iced_insns)),
            "insn_coverage must report the merged count: {line}"
        );
    }

    /// Resolve a `micro-exes/out` fixture.
    ///
    /// A missing guest PE is a FAILURE, not a skip (see
    /// `crates/wie-runtime/tests/common/mod.rs` for the full policy): these
    /// binaries are gitignored, so "not built" is the default state of a fresh
    /// clone — exactly the state in which a coverage regression test must not
    /// be allowed to pass. `WIE_ALLOW_MISSING_GUESTS=1` is the documented
    /// escape hatch for a machine without the mingw-w64 cross toolchain.
    fn micro_exe_fixture(name: &str) -> Option<std::path::PathBuf> {
        let mut root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        root.pop(); // crates/
        root.pop(); // repo root
        let path = root.join("micro-exes/out").join(name);
        if path.is_file() {
            return Some(path);
        }
        if crate::knobs::allow_missing_guests() {
            eprintln!(
                "SKIPPED: missing guest fixture {} (allowed by WIE_ALLOW_MISSING_GUESTS)",
                path.display()
            );
            return None;
        }
        panic!(
            "missing guest fixture: {}\n\n\
             Build it with `make -C micro-exes`, or set WIE_ALLOW_MISSING_GUESTS=1 \
             to skip.",
            path.display()
        );
    }
}
