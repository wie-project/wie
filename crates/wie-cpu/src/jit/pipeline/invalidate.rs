//! Code-cache invalidation and the SMC (self-modifying code) bookkeeping that
//! feeds it.
//!
//! Split out of `pipeline.rs` (file-size policy, ADR-002). Everything here is
//! called from the dispatch path when guest code bytes change: a full flush, a
//! write that lands in a code page, or the `FlushInstructionCache` cases.

use super::super::config::JitConfig;
use super::super::gen_tlb::GenTlb;
use super::super::lower::{
    self, MemPin, PIN_SLOTS, STICKY_WAYS, TLB_EMPTY, chain_table_clear, chain_table_insert,
    refill_clear,
};
use super::super::{CacheEntry, JitCpu};
use super::ranges_overlap;
use crate::lock::{lock_unpoisoned, read_unpoisoned};
use crate::mem::{self, PAGE_SIZE, PAGE_SIZE_USIZE};
use std::sync::atomic::Ordering;

impl JitCpu {
    /// Drop every Ready block from the shared cache (full-flush paths).
    ///
    /// Repairs only the shared tables plus THIS thread's view; every other
    /// guest thread's chain table may still map the dropped VAs to stale fn
    /// pointers. Bumps [`JitShared::invalidate_gen`] so those threads force a
    /// full chain-table rebuild on their next dispatch. Covers all callers:
    /// `configure_fast_path`, `install_runtime_hooks`, the
    /// `FlushInstructionCache` size==0 flush, and the
    /// `drain_pending_code_writes` overflow flush.
    ///
    /// Guest-triggered full flushes also purge the persistent disk ledger
    /// (full rewrite at next flush): guest-written code means cached facts
    /// about those bytes are stale by definition.
    pub(in crate::jit) fn clear_compiled(&mut self) {
        self.clear_compiled_inner(true);
    }

    /// Same as [`Self::clear_compiled`] but preserves the persistent ledger:
    /// used for init-time clears that run BEFORE any guest execution
    /// (`configure_fast_path`, `install_runtime_hooks`). Every ledger
    /// consumption is hash-validated against current guest bytes, so loaded
    /// facts cannot go stale unnoticed.
    pub(in crate::jit) fn clear_compiled_keep_ledger(&mut self) {
        self.clear_compiled_inner(false);
    }

    fn clear_compiled_inner(&mut self, purge_ledger: bool) {
        self.shared.cache.pin().clear();
        self.shared.chain_ids.pin().clear();
        lock_unpoisoned(&self.shared.code_pages).clear();
        if purge_ledger {
            self.shared.persist_clear(true);
        }
        // Release: pairs with the dispatcher's Acquire load (see below).
        self.shared.invalidate_gen.fetch_add(1, Ordering::Release);
    }

    pub(in crate::jit) fn invalidate_code_range(&mut self, addr: u64, len: usize) {
        {
            let cache = self.shared.cache.pin();
            if cache.is_empty() || len == 0 {
                return;
            }
        }
        if !self.code_pages_overlap(addr, len) {
            return;
        }
        let write_end = addr.saturating_add(u64::try_from(len).unwrap_or(u64::MAX));
        let to_drop: Vec<u64> = {
            let cache = self.shared.cache.pin();
            cache
                .iter()
                .filter_map(|(va, entry)| match entry {
                    CacheEntry::Ready(c)
                        if ranges_overlap(c.guest_start, c.guest_end, addr, write_end) =>
                    {
                        Some(*va)
                    }
                    _ => None,
                })
                .collect()
        };
        if to_drop.is_empty() {
            return;
        }
        for va in &to_drop {
            let cache = self.shared.cache.pin();
            if let Some(CacheEntry::Ready(c)) = cache.remove(va).cloned() {
                drop(cache);
                self.shared
                    .code_pages_remove_range(c.guest_start, c.guest_end);
            }
            self.shared.chain_ids.pin().remove(va);
        }
        // Shared drop signal: other threads' chain tables still map these VAs
        // to the removed fn pointers and would chain into stale code forever —
        // this method repairs only the invalidating thread's own state.
        // Release: pairs with the dispatcher's Acquire load — a thread that
        // observes this bump must also observe every drop made before it.
        self.shared.invalidate_gen.fetch_add(1, Ordering::Release);
        // Persistent-ledger tombstones for the invalidated byte range (drops
        // in-memory entries + marks the file for rewrite).
        self.shared.persist_invalidate_range(addr, write_end);
        self.stats.exec.code_invs = self.stats.exec.code_invs.saturating_add(1);
        self.invalidate_chain_and_shadow();
        if JitConfig::get().chain_enabled() {
            let cache = self.shared.cache.pin();
            for (va, entry) in cache.iter() {
                if let CacheEntry::Ready(c) = entry {
                    let fn_ptr = c.func as usize as u64;
                    chain_table_insert(self.thread.chain_slots.as_mut(), *va, fn_ptr);
                }
            }
        }
    }

    #[inline]
    pub(in crate::jit) fn code_pages_overlap(&self, addr: u64, len: usize) -> bool {
        self.shared.code_pages_overlap(addr, len)
    }

