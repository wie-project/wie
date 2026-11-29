//! The persisted machine-code cache and the block-ledger links behind
//! `WIE_JIT_CACHE`.
//!
//! Split out of `shared/mod.rs` (file-size policy, ADR-002). A *restored* block is
//! strictly better than a merely known-good one, which is why the restore path
//! (machine code) is consulted before the metadata ledger.

use super::super::cache_persist::LedgerProbe;
use super::super::engine::{
    CodeCache, CodeRestoreOutcome, PersistedCode, SilentReason, classify_capture_relocs,
};
use super::super::lower::{self, CompiledBlock};
use super::JitShared;
use crate::lock::{lock_unpoisoned, read_unpoisoned};
use crate::mem::GuestMemory;
use std::sync::Arc;
use std::sync::atomic::Ordering;

impl JitShared {
    /// Warm-boot prewarm probe: get a usable block for `va`, and report its
    /// instruction count if one now exists.
    ///
    /// Consults the machine-code cache first and falls back to the metadata
    /// ledger, because a *restored* block is strictly better than a merely
    /// known-good one — the first is already-compiled code, the second only
    /// skips the hotness warm-up and still pays the compile.
    ///
    /// **This may install a block as a side effect** (that is the restore half),
    /// so the name says which cache it reaches for. The split out of
    /// [`Self::restore_from_code_cache`] was originally forced by write scope —
    /// the only call site lives in `pipeline/mod.rs` — and completing the rename once
    /// that file was in scope is what this name is for.
    pub(in crate::jit) fn restore_or_probe(
        &self,
        mem: &GuestMemory,
        va: u64,
    ) -> Option<LedgerProbe> {
        if let Some(restored) = self.restore_from_code_cache(mem, va) {
            return Some(LedgerProbe {
                insn_count: restored.insn_count,
                // Restored code is already installed under `va`, so the caller
                // needs no compile at all — and `restored: true` is what stops
                // it from issuing one (see `LedgerProbe::wants_eager`). Before
                // that flag existed, every restore was followed by a *duplicate
                // full compile of the block it had just installed*.
                entries: 0,
                restored: true,
            });
        }
        self.persist.probe(mem, va)
    }

    /// Replay persisted machine code for `va`, installing it as a Ready block on
    /// success.
    ///
    /// Installs the block it replays, so the caller's next dispatch finds a
    /// `Ready` entry instead of compiling. Returns the installed block.
    ///
    /// Lock order: guest memory → engine, which is the order the compile path
    /// already uses (`compile_from_kind_shared` releases its `mem.read()` before
    /// taking `engine`). The caller holds `mem.read()` for the duration of this
    /// call, so taking the engine lock here is consistent with — not inverted
    /// from — that order. Nothing takes the engine lock and then guest memory.
    fn restore_from_code_cache(&self, mem: &GuestMemory, va: u64) -> Option<CompiledBlock> {
        if !self.code_cache().enabled() {
            return None;
        }
        // The live generation is stamped onto the restored block (not compared
        // against the blob's): the emitted guard reads it from the frame's
        // `JitCtx`, so a blob recorded under any generation is equally
        // replayable. See the `code_cache` module docs.
        let live_gen = self.invalidate_gen.load(Ordering::Acquire);
        let cache = self.code_cache();
        let Some(code) = cache.probe(mem, va) else {
            cache.note(cache.classify_miss(mem, va));
            return None;
        };
        let tier = code.compiled_at_opt;
        // Direct chain edges are re-resolved **here**, against this run's chain
        // table, and a successor this run cannot offer refuses the whole blob:
        // the recorded target is a guest VA, so honouring it without a live
        // entry would be exactly the stale re-resolution the format exists to
        // make impossible (see the `code_cache` module docs). Done before the
        // engine lock — it only reads `chain_ids`.
        let Some(relocs) = code.resolved_relocs(|target_va| self.chain_func_for(tier, target_va))
        else {
            cache.note(CodeRestoreOutcome::UnrelocatableTarget);
            return None;
        };
        let restored = {
            // `try_lock`, NOT `lock`: this runs on the guest thread inside the
            // dispatcher's miss path, and the same mutex is held for the whole
            // of every Cranelift compile. Blocking here puts a ~3 ms compile (or
            // much worse, a queue of them on a loaded host) in front of guest
            // execution — which is exactly backwards for a feature whose whole
            // purpose is cutting launch latency, and it starves the worker that
            // would otherwise release the lock.
            //
            // Losing the race costs one ordinary compile of this block on this
            // visit; the blob is still in the table, so the next dispatch
            // restores it. That is the right trade: a redundant compile is
            // bounded and rare, a stalled guest thread is neither.
            let Ok(mut guard) = self.engine.try_lock() else {
                self.code_cache().note_restore_deferred();
                return None;
            };
            let eng = guard.as_mut()?;
            let module = eng.module_for(tier)?;
            module.define_persisted(&code, &relocs)
        };
        let (func_id, ptr) = match restored {
            Ok(v) => v,
            Err(outcome) => {
                self.code_cache().note(outcome);
                return None;
            }
        };
        // SAFETY: `define_persisted` returned a pointer from
        // `JITModule::get_finalized_function`, i.e. the entry point of a blob
        // cranelift-jit allocated in executable memory with the same
        // `(ctx_ptr) -> ()` signature `lower::compile_block` produces. The
        // module (and therefore the memory) outlives every `CompiledBlock`,
        // which is only dropped with the `JitShared` that owns the engine.
        #[expect(unsafe_code)]
        let func: unsafe extern "C" fn(*mut lower::JitCtx) = unsafe { std::mem::transmute(ptr) };
        self.code_cache().note_restored(code.code.len());
        let block = CompiledBlock {
            func,
            func_id: Some(func_id),
            tier,
            insn_count: code.insn_count,
            guest_start: code.va,
            guest_end: code.guest_end,
            inv_gen: live_gen,
        };
        // Install through the normal path so `chain_ids`, `code_pages` and the
        // Ready entry are all populated exactly as they would be for a compile.
        self.insert_ready(va, block);
        Some(block)
    }

