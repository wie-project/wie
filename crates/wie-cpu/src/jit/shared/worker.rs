//! Background compiler worker pool: the job queue, the per-entry wait cells
//! the guest blocks on, and the worker-side install path.
//!
//! Split out of `shared.rs` (file-size policy, ADR-002). The queue is held
//! only for the push/pop itself and never across a compilation, so producers
//! never wait behind worker installs.

use super::super::CacheEntry;
use super::super::block::BlockKind;
use super::super::config::{BG_QUEUE_CAP, JitConfig};
use super::super::lower::CompiledBlock;
use super::super::pipeline::NO_STALL_SKIP_CAP;
use super::super::tier::ChainTarget;
use super::JitShared;
use crate::lock::lock_unpoisoned;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak, mpsc};
use std::time::{Duration, Instant};

/// Per-entry completion token for background compiles.
///
/// One-shot `std::sync::mpsc` channel: the worker sends exactly once when it
/// resolves the entry (install / fail / drop), and a guest thread blocks in
/// `recv_timeout` for the remaining budget directly — no chunked condvar
/// polling, so there is no 1 ms latency floor. A token sent before the waiter
/// arrives buffers in the channel; `wait_timeout` still returns immediately.
///
/// The cell also carries the visit threshold that governed the promotion, so
/// a later wait timeout can re-arm cooldown hysteresis (doubling) even when
/// the waiting thread never computed the threshold itself (re-entry into an
/// already-Queued entry).
pub(in crate::jit) struct BgWaitCell {
    /// Sender half; taken and fired once by [`Self::notify_all`].
    tx: Mutex<Option<mpsc::Sender<()>>>,
    /// Receiver half; taken once by the first waiter. Later waiters get
    /// `None` from [`Self::wait_timeout`] and fall back to cache re-checks.
    rx: Mutex<Option<mpsc::Receiver<()>>>,
    /// Visit threshold that governed this promotion (cooldown doubling base).
    thr: AtomicU32,
    /// Visits this thread has spent interpreting this block while its compile
    /// was in flight (see the dispatch path's **no-stall rule**,
    /// [`JitCpu::step_one`](super::pipeline)).
    ///
    /// This is the liveness bound, and it is deliberately *work*, not elapsed
    /// time. An earlier version bounded the skip by the job's age and it was
    /// wrong for the exact case the rule exists for: at session init the
    /// runtime queues one speculative compile per planted guest stub (124 of
    /// them on `crt_hello`), so by the time the guest reaches stub #100 its
    /// job is 40 ms old — an age bound reads that as "the job is lost" when it
    /// is only *queued behind 99 peers*. Counting interpreted visits measures
    /// the thing we actually want to cap: how much work we are willing to do
    /// before insisting the pool answer.
    ///
    /// Every resolution of a queued job replaces or removes the entry
    /// (`bg_install_ready` → `Ready`, `bg_install_never` → `Never`,
    /// `bg_install_drop` → *absent*), so a healthy pool resolves long before
    /// the cap. The cap only fires for a job the pool lost — a worker that
    /// panicked mid-compile while its peers kept `bg_alive` true — and then
    /// the wait path's timeout inline-compiles the block, resolving the entry.
    skips: AtomicU32,
}

impl BgWaitCell {
    pub(in crate::jit) fn new(thr: u32) -> Arc<Self> {
        let (tx, rx) = mpsc::channel();
        Arc::new(Self {
            tx: Mutex::new(Some(tx)),
            rx: Mutex::new(Some(rx)),
            thr: AtomicU32::new(thr),
            skips: AtomicU32::new(0),
        })
    }

    /// Record one visit interpreted instead of waiting; `true` when the skip
    /// budget is spent and the caller should take the bounded wait instead.
    pub(in crate::jit) fn note_skip(&self) -> bool {
        self.skips.fetch_add(1, Ordering::Relaxed) >= NO_STALL_SKIP_CAP
    }

    /// Fire the one-shot completion token (worker install/fail/drop paths).
    ///
    /// Idempotent: a second call finds the sender taken and does nothing.
    /// `pub(super)` so JIT-module tests can fire tokens directly.
    pub(in crate::jit) fn notify_all(&self) {
        if let Some(tx) = lock_unpoisoned(&self.tx).take() {
            // A missing waiter is fine — the token buffers until recv.
            let _ = tx.send(());
        }
    }