    pub(in crate::jit) fn drain_pending_code_writes(&mut self) {
        // Fast path: nothing has been queued since this engine's last drain, so
        // there is neither a page to invalidate nor an overflow to honour. One
        // relaxed load replaces a mutex acquisition on every dispatch entry.
        let pending_gen = self.shared.pending_code_gen.load(Ordering::Relaxed);
        if pending_gen == self.thread.drained_pending_gen {
            return;
        }
        self.thread.drained_pending_gen = pending_gen;
        let overflow = self
            .shared
            .pending_code_overflow
            .swap(false, Ordering::Relaxed);
        let pages = std::mem::take(&mut *lock_unpoisoned(&self.shared.pending_code_writes));
        if overflow {
            if !self.shared.cache.pin().is_empty() {
                self.clear_compiled();
                self.invalidate_chain_and_shadow();
                self.stats.exec.code_invs = self.stats.exec.code_invs.saturating_add(1);
            }
            return;
        }
        for page in pages {
            self.invalidate_code_range(page << 12, PAGE_SIZE_USIZE);
        }
    }

    const PENDING_WRITE_PAGE_CAP: usize = 256;

    pub(in crate::jit) fn note_code_write(&self, address: u64, len: usize) {
        if len == 0 || self.shared.pending_code_overflow.load(Ordering::Relaxed) {
            return;
        }
        // Published before the set is touched: a drainer that observes this
        // generation must also observe the push that follows it, and one that
        // observes the push always observes a generation it has not drained.
        self.shared.pending_code_gen.fetch_add(1, Ordering::Relaxed);
        let len_u = u64::try_from(len).unwrap_or(u64::MAX);
        let end = address.saturating_add(len_u);
        if end <= address && len > 0 {
            self.shared
                .pending_code_overflow
                .store(true, Ordering::Relaxed);
            lock_unpoisoned(&self.shared.pending_code_writes).clear();
            return;
        }
        let mut guard = lock_unpoisoned(&self.shared.pending_code_writes);
        let mut page = address >> 12;
        let last = end.saturating_sub(1) >> 12;
        while page <= last {
            if guard.len() >= Self::PENDING_WRITE_PAGE_CAP {
                self.shared
                    .pending_code_overflow
                    .store(true, Ordering::Relaxed);
                guard.clear();
                return;
            }
            if guard.last().copied() != Some(page) {
                guard.push(page);
            }
            page = page.saturating_add(1);
        }
    }

    pub(in crate::jit) fn code_inv_span_for_free(
        &self,
        addr: u64,
        size: usize,
        free_type: u32,
    ) -> Option<(u64, usize)> {
        if (free_type & mem::MEM_RELEASE) != 0 {
            return read_unpoisoned(&self.shared.mem).allocation_span_at_base(addr);
        }
        if (free_type & mem::MEM_DECOMMIT) != 0 {
            if size == 0 {
                return None;
            }
            let page_base = addr & !(PAGE_SIZE - 1);
            let end = addr.saturating_add(u64::try_from(size).unwrap_or(u64::MAX));
            let page_end = end
                .saturating_add(PAGE_SIZE - 1)
                .wrapping_div(PAGE_SIZE)
                .saturating_mul(PAGE_SIZE);
            let n = usize::try_from(page_end.saturating_sub(page_base)).unwrap_or(0);
            if n == 0 {
                return None;
            }
            return Some((page_base, n));
        }
        None
    }

    #[cfg(test)]
    #[must_use]
    pub(in crate::jit) fn has_ready_at(&self, rip: u64) -> bool {
        matches!(
            self.shared.cache.pin().get(&rip),
            Some(CacheEntry::Ready(_))
        )
    }

    pub(in crate::jit) fn invalidate_tlb(&mut self) {
        // The TLB/pins/sticky ways live in the engine's persistent frame.
        let ctx = &mut self.thread.ctx;
        ctx.tlb = GenTlb::new();
        ctx.tlb_hot_page = TLB_EMPTY;
        ctx.tlb_hot_ptr = std::ptr::null_mut();
        ctx.tlb_hot_prot = 0;
        ctx.tlb_hot_gen = 0;
        ctx.sticky_page = [TLB_EMPTY; STICKY_WAYS];
        ctx.sticky_ptr = [std::ptr::null_mut(); STICKY_WAYS];
        ctx.sticky_prot = [0; STICKY_WAYS];
        ctx.sticky_gen = [0; STICKY_WAYS];
        ctx.sticky_rr = 0;
        ctx.pins = [MemPin::EMPTY; PIN_SLOTS];
        // The inline fast path is a frame-side cache of the same translations;
        // a thread switch (or a protect/free that routed here) must not leave a
        // page resolvable through the refill table that the TLB no longer has.
        refill_clear(ctx);
        self.thread.pins_gen = u64::MAX;
    }

    pub(in crate::jit) fn invalidate_chain_and_shadow(&mut self) {
        chain_table_clear(self.thread.chain_slots.as_mut());
        let ctx = &mut self.thread.ctx;
        ctx.edge_ic_va = [0; lower::EDGE_IC_SLOTS];
        ctx.edge_ic_fn = [0; lower::EDGE_IC_SLOTS];
        ctx.edge_ic_rr = 0;
        // The table is empty now; force a full re-sync from the cache on the
        // next dispatch (picks up worker-installed Ready blocks too).
        self.chain_sync_epoch = u64::MAX;
    }
}
