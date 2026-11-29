//! Loop-region formation from the dispatch path (`WIE_JIT_REGION=1`).
//!
//! Split out of `pipeline.rs` (file-size policy, ADR-002). A hot RIP that is a
//! loop header is compiled as one native function instead of one block; the
//! per-block path stays the fallback, so everything here is additive.

use super::super::block::{self, BlockKind, pure_is_self_loop};
use super::super::config::JitConfig;
use super::super::lower::{self, CompiledBlock, chain_table_insert};
use super::super::{CacheEntry, JitCpu};
use crate::lock::{lock_unpoisoned, read_unpoisoned};
use std::time::Instant;

/// Failed region-formation attempts allowed per invalidation epoch on one
/// thread (`WIE_JIT_REGION=1`).
///
/// Formation is not free: it decodes up to `RegionLimits::max_explore_blocks`
/// (512) blocks to prove the loop has no other entry, and measured 42 µs
/// (a debug build, on DOOM Retro's hot loop). Almost every backward branch in a
/// real guest is a loop *we cannot fold* — a call in the body, a string op, an
/// irreducible shape — so the attempts that find nothing are the ones that need
/// a bound, while the attempts that find a region are the ones worth paying for
/// and stay uncapped. 128 misses is ~5 ms of formation on this host per epoch,
/// once, and a candidate past the cap keeps the per-block path it would have
/// had anyway: a missed fold, never a wrong one.
const REGION_PROBE_MISSES_PER_EPOCH: u32 = 128;