    /// Block until the token fires or `timeout` elapses.
    ///
    /// Returns `true` when woken by the token; `false` when the budget ran
    /// out or another waiter already consumed the receiver (callers must
    /// re-check the cache state either way).
    pub(in crate::jit) fn wait_timeout(&self, timeout: Duration) -> bool {
        let Some(rx) = lock_unpoisoned(&self.rx).take() else {
            return false;
        };
        rx.recv_timeout(timeout).is_ok()
    }

    /// Threshold that governed this promotion (cooldown doubling base).
    pub(in crate::jit) fn threshold(&self) -> u32 {
        self.thr.load(Ordering::Relaxed)
    }
}

/// Result of handing a block to the background worker.
pub(in crate::jit) enum BgEnqueueOutcome {
    /// Entry transitioned to `Queued`; the caller may wait on this cell
    /// for the worker's Ready entry.
    Queued(Arc<BgWaitCell>),
    /// Already `Ready` in the cache (worker beat us); caller re-reads.
    Ready,
    /// Worker unavailable / queue full / block not compilable: caller falls
    /// back to inline compilation (or iced for NotPure).
    ///
    /// Invariant: this is the ONLY outcome that permits inline compilation
    /// while a worker might still be alive. A dedup hit (another thread
    /// already queued this exact rip) returns `Queued`-dedup as
    /// [`BgEnqueueOutcome::Unavailable`] only when the worker is gone;
    /// callers re-check [`JitShared::entry_queued`] before inlining so a
    /// live worker's in-flight block is never compiled twice.
    Unavailable,
}

/// Intermediate states observed while waiting on a background compile.
pub(in crate::jit) enum BgWaitState {
    Ready(CompiledBlock),
    Never,
}

/// One queued background-compile job.
///
/// `inv_gen` is the generation snapshot taken on the producing guest thread
/// BEFORE the job's bytes were decoded (see [`JitShared::bg_pool`]).
pub(in crate::jit) struct BgJob {
    /// Guest entry VA of the block.
    pub(in crate::jit) rip: u64,
    /// Decoded block classification, baked at enqueue time.
    pub(super) kind: BlockKind,
    /// Bake-before-decode generation snapshot. Guards depend on it: baking
    /// an older-or-equal generation guarantees a guard mismatch whenever the
    /// baked bytes went stale.
    pub(super) inv_gen: u64,
}

/// Mutex-protected work state for the background worker pool: two FIFO lanes
/// plus the pool shutdown flag.
///
/// **Ordering semantics (chosen):** [`Self::pop_job`] drains the urgent lane
/// FIFO first and only falls to the normal lane when no urgent job exists.
/// An URGENT job is therefore *started* before every NORMAL job that was
/// already queued at its enqueue time — and before every job enqueued after
/// it in either lane. This is a pop-order guarantee, not a global completion
/// order: with K workers, compiles run concurrently and completions
/// interleave across workers. It is also not fairness for the normal lane —
/// a sustained stream of urgents may starve normals; producers hitting the
/// [`BG_QUEUE_CAP`] depth bound fall back to inline compilation, which caps
/// how long any backlog can grow.
pub(in crate::jit) struct BgQueue {
    /// Jobs whose producer blocks (or is about to block within one
    /// interpreted iteration) on this exact compile.
    urgent: VecDeque<BgJob>,
    /// Speculative prefetches nobody waits on directly.
    normal: VecDeque<BgJob>,
    /// Set by [`JitShared`]'s `Drop` under this mutex: parked workers wake,
    /// observe it, and exit. Producers can never race it — enqueueing
    /// requires a strong `Arc<JitShared>`, which defers the drop.
    pub(super) shutdown: bool,
}

impl BgQueue {
    /// Pop discipline for workers: urgent lane first, then normal lane;
    /// each lane FIFO. See the type-level ordering contract.
    pub(in crate::jit) fn pop_job(&mut self) -> Option<BgJob> {
        self.urgent.pop_front().or_else(|| self.normal.pop_front())
    }

