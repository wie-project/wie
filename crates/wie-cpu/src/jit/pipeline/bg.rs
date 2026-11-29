//! Background-compile promotion: enqueue, bounded wait, cooldown hysteresis,
//! and the hotness thresholds that decide when a block is promoted at all.
//!
//! Split out of `pipeline.rs` (file-size policy, ADR-002). These run on the
//! promotion seam, not the dispatch loop: `pipeline::step_one` calls them when
//! an interpreted block becomes hot, and the background worker resolves the
//! other half of each wait.

use super::super::block::{BlockKind, pure_is_self_loop};
use super::super::config::{
    BG_QUEUE_CAP, COOLDOWN_THRESHOLD_CAP, JitConfig, WORK_THRESHOLD_CEILING, WORK_THRESHOLD_FLOOR,
};
use super::super::lower::CompiledBlock;
use super::super::shared::{BgEnqueueOutcome, BgWaitCell, BgWaitState};
use super::super::{CacheEntry, JitCpu};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// Park quantum for a co-waiter whose one-shot token receiver was already
/// taken by another thread (rare: two guest threads executing the same
/// not-yet-compiled block). The primary waiter wakes instantly; co-waiters
/// re-check the cache at this cadence until the budget runs out.
const BG_COWAIT_QUANTUM: Duration = Duration::from_micros(200);

/// Queue depth at or above which waiting for this entry's compile is futile:
/// the worker is several block-latencies behind, so the wait budget would
/// expire unserved. At sustained backlog nearly every full-budget stall timed
/// out (measured 65 %), so past this depth we skip straight to cooldown
/// hysteresis and keep interpreting instead of blocking the guest thread.
const BG_WAIT_SKIP_DEPTH: u64 = 4;

impl JitCpu {
    /// Hand a block to the background compiler pool.
    ///
    /// Queues the exact decoded block so a worker compiles the same bytes the
    /// guest classified. `inv_gen` must be the generation snapshot taken
    /// before those bytes were decoded (see the bake-before-decode note in
    /// [`Self::step_one`]). The cache entry transitions to `Queued` only after
    /// the queue slot is reserved (a full queue must never strand a Queued
    /// entry).
    ///
    /// Lane selection: `urgent == true` marks jobs whose producer blocks (or
    /// is about to block within one interpreted iteration) on this exact
    /// compile — both promotion sites below qualify. Speculative prefetches
    /// (`precompile_deferred_at`) pass `false`. Urgent jobs are processed
    /// before every normal job already queued (see `BgQueue`'s ordering
    /// contract).
    pub(in crate::jit) fn enqueue_bg(
        &mut self,
        rip: u64,
        kind: &BlockKind,
        inv_gen: u64,
        urgent: bool,
    ) -> BgEnqueueOutcome {
        // `WIE_JIT_REGION=1`: a hot loop header compiles as **one function for the
        // whole loop**, not one per block.
        //
        // This is the hook that makes the knob mean anything on a real guest. The
        // `Hot`-threshold branch and the eager branch both decide a promotion by
        // calling here, so without this the *dominant* promotion path (compile on
        // the background worker) would never form a region and only the inline
        // fallbacks would — measured: `long_loop` and DOOM Retro formed none.
        //
        // Three reasons it belongs here rather than inside the worker:
        //
        // * **The hook window lives on the guest thread.** Region formation decodes
        //   up to `RegionLimits::max_explore_blocks` blocks to prove the loop has no
        //   other entry, and `decode_pure_gpr_block` needs `hooks` to refuse an
        //   address the guest asked to stop at. A pool thread has no hooks, so
        //   forming a region there would compile over a host-stop address — the
        //   region would then run the hooked instruction natively and the stop would
        //   never fire.
        // * **One attempt per promotion.** `urgent` is `false` only for the
        //   speculative boot-mode prefetch, which must stay a plain block compile.
        // * **The region is the thing that costs more to compile**, so it should be
        //   attempted where the block's compile was about to happen anyway.
        //
        // `Ready` is the outcome that already means "the cache holds this entry":
        // both callers' `Ready` arms look it up and run (or defer to) it, which is
        // exactly right. The one counter whose reading shifts is `promo.hit_ready`
        // ("the worker beat us to it"), which now also counts a promotion resolved
        // on the spot — it is a diagnostic, and the knob is off by default.
        if urgent
            && let Some(compiled) =
                self.try_compile_region(rip, inv_gen, pure_is_self_loop(kind, rip))
        {
            self.insert_ready(rip, compiled);
            return BgEnqueueOutcome::Ready;
        }
        if !self.shared.bg_enabled_here() || !self.shared.engine_ready.load(Ordering::Relaxed) {
            return BgEnqueueOutcome::Unavailable;
        }
        self.shared.ensure_bg_worker();
        if !self.shared.bg_alive.load(Ordering::Relaxed) {
            return BgEnqueueOutcome::Unavailable;
        }
        if matches!(kind, BlockKind::NotPure) {
            self.mark_never(rip);
            return BgEnqueueOutcome::Unavailable;
        }
        let Some(pool) = self.shared.bg_pool_arc() else {
            return BgEnqueueOutcome::Unavailable;
        };
        if !pool.push(rip, kind.clone(), inv_gen, urgent) {
            return BgEnqueueOutcome::Unavailable;
        }
        // One in-flight item a worker has not processed yet.
        self.shared.bg_queue_depth.fetch_add(1, Ordering::Relaxed);
        // Transition the entry (only from Hot/absent; never clobber Ready/Never).
        let cache = self.shared.cache.pin();
        match cache.get(&rip) {
            None | Some(CacheEntry::Hot { .. }) => {
                let cell = BgWaitCell::new(self.thread.pending_promote_thr);
                cache.insert(rip, CacheEntry::Queued(Arc::clone(&cell)));
                self.stats.profile.bg_enqueues = self.stats.profile.bg_enqueues.saturating_add(1);
                BgEnqueueOutcome::Queued(cell)
            }
            Some(CacheEntry::Queued(_) | CacheEntry::Never) => BgEnqueueOutcome::Unavailable,
            Some(CacheEntry::Ready(_)) => BgEnqueueOutcome::Ready,
        }
    }