impl JitCpu {
    /// Attempt loop-region compilation for `rip` (`WIE_JIT_REGION=1`).
    ///
    /// Returns `None` — leaving every counter untouched — when the knob is off,
    /// when `rip` is not a loop header, when the region is refused at formation,
    /// or when an instruction in it is refused at lower time. That last case is
    /// the reason this is a `None` and not a `Result`: a refusal here is routine
    /// and its only effect is that the per-block path compiles the same RIP, so
    /// it must not change what the *caller* does with the RIP.
    ///
    /// # The tier a region compiles at
    ///
    /// The same one the per-block path would pick for this RIP,
    /// [`JitShared::decide_tier`]: `Speed` for a block that is a **self-loop**
    /// (when `WIE_JIT_TIER` is armed and the run's budget allows), `Base`
    /// otherwise. `self_loop` is the caller's answer for `rip`, because the
    /// caller has the decoded block.
    ///
    /// Deciding it here rather than defaulting to `Base` is what makes folding a
    /// self-loop safe rather than a gamble: `earns_tier` gives a self-loop the
    /// whole tier-up budget because `micro-exes/long_loop` repays it 1.37x, so a
    /// region that replaced such a block at `Base` would be trading a measured
    /// `speed` compile for an unmeasured `none` one. A region on a *multi-block*
    /// loop is not a self-loop, gets `Base`, and charges nothing.
    ///
    /// This costs no extra budget in the common case: `decide_tier` is memoised
    /// per guest VA, and the RIP being folded has usually been decided already by
    /// the block compile that made it hot. When it has not (a header folded before
    /// anything compiled it), the decision is the one that block would have taken
    /// — one slot, for one function that replaces it.
    ///
    /// # Locks
    ///
    /// Held at once: the guest-memory read guard and the engine mutex. See
    /// [`lower::try_compile_region`]'s doc for why that order cannot cycle (no
    /// path in this crate holds a `mem` guard across another lock acquisition).
    /// `decide_tier` is taken **before** either, so the tier ledger's lock never
    /// nests inside the engine mutex.
    pub(super) fn try_compile_region(
        &mut self,
        rip: u64,
        inv_gen: u64,
        self_loop: bool,
    ) -> Option<CompiledBlock> {
        if !self.shared.region_enabled_here() {
            return None;
        }
        let tier = self.shared.decide_tier(rip, self_loop);
        let start = Instant::now();
        let compiled = {
            let mem_guard = read_unpoisoned(&self.shared.mem);
            let mut eng_guard = lock_unpoisoned(&self.shared.engine);
            let chain = |va: u64| self.shared.chain_func_for(tier, va);
            eng_guard
                .as_mut()
                .and_then(|eng| eng.module_for(tier))
                .and_then(|eng| {
                    lower::try_compile_region(
                        eng,
                        &mem_guard,
                        self.thread.hooks.as_ref(),
                        rip,
                        &chain,
                        inv_gen,
                        tier,
                        self.shared.region_self_loop_here(),
                    )
                })
        };
        let compiled = compiled?;
        // Same per-thread bookkeeping `try_compile_from_kind` performs for a
        // block: a region compile is an inline compile, and its `insn_count` is
        // the whole loop, so `compile_by_insns` records the region's real size.
        let us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX);
        self.stats.compile.compiles = self.stats.compile.compiles.saturating_add(1);
        self.stats.compile.regions = self.stats.compile.regions.saturating_add(1);
        self.stats.profile.inline_compiles = self.stats.profile.inline_compiles.saturating_add(1);
        self.stats.profile.compile_us = self.stats.profile.compile_us.saturating_add(us);
        self.stats
            .profile
            .compile_by_insns
            .record(u64::from(compiled.insn_count), us);
        if JitConfig::get().chain_enabled() {
            let fn_ptr = compiled.func as usize as u64;
            chain_table_insert(self.thread.chain_slots.as_mut(), rip, fn_ptr);
            self.stats.chain.inline_inserts = self.stats.chain.inline_inserts.saturating_add(1);
        }
        Some(compiled)
    }

    /// Fold the loop that the block just compiled at `rip` is the latch of
    /// (`WIE_JIT_REGION=1`).
    ///
    /// `backward` is [`baseline::backward_targets`] of that block: its
    /// successors at or below it, each of which is by definition a loop header —
    /// including `latch` itself, which makes a block that branches to its own
    /// entry the header of a one-block loop. For every candidate this asks
    /// [`form_loop_region`] to describe the loop and compiles the answer as one
    /// native function, then installs it over whatever translation the header had.
    ///
    /// # The return value
    ///
    /// `Some` only when the fold took the **latch's own** RIP — i.e. a self-loop,
    /// where the caller is holding a translation of the same instructions the
    /// region now covers. The caller must install *that* instead of the block it
    /// just compiled: installing the block afterwards would overwrite the region on
    /// the spot, and a queued tier-up for the same RIP would overwrite it again
    /// when it landed. Folds of *other* headers change no RIP the caller holds, so
    /// they return `None` and the caller's block install is unaffected.
    ///
    /// # The gap this closes
    ///
    /// The other two region hooks (`try_compile` and `enqueue_bg`) fire on the
    /// RIP **being promoted**. That covers a hot block reached through the Hot
    /// threshold or an urgent background job — but not a loop header first
    /// touched during boot, which `baseline::try_compile_baseline` compiles and
    /// installs `Ready` on its *first* sighting. Nothing re-compiles a `Ready`
    /// entry except a self-loop's tier-up, so before this the header of every
    /// loop entered during boot stayed a per-block translation for the rest of
    /// the process — measured on DOOM Retro, whose entire hot set is in that
    /// window, which is why the knob had never had a region to measure.
    ///
    /// The latch is compiled *after* the header it closes the loop back to, so
    /// this is the first moment the pipeline can know a loop exists, and it
    /// knows it on the guest thread with the hook window formation needs.
    ///
    /// # Why overwriting a `Ready` entry is allowed here
    ///
    /// The header is usually already `Ready` (that is the whole problem), so this
    /// replaces it — the same last-writer-wins patch
    /// [`JitShared::insert_ready`] performs when a background tier-1 compile
    /// lands on a tier-0 entry. Two properties make that safe:
    ///
    /// * the superseded function stays mapped and stays *correct* (code pages are
    ///   only ever unmapped on a full flush), so another guest thread whose chain
    ///   slot still points at it runs the same guest instructions, only slower,
    ///   until its next resync;
    /// * the region's `[guest_start, guest_end)` covers the block it replaces, so
    ///   range-selective invalidation still drops the region for any write to
    ///   either block's bytes.
    ///
    /// # Cost
    ///
    /// One call, two comparisons and one atomic load when the knob is off — the
    /// [`RegionProbe`] check runs inside. When it is on, one formation per
    /// distinct loop header per invalidation epoch, with
    /// [`REGION_PROBE_MISSES_PER_EPOCH`] bounding the attempts that find nothing.
    pub(super) fn promote_loop_headers(
        &mut self,
        latch: u64,
        backward: ([u64; 2], usize),
        inv_gen: u64,
    ) -> Option<CompiledBlock> {
        let (slots, len) = backward;
        if len == 0 || !self.shared.region_enabled_here() {
            return None;
        }
        if self.region_probe.epoch != inv_gen {
            self.region_probe.epoch = inv_gen;
            self.region_probe.tried.clear();
            self.region_probe.misses = 0;
        }
        for &header in &slots[..len] {
            if !self.region_probe.tried.insert(header) {
                continue;
            }
            if self.already_folded(header) {
                // Debug, not a counter: this is the answer to "why is this loop
                // still hopping?", and it is routine (most loops are folded once
                // and then have every other backward edge into them skipped).
                tracing::debug!(
                    header = format_args!("{header:#x}"),
                    latch = format_args!("{latch:#x}"),
                    "loop header already inside a compiled unit — not folding"
                );
                continue;
            }
            if self.region_probe.misses >= REGION_PROBE_MISSES_PER_EPOCH {
                // Loud the first time only: past here, loops keep the per-block
                // path for the rest of the epoch, which is a missed fold and never
                // a wrong one. The line exists because "why is this loop still
                // hopping?" has two very different answers — refused at formation,
                // or out of probe budget.
                tracing::debug!(
                    attempts = self.region_probe.tried.len(),
                    misses = self.region_probe.misses,
                    "region probe budget exhausted for this invalidation epoch"
                );
                return None;
            }
            // Whether the candidate is a **self-loop** decides its tier, and it has
            // to be *asked*, not assumed. `decide_tier` memoises one decision per
            // guest VA, so answering `false` for a header that is really a
            // self-loop would not merely compile this region at the base tier: it
            // would record `Base` for that VA and downgrade the **block path's**
            // `speed` compile for the rest of the run. Measured on `long_loop`
            // before this was fixed: the hot self-loop block went from `tier=Speed`
            // to `tier=Base` under `WIE_JIT_REGION=1`, which is the one thing a
            // region must never cost.
            //
            // `header == latch` is exact without a decode: a candidate equal to the
            // block being compiled means that block's own terminator branches to its
            // own entry. Otherwise the header is a different block, and its own
            // terminator is the answer.
            let self_loop = if header == latch {
                true
            } else {
                let mem = read_unpoisoned(&self.shared.mem);
                pure_is_self_loop(
                    &block::decode_pure_gpr_block(&mem, self.thread.hooks.as_ref(), header),
                    header,
                )
            };
            match self.try_compile_region(header, inv_gen, self_loop) {
                Some(compiled) => {
                    tracing::debug!(
                        header = format_args!("{header:#x}"),
                        latch = format_args!("{latch:#x}"),
                        insns = compiled.insn_count,
                        "jit loop region folded from its latch"
                    );
                    // Handed back only when the loop *is* this block, because then
                    // the caller is holding a translation of the same RIP that the
                    // region supersedes — installing the block afterwards would
                    // overwrite the region, and enqueueing a tier-up for it would
                    // overwrite it later.
                    let at_latch = (header == latch).then_some(compiled);
                    self.insert_ready(header, compiled);
                    if at_latch.is_some() {
                        return at_latch;
                    }
                }
                None => self.region_probe.misses = self.region_probe.misses.saturating_add(1),
            }
        }
        None
    }

    /// Whether `header` already sits inside a **folded region**, which makes a
    /// region entry there a second copy of guest code that is already one
    /// function.
    ///
    /// Two shapes reach this, and both are a fold worth **not** making: the loop
    /// was already folded at some block of it — by one of the other two region
    /// hooks, by this one on an earlier epoch, or by this one just now at a
    /// *different* block of the same loop (a loop with two backward branches into
    /// it has several candidate headers) — and folding it again compiles the same
    /// guest bytes twice. Both copies would be correct; the second one is dead
    /// code that cost a region compile to produce.
    ///
    /// # Why this is not just a span test
    ///
    /// "Inside some translation" is too weak: a block that **falls through** into a
    /// loop header already owns the header's bytes, because its span is every byte
    /// it decoded and the decoder walks forward until a terminator. A plain span
    /// test therefore refuses to fold almost every loop whose header follows
    /// straight-line code — measured on `cpp_dtor`, where it took the folds from 2
    /// to 1 and skipped a real loop.
    ///
    /// A per-block translation's span is *exactly* the byte length of the block at
    /// its own entry ([`compile_block`](super::lower::compile_block) sets
    /// `guest_end = start_rip + bytes_len`), so one decode of the covering unit's
    /// entry separates the two: a span wider than that block cannot be one block.
    /// The entry **at** `header` is not consulted (`va != header`) — that one is the
    /// boot block this hook exists to replace, and a re-attempt at a header already
    /// folded into a region is stopped by `tried` for the epoch, which is as long as
    /// an unchanged-code verdict is worth keeping.
    /// If the bytes no longer decode (the unit was compiled from instructions the
    /// decoder now refuses), the wider answer is taken, which costs a fold rather
    /// than risking a duplicate.
    fn already_folded(&self, header: u64) -> bool {
        let spans: Vec<(u64, u64)> = {
            let cache = self.shared.cache.pin();
            cache
                .iter()
                .filter_map(|(&va, entry)| match entry {
                    CacheEntry::Ready(c)
                        if va != header && c.guest_start <= header && header < c.guest_end =>
                    {
                        Some((c.guest_start, c.guest_end))
                    }
                    _ => None,
                })
                .collect()
        };
        if spans.is_empty() {
            return false;
        }
        let mem = read_unpoisoned(&self.shared.mem);
        spans.into_iter().any(|(start, end)| {
            let one_block =
                match block::decode_pure_gpr_block(&mem, self.thread.hooks.as_ref(), start) {
                    BlockKind::Pure { bytes_len, .. } => Some(u64::from(bytes_len)),
                    BlockKind::NotPure => None,
                };
            one_block.is_none_or(|bytes| end.saturating_sub(start) > bytes)
        })
    }
}