    /// Append one job to its lane; `false` when the pool is shutting down or
    /// the combined depth already sits at [`BG_QUEUE_CAP`] (the caller then
    /// falls back to inline compilation).
    fn push(&mut self, job: BgJob, urgent: bool) -> bool {
        if self.shutdown || self.total_len() >= BG_QUEUE_CAP {
            return false;
        }
        if urgent {
            self.urgent.push_back(job);
        } else {
            self.normal.push_back(job);
        }
        true
    }

    /// Total queued jobs across both lanes (backpressure metric).
    fn total_len(&self) -> usize {
        self.urgent.len().saturating_add(self.normal.len())
    }
}

/// Shared worker-pool handle: the guarded queue plus its wakeup condvar.
///
/// Owned jointly by [`JitShared`] (which flags shutdown on drop) and each
/// worker thread (which captures an `Arc` clone). Deliberately OUTSIDE
/// [`JitShared`]: a worker must be able to park on the condvar while holding
/// only a `Weak<JitShared>` — parking would deadlock teardown if the condvar
/// lived inside `JitShared`, since keeping it alive would keep the strong
/// count nonzero forever.
pub(in crate::jit) struct BgPool {
    /// Guarded queue state. Exposed `pub(super)` so JIT-module tests can lock
    /// it and exercise the real pop discipline directly.
    pub(in crate::jit) q: Mutex<BgQueue>,
    pub(super) work_available: Condvar,
}

impl BgPool {
    pub(in crate::jit) fn new() -> Self {
        Self {
            q: Mutex::new(BgQueue {
                urgent: VecDeque::new(),
                normal: VecDeque::new(),
                shutdown: false,
            }),
            work_available: Condvar::new(),
        }
    }

    /// Enqueue one job and wake one worker; `false` when rejected (full /
    /// shutting down). The queue mutex is held only here — never during
    /// compilation — so producers never wait behind worker installs.
    pub(in crate::jit) fn push(
        &self,
        rip: u64,
        kind: BlockKind,
        inv_gen: u64,
        urgent: bool,
    ) -> bool {
        let job = BgJob { rip, kind, inv_gen };
        let accepted = {
            let mut q = lock_unpoisoned(&self.q);
            q.push(job, urgent)
        };
        if accepted {
            // One new job → wake exactly one parked worker. Workers batch-
            // drain, so a burst of pushes still costs few wakeups overall.
            self.work_available.notify_one();
        }
        accepted
    }
}

impl JitShared {
    /// Clone of the live pool handle (`None` before spawn / after a failed
    /// spawn). Callers hold their own `Arc<JitShared>` while using it, so the
    /// pool cannot be torn down mid-push.
    pub(in crate::jit) fn bg_pool_arc(&self) -> Option<Arc<BgPool>> {
        lock_unpoisoned(&self.bg_pool).clone()
    }