    /// Wait (bounded) for the background worker to resolve `rip`.
    ///
    /// The guest only reaches this when it is about to execute the entry. The
    /// wait is per-entry (the one-shot token cell from the Queued entry, not
    /// the whole queue) and time-boxed by [`JitConfig::bg_wait_timeout`].
    ///
    /// On budget exhaustion the guest thread attempts an inline compile
    /// instead of cooling down: if it succeeds the Ready block is installed
    /// and returned, otherwise the entry is marked Never. This keeps hot
    /// blocks from running interpreted for thousands of visits while the
    /// worker catches up (last-writer-wins if the worker later installs
    /// the same rip). A deep queue skips the wait entirely and takes the
    /// cooldown hysteresis path instead. Callers must not inline-compile
    /// separately while the worker is alive — the timeout path already
    /// did so.
    ///
    /// Returns the Ready block once installed (by worker or inline fallback).
    pub(in crate::jit) fn wait_bg_ready(
        &mut self,
        rip: u64,
        cell: &BgWaitCell,
    ) -> Option<CompiledBlock> {
        if !self.shared.bg_alive.load(Ordering::Relaxed) {
            return None; // worker gone: caller handles inline fallback
        }
        if self.shared.bg_queue_depth.load(Ordering::Relaxed) >= BG_WAIT_SKIP_DEPTH {
            // Boot mode: bounded inline on deep-queue (avoid thrash, no doubling).
            if self.shared.is_boot_mode() && self.shared.try_acquire_boot_inline_token() {
                self.stats.bg.inline_fallbacks = self.stats.bg.inline_fallbacks.saturating_add(1);
                if let Some(compiled) = self.try_compile(rip) {
                    self.insert_ready(rip, compiled);
                    return Some(compiled);
                }
                self.mark_never(rip);
                return None;
            }
            self.stats.promo.deferred = self.stats.promo.deferred.saturating_add(1);
            self.arm_cooldown(rip, cell.threshold());
            return None;
        }
        let budget = JitConfig::get().bg_wait_timeout();
        let start = Instant::now();
        loop {
            let state = {
                let cache = self.shared.cache.pin();
                match cache.get(&rip) {
                    Some(CacheEntry::Ready(c)) => Some(BgWaitState::Ready(*c)),
                    Some(CacheEntry::Never) => Some(BgWaitState::Never),
                    Some(CacheEntry::Queued(_)) => None,
                    // Re-decided or invalidated while we waited: no cooldown
                    // (the entry is gone / someone else owns its fate).
                    Some(CacheEntry::Hot { .. }) | None => return None,
                }
            };
            match state {
                Some(BgWaitState::Ready(c)) => {
                    self.stats.bg.waits = self.stats.bg.waits.saturating_add(1);
                    self.stats.bg.wait_us = self.stats.bg.wait_us.saturating_add(
                        u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX),
                    );
                    self.stats.profile.bg_wait_hits =
                        self.stats.profile.bg_wait_hits.saturating_add(1);
                    self.stats.promo.stalled_ok = self.stats.promo.stalled_ok.saturating_add(1);
                    return Some(c);
                }
                Some(BgWaitState::Never) => return None, // worker failed → iced
                None => {}
            }
            let elapsed = start.elapsed();
            if elapsed >= budget {
                self.stats.bg.waits = self.stats.bg.waits.saturating_add(1);
                self.stats.bg.wait_us = self
                    .stats
                    .bg
                    .wait_us
                    .saturating_add(u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX));
                self.stats.profile.bg_wait_timeouts =
                    self.stats.profile.bg_wait_timeouts.saturating_add(1);
                self.stats.promo.timed_out = self.stats.promo.timed_out.saturating_add(1);
                // Timeout while worker is alive: make progress on the guest
                // thread instead of cooling down. The queued Bg job is still
                // in flight — last-writer-wins on the cache insert.
                self.stats.bg.inline_fallbacks = self.stats.bg.inline_fallbacks.saturating_add(1);
                if let Some(compiled) = self.try_compile(rip) {
                    self.insert_ready(rip, compiled);
                    return Some(compiled);
                }
                self.mark_never(rip);
                return None;
            }
            // One-shot token wait: block in recv_timeout for the remaining
            // budget. A token racing our cache re-check buffers in the
            // channel (no lost wakeup, no 1 ms polling floor). A co-waiter
            // whose receiver was already taken gets `false` and briefly parks
            // before re-checking the cache.
            if !cell.wait_timeout(budget.saturating_sub(elapsed)) {
                std::thread::sleep(BG_COWAIT_QUANTUM);
            }
        }
    }

    /// Re-arm a timed-out background compile as cooldown hysteresis.
    ///
    /// Inserts `Hot { visits: 0, thr: doubled }` so the block keeps running
    /// interpreted and re-promotes only after the raised threshold. Only ever
    /// replaces Hot/Queued/absent entries — never Ready or Never.
    fn arm_cooldown(&mut self, rip: u64, prev_thr: u32) {
        // Boot mode uses bounded inline instead of cooldown hysteresis.
        if self.shared.is_boot_mode() && self.shared.try_acquire_boot_inline_token() {
            self.stats.bg.inline_fallbacks = self.stats.bg.inline_fallbacks.saturating_add(1);
            if let Some(compiled) = self.try_compile(rip) {
                self.insert_ready(rip, compiled);
                // Caller will handle Ready via cache re-check; for wait
                // path we return after install via wait_bg_ready inline.
                return;
            }
            self.mark_never(rip);
            return;
        }
        let thr = if self.shared.is_boot_mode() {
            1
        } else {
            next_cooldown_thr(prev_thr)
        };
        let inserted = {
            let cache = self.shared.cache.pin();
            match cache.get(&rip) {
                None | Some(CacheEntry::Hot { .. }) | Some(CacheEntry::Queued(_)) => {
                    cache.insert(rip, CacheEntry::Hot { visits: 0, thr });
                    true
                }
                _ => false,
            }
        };
        if inserted {
            tracing::debug!(
                start = format_args!("{rip:#x}"),
                prev_thr,
                thr,
                "jit bg wait timeout → cooldown"
            );
            self.stats.promo.cooled_down = self.stats.promo.cooled_down.saturating_add(1);
        }
    }

    /// Backpressure deferral: skip the enqueue entirely and raise the local
    /// promotion threshold (doubled) so the block re-promotes later instead of
    /// queueing behind a backlog guests would time out on anyway.
    pub(super) fn defer_promotion(&mut self, rip: u64, prev_thr: u32) {
        // Boot mode: bounded inline instead of doubling.
        if self.shared.is_boot_mode() && self.shared.try_acquire_boot_inline_token() {
            self.stats.bg.inline_fallbacks = self.stats.bg.inline_fallbacks.saturating_add(1);
            if let Some(compiled) = self.try_compile(rip) {
                self.insert_ready(rip, compiled);
                return;
            }
            self.mark_never(rip);
            return;
        }
        let thr = if self.shared.is_boot_mode() {
            1
        } else {
            next_cooldown_thr(prev_thr)
        };
        {
            let cache = self.shared.cache.pin();
            match cache.get(&rip) {
                None | Some(CacheEntry::Hot { .. }) => {
                    cache.insert(rip, CacheEntry::Hot { visits: 0, thr });
                }
                _ => {}
            }
        }
        self.stats.promo.deferred = self.stats.promo.deferred.saturating_add(1);
    }

    /// Whether the compile queue is deep enough that a fresh enqueue would
    /// likely stall past the guest's wait budget (one relaxed atomic load).
    pub(super) fn bg_queue_too_deep(&self) -> bool {
        self.shared.bg_queue_depth.load(Ordering::Relaxed) > BG_QUEUE_CAP as u64 / 2
    }
}