    /// Persist one block's emitted code, when the capture for it was available.
    ///
    /// `try_lock` on purpose: this runs on the install path, which the compile
    /// path may still hold the engine for on another thread. Skipping the blob
    /// is a pure perf loss (the next run recompiles one block); blocking would
    /// put a disk-format concern on the critical path of every block install.
    fn record_code(&self, compiled: &CompiledBlock) {
        let cc = self.code_cache();
        if !cc.enabled() {
            return;
        }
        // The five give-ups below are counted, not silent: each one is a block
        // that will be recompiled next run, and none of them is the format's
        // `unpersistable` (which means the capture existed and could not be
        // replayed). See [`SilentReason`].
        let Some(func_id) = compiled.func_id else {
            cc.note_silent(SilentReason::NoFunc);
            return;
        };
        let Ok(mut guard) = self.engine.try_lock() else {
            cc.note_silent(SilentReason::Lock);
            return;
        };
        let (captured, import_count) = {
            let Some(eng) = guard.as_mut() else {
                cc.note_silent(SilentReason::NoMod);
                return;
            };
            let Some(module) = eng.module_for(compiled.tier) else {
                cc.note_silent(SilentReason::NoMod);
                return;
            };
            let import_count = module.import_count();
            let Some(captured) = module.take_captured(func_id) else {
                cc.note_silent(SilentReason::Capture);
                return;
            };
            (captured, import_count)
        };
        // Split the capture into the format's two replayable classes, or give the
        // block up: an import index is re-checked by name on restore, a direct
        // chain edge is re-resolved from its successor's guest VA, and anything
        // else has no re-resolution at all (see `code_cache`'s module docs).
        let tier = compiled.tier;
        let Some((relocs, chain_relocs)) =
            classify_capture_relocs(captured.relocs, import_count, |target_id| {
                self.chain_va_of(tier, target_id)
            })
        else {
            cc.note_unpersistable();
            return;
        };
        let mem = read_unpoisoned(&self.mem);
        let Some(bytes_hash) = super::super::cache_persist::hash_guest_range(
            &mem,
            compiled.guest_start,
            compiled.guest_end,
        ) else {
            cc.note_silent(SilentReason::Hash);
            return;
        };
        cc.record(PersistedCode {
            va: compiled.guest_start,
            guest_end: compiled.guest_end,
            bytes_hash,
            insn_count: compiled.insn_count,
            inv_gen: compiled.inv_gen,
            compiled_at_opt: compiled.tier,
            align: captured.align,
            code: captured.bytes,
            relocs,
            chain_relocs,
        });
    }