    /// Spawn the background compiler worker pool exactly once.
    ///
    /// K workers ([`JitConfig::jit_workers`], `WIE_JIT_WORKERS`) share one
    /// [`BgPool`]. Each thread is detached (no stored join handle): it holds
    /// a `Weak` to this shared state and exits when this state drops — the
    /// `Drop` impl flags shutdown and wakes every parked worker. This avoids
    /// a self-join if a worker happens to hold the final strong reference
    /// while a job runs.
    ///
    /// `bg_alive` reflects "any worker alive": set once ≥ 1 worker spawned;
    /// the last exiting worker clears it. Partial spawn failure (resource
    /// limits) keeps the successfully spawned subset; total failure reverts
    /// the spawn latch so callers fall back to inline compilation and a later
    /// call can retry.
    pub(crate) fn ensure_bg_worker(self: &Arc<Self>) {
        if self.bg_spawned.swap(true, Ordering::AcqRel) {
            return;
        }
        let k = JitConfig::get().jit_workers();
        let pool = Arc::new(BgPool::new());
        *lock_unpoisoned(&self.bg_pool) = Some(Arc::clone(&pool));
        // Live-worker countdown: the last exiting worker clears `bg_alive`
        // so guests stop waiting on a dead pool and inline-compile instead.
        let remaining = Arc::new(AtomicUsize::new(k));
        let alive = Arc::clone(&self.bg_alive);
        let mut spawned = 0_usize;
        for i in 0..k {
            let weak = Arc::downgrade(self);
            let pool = Arc::clone(&pool);
            let remaining = Arc::clone(&remaining);
            let alive = Arc::clone(&alive);
            let name = format!("wie-jit-bg-{i}");
            let spawned_ok = std::thread::Builder::new()
                .name(name)
                .spawn(move || {
                    Self::bg_worker_main(&weak, &pool);
                    if remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
                        alive.store(false, Ordering::Release);
                    }
                })
                .is_ok();
            if spawned_ok {
                if spawned == 0 {
                    // First live worker: open the gate NOW so concurrent
                    // producers queue instead of inline-compiling while the
                    // rest of the pool warms up.
                    self.bg_alive.store(true, Ordering::Release);
                }
                spawned = spawned.saturating_add(1);
            } else {
                break;
            }
        }
        if spawned > 0 {
            // The pool is up (workers can only exit after this state drops,
            // which requires the shared state gone — impossible while we
            // hold `self`). Guests may enqueue immediately.
            self.bg_workers_spawned.store(spawned, Ordering::Relaxed);
            // Compensate the live-worker countdown for workers that failed
            // to spawn so it reaches zero exactly when the real workers do
            // (otherwise a partially spawned pool could never clear
            // `bg_alive`).
            let never_spawned = k - spawned;
            if never_spawned > 0 {
                remaining.fetch_sub(never_spawned, Ordering::AcqRel);
            }
        } else {
            // Spawn failed entirely (resource limits): revert so callers fall
            // back to inline compilation and a later call can retry.
            self.bg_spawned.store(false, Ordering::Release);
            lock_unpoisoned(&self.bg_pool).take();
        }
    }

    /// Worker main loop: pick jobs urgent-first, compile, install Ready
    /// entries, fire completion tokens. Exits when this shared state drops
    /// (its `Drop` sets the shutdown flag under the queue mutex and wakes
    /// every parked worker).
    ///
    /// Batch-drain: after each blocking wait, the loop pulls EVERY item
    /// already queued before sleeping again, so a promotion burst costs one
    /// wakeup instead of one wakeup per block (semantics preserved from the
    /// single-worker channel design).
    ///
    /// Lock discipline: the queue mutex is held ONLY to select jobs — never
    /// during compilation — so no path holds it across an install and
    /// workers cannot deadlock against producers or each other.
    fn bg_worker_main(shared: &Weak<Self>, pool: &BgPool) {
        let mut guard = lock_unpoisoned(&pool.q);
        loop {
            // Block until a job arrives or the pool shuts down. The flag is
            // read under the same mutex `JitShared::drop` writes it under,
            // so there is no lost-wakeup window between check and park.
            let first = loop {
                if let Some(job) = guard.pop_job() {
                    break job;
                }
                if guard.shutdown {
                    return;
                }
                guard = pool.work_available.wait(guard).unwrap();
            };
            drop(guard);
            // One upgrade per batch: holding a strong ref for the whole
            // batch guarantees teardown (drop → shutdown flag) cannot land
            // mid-drain. An upgrade failure here means producers and waiters
            // are already gone (both need strong refs), so dropping the job
            // loses nothing observable.
            let Some(live) = shared.upgrade() else {
                return;
            };
            live.bg_process_one(first);
            // Batch-drain: pull every currently-queued item before blocking
            // again so a promotion burst costs one wakeup, not one per block.
            guard = loop {
                let mut g = lock_unpoisoned(&pool.q);
                match g.pop_job() {
                    Some(job) => {
                        drop(g);
                        live.bg_process_one(job);
                    }
                    None => break g, // queue dry; keep the lock for phase 1
                }
            };
        }
    }

    /// Compile + install one queued job (shared by the blocking and
    /// batch-drain paths). Decrements [`Self::bg_queue_depth`] exactly once.
    /// `inv_gen` is the generation snapshot taken before the job's bytes were
    /// decoded (see [`Self::bg_pool`]).
    pub(super) fn bg_process_one(&self, job: BgJob) {
        self.bg_queue_depth.fetch_sub(1, Ordering::Relaxed);
        let BgJob { rip, kind, inv_gen } = job;
        let mem_gen_before = self.mem_gen.load(Ordering::Acquire);
        // Arc clone: refcount bump only (table is built once per engine).
        let fast_api = lock_unpoisoned(&self.bg_fast_api).clone();
        let start = Instant::now();
        let compiled = self.compile_from_kind_shared(fast_api.as_ref(), rip, kind, inv_gen);
        let us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
        let insns = compiled.as_ref().map_or(0, |c| u64::from(c.insn_count));
        self.bg_compile.record(insns, us);
        // If guest memory was remapped (map/protect/free) or a code page
        // write is pending while we compiled, the cached bytes may be
        // stale — drop the result and let the guest re-request.
        let stale = self.mem_gen.load(Ordering::Acquire) != mem_gen_before
            || compiled.as_ref().is_some_and(|c| {
                let len = usize::try_from(c.guest_end.saturating_sub(c.guest_start)).unwrap_or(0);
                self.pending_code_write_overlaps(c.guest_start, len)
            });
        if stale {
            self.bg_install_drop(rip);
        } else {
            match compiled {
                Some(c) => self.bg_install_ready(rip, c),
                None => self.bg_install_never(rip),
            }
        }
    }

    /// Worker-side install of a successfully compiled block: cache + chaining +
    /// SMC bookkeeping + epoch bump + waiter notification.
    fn bg_install_ready(&self, rip: u64, compiled: CompiledBlock) {
        let notify = {
            let cache = self.cache.pin();
            let old = cache.remove(&rip).cloned();
            let notify = match &old {
                Some(CacheEntry::Queued(n)) => Some(Arc::clone(n)),
                _ => None, // resolved elsewhere (guest inline fallback): skip
            };
            if let Some(CacheEntry::Ready(old)) = old {
                self.chain_ids.pin().remove(&rip);
                self.code_pages_remove_range(old.guest_start, old.guest_end);
            }
            if JitConfig::get().chain_enabled()
                && let Some(fid) = compiled.func_id
            {
                self.chain_ids.pin().insert(
                    rip,
                    ChainTarget {
                        func_id: fid,
                        tier: compiled.tier,
                    },
                );
            }
            self.code_pages_add_range(compiled.guest_start, compiled.guest_end);
            cache.insert(rip, CacheEntry::Ready(compiled));
            notify
        };
        // Record the install for delta-resync BEFORE bumping the epoch: a
        // thread that observes the new epoch is guaranteed to find the VA in
        // its drain (install-order lock discipline).
        lock_unpoisoned(&self.recent_installs).push(rip);
        self.persist_record_ready(&compiled);
        self.cache_epoch.fetch_add(1, Ordering::Relaxed);
        self.chain_epoch_bumps.fetch_add(1, Ordering::Relaxed);
        self.bg_compiles.fetch_add(1, Ordering::Relaxed);
        if let Some(n) = notify {
            n.notify_all();
        }
    }

    /// Worker-side resolution when the block failed to compile: mark Never and
    /// wake waiters (they fall through to iced, no inline re-attempt needed).
    fn bg_install_never(&self, rip: u64) {
        let notify = {
            let cache = self.cache.pin();
            match cache.remove(&rip).cloned() {
                Some(CacheEntry::Queued(n)) => {
                    cache.insert(rip, CacheEntry::Never);
                    // Negative ledger entry: warm boots probe as KnownNever.
                    self.persist_record_never(rip);
                    Some(n)
                }
                _ => None,
            }
        };
        if let Some(n) = notify {
            n.notify_all();
        }
    }

    /// Worker-side resolution when the result was stale (guest memory changed
    /// while compiling): drop the Queued entry entirely so the guest re-decodes
    /// fresh, and wake waiters so they fall back immediately instead of burning
    /// their full wait budget.
    fn bg_install_drop(&self, rip: u64) {
        let notify = {
            let cache = self.cache.pin();
            match cache.remove(&rip).cloned() {
                Some(CacheEntry::Queued(n)) => Some(n),
                _ => None,
            }
        };
        if let Some(n) = notify {
            n.notify_all();
        }
    }
}