/// Select the visit threshold and eagerness for a decoded block.
///
/// Fast-UCRT blocks promote after two visits but are not eager: the shape says
/// the block ends in an inlined call, not that it will be entered again.
/// Self-loops use the dedicated loop
/// hotness — a back-edge is the cheapest possible hotness signal, because one
/// entry can run the block a million times (HotSpot draws the same distinction
/// between an invocation counter and a back-edge counter). Otherwise promotion
/// is **work-weighted**: a block of N instructions promotes after
/// `clamp(target_work / N, FLOOR, CEILING)` visits — accumulated interpreted
/// work exceeding predicted compile cost × margin — so a 9-insn block keeps
/// ≈100 visits (the historical flat behavior) while a 90-insn block needs
/// only ~10. `forced_eager` (true under `cfg(test)`) means "compile everything
/// eagerly on first sight" and bypasses the size model entirely.
///
/// Returns `(threshold, eager)`. `eager` is true when the block must compile
/// on its first visit.
#[must_use]
pub(super) fn select_hot_threshold(
    is_ucrt: bool,
    is_loop: bool,
    pure_insns: usize,
    loop_hotness: u32,
    forced_eager: bool,
    target_work: u64,
) -> (u32, bool) {
    if is_ucrt {
        // Work-gated, not eager: a block ending in a fast UCRT call is a shape,
        // not evidence of a revisit. The 2-visit threshold keeps promotion cheap
        // for blocks that do repeat while removing the compile whose native code
        // is never entered.
        //
        // **Measured, and not the answer to `crt_hello`.** This arm is worth
        // 3 eager compiles, not the bulk: with it eager, `crt_hello` reported
        // `eager=368 bg_enq=368`; with it work-gated, `eager=365 bg_enq=365`
        // and `iced_fb=446` unchanged, i.e. the 365 came from somewhere else.
        // The other two `eager_compiles` sites cannot account for them either:
        // the region fold needs `WIE_JIT_REGION` (`promote_loop_headers` returns
        // `None` first), and the self-loop baseline branch needs one visit per
        // decision, while the same run reports `block_entries=5`. So the counter
        // is not tracking the policy's notion of an eager compile; see the note
        // on `eager_compiles` in the RUNBOOK before reading that number as a
        // count of first-sight compiles.
        (2, false)
    } else if is_loop {
        (loop_hotness, loop_hotness == 0)
    } else if forced_eager {
        // Unit-suite / forced-eager regime: byte-for-byte deterministic.
        (0, true)
    } else {
        (work_weighted_threshold(pure_insns, target_work), false)
    }
}

/// Size-aware visit threshold: `clamp(TARGET_WORK / max(insns, 1), FLOOR,
/// CEILING)` ([`WORK_THRESHOLD_FLOOR`] / [`WORK_THRESHOLD_CEILING`]).
#[must_use]
pub(super) fn work_weighted_threshold(insns: usize, target_work: u64) -> u32 {
    let n = insns.max(1) as u64;
    let raw = target_work / n;
    // Clamp in u64 space, then narrow: the ceiling keeps the cast total.
    raw.clamp(
        u64::from(WORK_THRESHOLD_FLOOR),
        u64::from(WORK_THRESHOLD_CEILING),
    ) as u32
}

/// Cooldown hysteresis: each wait timeout doubles the block's threshold,
/// capped at [`COOLDOWN_THRESHOLD_CAP`] so a pathological block cannot defer
/// its promotion forever. A zero base (unit-suite regime) stays zero, which
/// makes the very next visit re-promote immediately.
#[must_use]
pub(super) fn next_cooldown_thr(prev_thr: u32) -> u32 {
    prev_thr.saturating_mul(2).min(COOLDOWN_THRESHOLD_CAP)
}