    /// Snapshot of the code-cache counters; see [`CodeCache`].
    ///
    /// The field-filling half of the profile dump. The printing half belongs to
    /// `JitCpu::stats` in `pipeline/mod.rs`, which is outside this change's write
    /// scope: fold `code_cache_restored` / `code_cache_refused` /
    /// `code_cache_unpersistable` from [`JitProfile`](super::super::profile::JitProfile)
    /// here and print them in `diag.rs`.
    pub(in crate::jit) fn code_cache_counters(&self) -> super::super::engine::CodeCacheCounts {
        self.code_cache().counters().snapshot()
    }

    /// One-line code-cache hit rate, or `None` when `WIE_JIT_CODE_CACHE` is off.
    #[cfg(test)]
    pub(in crate::jit) fn code_cache_summary(&self) -> Option<String> {
        self.code_cache().summary()
    }

    /// The code cache this process should use.
    ///
    /// An `Arc` clone rather than a borrow so the test override below can hand
    /// back a handle that outlives the guard it came from. Cloning an `Arc` is
    /// one atomic increment, and this is called at most once per block install
    /// and once per dispatch-miss probe — never on a block execution.
    pub(super) fn code_cache(&self) -> Arc<CodeCache> {
        #[cfg(test)]
        if let Some(injected) = self
            .code_cache_override
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return injected;
        }
        Arc::clone(&self.code_cache)
    }

    /// Test-only: name of host import declaration `index` in the live module.
    #[cfg(test)]
    pub(in crate::jit) fn code_import_name(&self, index: u32) -> Option<String> {
        // Was `.expect("engine lock")`: that message named the mutex, not a
        // state invariant, so it survives here rather than in the helper.
        let guard = lock_unpoisoned(&self.engine);
        let eng = guard.as_ref()?;
        eng.base.import_name_at(index).map(str::to_owned)
    }

    /// Flush the JIT's persistent caches and report their counters, now.
    ///
    /// The deterministic end-of-session hook for `WIE_JIT_CODE_CACHE`. It is a
    /// **method, not a `Drop`**, because the last `Arc<JitShared>` does not
    /// reliably drop at the end of a guest session: measured over five runs
    /// each, `Arc<JitShared>` was still at strong-count 1 inside
    /// `RuntimeSession::drop` for `crt_hello` and `write_file` (0 for
    /// `gui_blit`), so a `Drop`-based flush silently never ran for those guests
    /// and their warm boots stayed permanently cold. Whatever still holds that
    /// reference outlives the session, and chasing it is a losing game — the
    /// owner of the lifetime should decide when the data is durable.
    ///
    /// Idempotent and cheap to call more than once: a flush with nothing
    /// recorded since the last write is a no-op, and the counters are reported
    /// exactly once. `JitShared`'s own `Drop` remains a backstop for paths that
    /// skip session teardown entirely.
    ///
    /// Safe to call on a shared backend with live guest threads only after they
    /// have been joined: a worker that records a blob after the flush will have
    /// it written by the next flush, never lost.
    pub fn finish_jit_caches(&self) {
        self.code_cache().finish();
        // And the *ledger*, which used to be flushed only by `Drop for
        // PersistentJitCache` — a hook that, as the paragraph above documents,
        // does not run for console guests. A short guest therefore persisted
        // nothing: `crt_hello` writes one record, and both lazy-flush thresholds
        // (`APPEND_FLUSH_CAP` records, `FLUSH_MIN_INTERVAL`) are out of reach, so
        // its warm boot was permanently cold while the RUNBOOK claimed
        // otherwise.
        self.persist.finish();
    }

    /// Test-only: the code-cache handle itself, so a test can hold a second
    /// strong reference and prove the flush does not depend on the last one
    /// going away.
    #[cfg(test)]
    pub(in crate::jit) fn code_cache_for_test(&self) -> Arc<CodeCache> {
        self.code_cache()
    }

    /// Test-only: install (or clear) the code cache this process should use.
    #[cfg(test)]
    pub(in crate::jit) fn set_code_cache(&self, cache: Option<Arc<CodeCache>>) {
        *self
            .code_cache_override
            .write()
            .unwrap_or_else(|e| e.into_inner()) = cache;
    }

    /// Record one Ready install (`inline` and worker paths) into the ledger.
    pub(in crate::jit) fn persist_record_ready(&self, compiled: &CompiledBlock) {
        self.record_code(compiled);
        let mem = read_unpoisoned(&self.mem);
        self.persist.record_ready(
            &mem,
            compiled.guest_start,
            compiled.guest_end,
            compiled.insn_count,
            compiled.inv_gen,
        );
    }

    /// Record a `Never` verdict into the ledger (fixed-window hash).
    pub(in crate::jit) fn persist_record_never(&self, va: u64) {
        if !self.persist_active() {
            return;
        }
        let mem = read_unpoisoned(&self.mem);
        self.persist.record_never(&mem, va);
    }

    /// Ledger invalidation over `[addr, addr+len)` (SMC / X-loss / writes).
    pub(in crate::jit) fn persist_invalidate_range(&self, addr: u64, end: u64) {
        let len = usize::try_from(end.saturating_sub(addr)).unwrap_or(usize::MAX);
        self.persist.invalidate_range(addr, len);
        // The code cache drops overlapping blobs eagerly rather than waiting
        // for the byte-hash guard to catch them: the guard is the correctness
        // net, but keeping a dead blob would make every later probe of that VA
        // pay a failed hash for the rest of the process. The flush this triggers
        // writes the file from the table and discards queued copies of the
        // dropped blobs, so the on-disk half drops with the in-memory one —
        // except when the drop empties the table, where no rewrite happens at all
        // (`CodeCache::invalidate_range` documents that limit).
        self.code_cache().invalidate_range(addr, end);
    }

    /// Ledger clear: `full = true` purges everything (guest-triggered full
    /// flushes); `full = false` keeps loaded/learned entries valid (session
    /// init clears before execution — probes stay hash-validated regardless).
    pub(in crate::jit) fn persist_clear(&self, full: bool) {
        self.persist.clear_all(full);
    }

    /// Whether persistence is enabled AND attached to a PE.
    ///
    /// Either cache counts: the metadata ledger and the machine-code cache are
    /// independently switchable, and the dispatcher's warm-boot probe is the one
    /// seam that consults both. Gating on only the ledger would make
    /// `WIE_JIT_CODE_CACHE` silently inert whenever `WIE_JIT_CACHE=0`.
    pub(in crate::jit) fn persist_active(&self) -> bool {
        self.persist.active_pe() != 0 || self.code_cache().attached()
    }

    /// Whether any guest code page write is currently pending over `[addr, addr+len)`.
    pub(super) fn pending_code_write_overlaps(&self, addr: u64, len: usize) -> bool {
        if len == 0 {
            return false;
        }
        let end = addr.saturating_add(u64::try_from(len).unwrap_or(u64::MAX));
        let pending = lock_unpoisoned(&self.pending_code_writes);
        let mut page = addr >> 12;
        let last = end.saturating_sub(1) >> 12;
        while page <= last {
            if pending.contains(&page) {
                return true;
            }
            page = page.saturating_add(1);
        }
        false
    }

    pub(in crate::jit) fn code_pages_overlap(&self, addr: u64, len: usize) -> bool {
        let code_pages = lock_unpoisoned(&self.code_pages);
        if len == 0 || code_pages.is_empty() {
            return false;
        }
        let end = addr.saturating_add(u64::try_from(len).unwrap_or(u64::MAX));
        if end <= addr {
            return !code_pages.is_empty();
        }
        let mut page = addr >> 12;
        let last = end.saturating_sub(1) >> 12;
        while page <= last {
            if code_pages.contains_key(&page) {
                return true;
            }
            page = page.saturating_add(1);
        }
        false
    }

    pub(super) fn code_pages_add_range(&self, guest_start: u64, guest_end: u64) {
        if guest_end <= guest_start {
            return;
        }
        let mut code_pages = lock_unpoisoned(&self.code_pages);
        let mut page = guest_start >> 12;
        let last = guest_end.saturating_sub(1) >> 12;
        while page <= last {
            code_pages
                .entry(page)
                .and_modify(|c| *c = c.saturating_add(1))
                .or_insert(1);
            page = page.saturating_add(1);
        }
    }

    pub(in crate::jit) fn code_pages_remove_range(&self, guest_start: u64, guest_end: u64) {
        if guest_end <= guest_start {
            return;
        }
        let mut code_pages = lock_unpoisoned(&self.code_pages);
        let mut page = guest_start >> 12;
        let last = guest_end.saturating_sub(1) >> 12;
        while page <= last {
            match code_pages.get_mut(&page) {
                Some(c) if *c > 1 => *c = c.saturating_sub(1),
                Some(_) => {
                    code_pages.remove(&page);
                }
                None => {}
            }
            page = page.saturating_add(1);
        }
    }
}
