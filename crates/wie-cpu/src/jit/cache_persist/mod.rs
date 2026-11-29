//! Persistent JIT cache **ledger** (`WIE_JIT_CACHE`): per-PE *metadata* about
//! blocks that compiled, or did not.
//!
//! # What this stores, and what it deliberately does not
//!
//! The ledger persists per-PE *metadata*: file key = `(pe_hash, opt_level)` (see
//! [`jit_cache_key`]), in-file key = `(guest_va, fnv1a(guest bytes))`, value =
//! `{guest_start, guest_end, insn_count, inv_gen, never, compiled_at_opt}`.
//! On warm boot, [`JitShared::attach_pe_cache`] bulk-loads the file; every later
//! consumption re-validates the CURRENT guest bytes against the recorded hash
//! before acting on it, so any stale/SMC-diverged entry simply probes as absent
//! and falls back to the normal cold path.
//!
//! **No machine code is stored here.** Re-materializing Cranelift-emitted aarch64
//! code needs the emitted bytes *and* their relocations, and cranelift-jit
//! applies relocations inside `define_function_with_control_plane` and keeps the
//! patched result private — so capturing the pre-relocation form is an
//! interception on the define, not a read of anything that exists afterwards.
//! That is a different subsystem with a different risk profile, and it lives in
//! [`crate::jit::engine::code_cache`] behind its own **off-by-default** knob
//! (`WIE_JIT_CODE_CACHE`). Keeping it separate is deliberate: this ledger's
//! worst case is a wasted compile, whereas replayed code's worst case is a wrong
//! answer, and the two should not share a switch, a file, or a blast radius.
//!
//! Warm-boot savings from *this module alone* (honest accounting): known-good
//! blocks skip the Hot visit-threshold warmup entirely (immediate background
//! compile), and known-bad (`Never`) blocks skip repeated decode attempts. The
//! ~3 ms/block Cranelift cost itself is NOT eliminated here — that is what
//! `WIE_JIT_CODE_CACHE` is for.
//!
//! **The file key alone is not enough once opt level becomes per-block.** With
//! hot-block tiering one process compiles the same guest VA at *both* levels,
//! so a record must name the level that produced it (see [`OptTier`]). Two
//! consequences, both enforced here:
//!
//! - a tier-level record is written to a **second ledger file**, keyed by the
//!   tier's own `jit_cache_key`, so the base file only ever holds base-level
//!   records and vice versa;
//! - [`Self::load_file`] rejects any record whose `compiled_at_opt` does not
//!   match the level the file declares, so a foreign record can never be served
//!   to a compile expecting the other level (defence in depth behind the key).
//!
//! # Write-wins contract (one key, one flush window)
//!
//! A key is a guest VA; two verdicts can be written for it — `Ready` (the block
//! compiled and installed) and `Never` (it structurally cannot compile) — and
//! they are written **by different threads**: a worker's failure verdict for a
//! queued block against a guest thread's successful inline install, or an
//! install against a refusal after a resync. Which one survives is decided at
//! the write, in [`PersistentJitCache::write_wins`], inside the same critical
//! section as the table upsert and the append:
//!
//! - **`Ready` beats `Never`, in either arrival order.** `Never` claims "these
//!   bytes cannot be compiled"; a successful install at the same VA is evidence
//!   against it and the reverse is never true. This is not a preference: a
//!   `Never` row makes [`PersistentJitCache::probe`] report *absent* and
//!   [`PersistentJitCache::never_vas`] seed `CacheEntry::Never` on the next run,
//!   so letting it win retires a block that compiles fine.
//! - **Among `Ready` records for one key, the last install wins.** A re-install
//!   is what replaces the block after a resync or an invalidation, so its extent
//!   and byte hash describe the bytes that were live when the surviving block
//!   was installed.
//! - **The append buffer never outvotes the table.** A flush writes the table
//!   (which already holds the winning record per key) and folds a queued record
//!   back in only for a key the table no longer has — which is why an
//!   invalidation has to purge the buffer as well as the table, or the flush it
//!   triggers would write the tombstoned row straight back out.
//!
//! Enforcing the first rule with a *read* before the write is what used to fail:
//! the reader could see an empty key, a concurrent install could fill it, and
//! the `Never` the reader had already decided to write would then overwrite the
//! `Ready` row. Measured on a synchronised first contact, the old shape lost the
//! `Ready` row in ~20–44 % of rounds — and **never** produced a missing row (the
//! row was always present, saying the opposite), which is why this reads like a
//! flaky test and not like data loss.
//!
//! Note that `inv_gen` is a **per-process** counter starting at zero, so a
//! persisted value is only meaningful as "the generation at capture time" —
//! which is exactly why the code cache (which bakes it into the emitted edge
//! guard) has to compare it against the live value. Here it is carried for
//! diagnosis and for the cross-process story in the module docs above; no
//! in-process consumption compares it, because every consumption is already
//! hash-validated against live guest bytes.

mod dir;
mod format;
mod keys;

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests;
#[cfg(test)]
#[allow(clippy::expect_used)]
mod write_order;

pub(crate) use dir::code_cache_dir;
#[cfg(test)]
pub(in crate::jit) use dir::test_set_dir;
pub use keys::jit_cache_pe_hash;
pub(in crate::jit) use keys::{hash_guest_range, jit_cache_key};

#[cfg(test)]
use dir::test_dir;
use dir::{resolve_config, under_test_process};
use format::{
    DiskEntry, FORMAT_VERSION, FileBody, FlushState, LoadedBody, disk_entry, load_body, write_body,
};

use super::config::JitConfig;
use super::tier::{OptTier, TIER_OPT_LEVEL};
use crate::mem::GuestMemory;
use std::fs;
use std::path::PathBuf;
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Entry evidence a record needs before a warm boot compiles its block eagerly
/// instead of letting it earn a compile through the visit threshold.
///
/// This is the whole fix for the eager-compile storm: with no entry evidence the
/// ledger used to promote *every* known-good record to a full Cranelift compile
/// at first sight, which on a console-shaped guest (365 records, 4 blocks ever
/// entered) turned a 12.6 ms cold boot into a 63.6 ms warm one. Two entries is
/// the smallest threshold that is not "compiled but never run":
///
/// - a block entered once per run is the shape the ledger must *not* promote —
///   it will be entered once again on this boot, so compiling it eagerly cannot
///   save a single dispatch;
/// - a block entered twice or more is a loop head or a repeatedly-called
///   function: it will be entered again, and the compile has to happen inside
///   that loop rather than before it.
///
/// Deliberately not a knob: it is one comparison against evidence the ledger
/// either has or does not, and the conservative direction (fewer eager compiles)
/// only ever costs the visit warm-up that predates this feature.
pub(super) const EAGER_MIN_ENTRIES: u32 = 2;

/// Window hashed for `Never` (negative) entries: they lack an exact byte
/// extent at record time, so both record and validate sides compare a fixed
/// 32-byte window starting at the VA.
const NEVER_WINDOW: usize = 32;

/// Buffered installs flushed to disk when exceeded (lazy-append policy).
const APPEND_FLUSH_CAP: usize = 256;
/// Minimum interval between background-ish flushes (lazy fsync policy).
const FLUSH_MIN_INTERVAL: Duration = Duration::from_secs(5);
/// Hard cap on deserialized entries per file (corrupt/truncated guard).
const MAX_DISK_ENTRIES: usize = 4_000_000;

/// One persistent-ledger record.
#[derive(Debug, Clone, Copy)]
pub(super) struct LedgerRec {
    pub va: u64,
    /// Exclusive end of the hashed guest-byte range (== `va + len`; equal to
    /// `va + NEVER_WINDOW` for `Never` records).
    pub guest_end: u64,
    pub bytes_hash: u64,
    pub insn_count: u32,
    pub inv_gen: u64,
    /// `true`: this block failed to compile last run (negative entry).
    pub never: bool,
    /// Which opt level the recorded verdict belongs to.
    ///
    /// Load-bearing with per-block tiering: `Ready` means "these exact bytes
    /// compiled successfully", which is a claim about the compiler settings
    /// that produced it, and `Never` ("do not retry compiling these bytes") is
    /// a *stronger* claim still. Neither transfers across opt levels.
    pub compiled_at_opt: OptTier,
    /// Evidence that this block was **run**, not merely compiled.
    ///
    /// Only ever *grows* while the same guest bytes stay installed (see
    /// [`PersistentJitCache::insert_rec`]), and it is published coarsely: the
    /// per-thread tally in `jit::shared` reports a block at its first entry and
    /// then at each doubling, so `0` means "compiled and never entered", `1`
    /// means "entered exactly once", and above that the value is a power-of-two
    /// lower bound. [`LedgerProbe::wants_eager`] only compares against
    /// [`EAGER_MIN_ENTRIES`], but the file itself can then be read as a census of
    /// the three populations.
    ///
    /// `0` is the *absence* of evidence and covers both shapes that must not be
    /// promoted eagerly: a record written by this build for a block that was
    /// never entered, and a v3 record migrated from a file that had no count
    /// field at all.
    ///
    /// **What it means when several guest threads run the same block: the
    /// largest per-thread count, not a total across threads.** The other two
    /// candidates are wrong for reasons the rule itself supplies:
    ///
    /// - *A sum* would make a block that each of N threads enters exactly once
    ///   (a barrier, a shared init, a rendezvous) look hot: N entries for an
    ///   8-thread guest. That is the same mistake as promoting every `Ready`
    ///   record, only wearing threads — the population the eager gate exists to
    ///   exclude. It is also unaffordable: a shared per-entry increment measured
    ///   15-25 ns here, against ~149 M dispatches per 100 s of DOOM.
    /// - *One record per thread* would grow the file with the thread count and
    ///   ask the eager question N times per block, for a compile that is per-VA
    ///   and happens once: the extra records have no consumer.
    ///
    /// The quantity the rule actually needs is *re-entry pressure on a thread*,
    /// because that is what decides whether an early compile pays: a block some
    /// thread re-enters will be re-entered again on the next boot, so it must be
    /// compiled before that loop rather than inside it. A block each thread
    /// enters once costs **at most one compile on the critical path** next boot —
    /// whichever thread arrives first compiles it, the others find it `Ready` —
    /// which is exactly the cost the rule already accepts for the single-threaded
    /// "entered once" case. So the maximum is not a proxy for the sum; it is the
    /// bounded cost the decision is made against.
    ///
    /// Reachable false negative, recorded on purpose: a shared block that no
    /// single thread enters twice (four threads, one visit each per outer
    /// iteration) is never eager, and pays one compile per boot. Bounded by one
    /// compile per block per boot, never one per thread. **Unmeasured**: this
    /// shape was reasoned from the publish rule, not exercised by a guest that
    /// enters a block once per thread and never twice from one thread; the
    /// `mt_contention` census (3 % entered-once of 103 records) only bounds how
    /// often it could occur.
    pub entries: u32,
}

impl LedgerRec {
    fn overlaps(&self, addr: u64, end: u64) -> bool {
        self.va < end && addr < self.guest_end.max(self.va)
    }
}

/// Byte-validated probe result for one guest VA against the active PE's
/// ledger: `Some(probe)` when the previous run compiled these exact guest bytes
/// successfully.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LedgerProbe {
    pub insn_count: u32,
    /// Entry evidence carried by the record (see [`LedgerRec::entries`]).
    pub entries: u32,
    /// `true` when this probe is backed by machine code the caller *already
    /// installed* (the `WIE_JIT_CODE_CACHE` restore half of
    /// `JitShared::restore_or_probe`), i.e. there is nothing left to compile.
    pub restored: bool,
}

impl LedgerProbe {
    /// Whether this record earns an **eager compile** at first sight.
    ///
    /// The ledger's job on a warm boot is to skip the visit warm-up for blocks
    /// the previous run proved it needs — not to compile every block it happens
    /// to remember. Without the entry gate, a console-shaped guest
    /// (`crt_hello`: 365 records, 4 blocks ever entered) paid 364 full Cranelift
    /// compiles for blocks it enters zero times, and a warm boot measured
    /// **5× slower** than a cold one (63.6 ms vs 12.6 ms, 5 interleaved pairs).
    ///
    /// The rule, and why it is the conservative one:
    ///
    /// - `restored` ⇒ never: the block is already installed as `Ready`, so an
    ///   "eager compile" here is a *duplicate* compile of a block that is about
    ///   to be dispatched. Nothing to gain.
    /// - `entries >= EAGER_MIN_ENTRIES` ⇒ yes: the block was re-entered last
    ///   run, so it will be re-entered this run, and the compile has to happen
    ///   before that loop rather than inside it.
    /// - otherwise (never entered, entered once, or a migrated v3 record with no
    ///   count) ⇒ no: the block falls back to the ordinary visit threshold, which
    ///   is exactly its pre-ledger behaviour. A block that *is* hot crosses that
    ///   threshold within a few thousand instructions and is compiled by the
    ///   worker; a block that is not hot is never worth compiling at all.
    #[must_use]
    pub(super) fn wants_eager(&self) -> bool {
        !self.restored && self.entries >= EAGER_MIN_ENTRIES
    }
}

/// Per-PE in-memory ledger tables (lock-free reads via papaya). The inner
/// handle is shared through `Arc`: `papaya::HashMap::clone()` does NOT alias
/// the same map. Keyed by [`jit_cache_key`], i.e. per `(PE, opt level)`.
type PeTables = RwLock<ahash::HashMap<u64, Arc<papaya::HashMap<u64, LedgerRec>>>>;

/// Process-wide persistent JIT cache handle. Constructed always (cheap even
/// disabled); all methods are no-ops when [`Self::enabled`] is false and all
/// I/O errors are swallowed into a warn-once + permanent disable, so any
/// filesystem trouble falls back to cold compilation transparently.
pub(super) struct PersistentJitCache {
    enabled: bool,
    base_dir: PathBuf,
    /// Cranelift `opt_level` this process compiles at, for the BASE tier. Part
    /// of every ledger key — see [`jit_cache_key`].
    opt_level: &'static str,
    /// Active BASE-tier ledger key ([`jit_cache_key`], so `0` still means
    /// "none"). This is the only key whose file is ever loaded.
    active_key: AtomicU64,
    /// Ledger key for the TIER opt level ([`TIER_OPT_LEVEL`]) for the attached
    /// PE, or `0` when there is no separate tier file (persistence off, not
    /// attached, or the base level already IS the tier level).
    ///
    /// Tier-level records are written here and **never read by the process that
    /// wrote them**: a `none` run must not consume `speed` verdicts. A later
    /// `WIE_JIT_OPT=speed` run loads this very file as its own base file, which
    /// is the whole point of persisting it.
    tier_key: AtomicU64,
    /// VAs compiled at the tier level this run, so [`Self::record_ready`] files
    /// their record under the tier's key instead of the base key.
    tiered: RwLock<ahash::HashSet<u64>>,
    /// Load-once latch per attached key.
    tables: PeTables,
    flush: Mutex<FlushState>,
    /// Serializes whole flush *writes* (snapshot + temp file + rename).
    ///
    /// `flush` only covers bookkeeping: it is dropped before the I/O so a
    /// recorder never waits on the disk. That left two flushes able to run
    /// concurrently, and [`write_body`]'s temp name is per-*process*, not
    /// per-call — so a guest thread's `APPEND_FLUSH_CAP` flush racing the
    /// end-of-session one made the loser's `rename` fail with `ENOENT`,
    /// which the error path then reported as "persistence disabled for this
    /// run" and *dropped the ledger entirely*. Observed on DOOM Retro's exit
    /// (2 background workers draining at the same moment), i.e. exactly the
    /// long run whose warm boot the ledger exists to accelerate. A separate
    /// mutex, not `flush`, so this never lands on the compile path.
    flush_io: Mutex<()>,
}

impl PersistentJitCache {
    /// Resolve config from the environment: `WIE_JIT_CACHE`.
    ///
    /// - unset → default dir under `$WIE_CACHE_DIR` / XDG cache home
    ///   (`wie/jit`), DISABLED whenever this process is a test process (see
    ///   [`under_test_process`]) so that suites stay deterministic and no two
    ///   test processes share one ledger file;
    /// - `0` / `false` / `off` → disabled;
    /// - anything else → that value used as the cache directory.
    pub(super) fn new() -> Self {
        #[cfg(test)]
        if let Some(dir) = test_dir() {
            return Self::enabled_with(dir, JitConfig::get().opt_level());
        }
        match resolve_config(std::env::var("WIE_JIT_CACHE").ok(), under_test_process()) {
            Some(dir) => Self::enabled_with(dir, JitConfig::get().opt_level()),
            None => Self::disabled(),
        }
    }

    fn enabled_with(dir: PathBuf, opt_level: &'static str) -> Self {
        Self {
            enabled: true,
            base_dir: dir,
            opt_level,
            active_key: AtomicU64::new(0),
            tier_key: AtomicU64::new(0),
            tiered: RwLock::new(ahash::HashSet::default()),
            tables: RwLock::new(ahash::HashMap::default()),
            flush: Mutex::new(FlushState::new()),
            flush_io: Mutex::new(()),
        }
    }

    fn disabled() -> Self {
        Self {
            enabled: false,
            base_dir: PathBuf::new(),
            opt_level: JitConfig::get().opt_level(),
            active_key: AtomicU64::new(0),
            tier_key: AtomicU64::new(0),
            tiered: RwLock::new(ahash::HashSet::default()),
            tables: RwLock::new(ahash::HashMap::default()),
            flush: Mutex::new(FlushState::new()),
            flush_io: Mutex::new(()),
        }
    }

    #[cfg(test)]
    fn with_base_dir(dir: PathBuf) -> Self {
        Self::enabled_with(dir, JitConfig::get().opt_level())
    }

    /// Test-only handle pinned to a specific opt level, so the keying can be
    /// exercised for two levels inside one process.
    #[cfg(test)]
    fn with_base_dir_opt(dir: PathBuf, opt_level: &'static str) -> Self {
        Self::enabled_with(dir, opt_level)
    }

    fn file_path_for(&self, key: u64) -> PathBuf {
        self.base_dir.join(format!("{key:016x}.bin"))
    }

    /// Current attached ledger key ([`jit_cache_key`]; `0` == none).
    ///
    /// Named for its only caller, which only ever asks "is anything attached?"
    /// — the value is the mixed key, not the bare PE hash.
    pub(super) fn active_pe(&self) -> u64 {
        self.active_key.load(Ordering::Acquire)
    }

    /// Attach + bulk-load the ledger for `pe_hash` at this process's opt
    /// level. Idempotent per `(pe_hash, opt_level)`; errors degrade to "no
    /// ledger" (warn-once), never propagate.
    ///
    /// Only the BASE-tier file is loaded. The TIER file (if the tiers differ) is
    /// opened empty for writing: a base run must not consume tier-level
    /// verdicts, and a tier run will load the very same file as its own base
    /// file because its base level *is* the tier level.
    pub(super) fn attach(&self, pe_hash: u64) {
        if !self.enabled || pe_hash == 0 {
            return;
        }
        let key = jit_cache_key(pe_hash, self.opt_level);
        let tier_key = if TIER_OPT_LEVEL == self.opt_level {
            0 // tiers coincide: one file, no routing
        } else {
            jit_cache_key(pe_hash, TIER_OPT_LEVEL)
        };
        {
            let tables = self.tables.read().unwrap_or_else(|e| e.into_inner());
            if tables.contains_key(&key) {
                self.active_key.store(key, Ordering::Release);
                self.tier_key.store(tier_key, Ordering::Release);
                return; // already loaded
            }
        }
        let map = self.load_file(key);
        {
            let mut tables = self.tables.write().unwrap_or_else(|e| e.into_inner());
            tables.entry(key).or_insert(Arc::new(map));
            if tier_key != 0 {
                // Deliberately NOT loaded — see the doc comment.
                tables
                    .entry(tier_key)
                    .or_insert_with(|| Arc::new(papaya::HashMap::new()));
            }
        }
        self.active_key.store(key, Ordering::Release);
        self.tier_key.store(tier_key, Ordering::Release);
        tracing::debug!(
            pe = format_args!("{pe_hash:#x}"),
            opt = self.opt_level,
            key = format_args!("{key:#x}"),
            tier_key = format_args!("{tier_key:#x}"),
            "jit disk cache attached"
        );
    }

    /// Read + version-validate `<key>.bin`. An unreadable format version, or a
    /// magic/WIE-version/opt-level mismatch, DELETES the stale file and returns
    /// an empty map ("reset"). A **v3** file is migrated instead: its records
    /// load with `entries = 0`, so none of them can earn an eager compile, and
    /// the file itself is left for the next flush to rewrite.
    fn load_file(&self, key: u64) -> papaya::HashMap<u64, LedgerRec> {
        let empty = papaya::HashMap::new();
        let path = self.file_path_for(key);
        let loaded = match load_body(&path) {
            Ok(Some(v)) => v,
            // A format version this build does not read: reset it, as every
            // earlier version did, so a stale layout is not re-parsed each boot.
            Ok(None) => {
                if fs::remove_file(&path).is_ok() {
                    tracing::info!(
                        key = format_args!("{key:#x}"),
                        "jit disk cache format version unsupported — reset"
                    );
                }
                return empty;
            }
            Err(_) => return empty, // missing or unreadable: cold boot, keep quiet
        };
        let LoadedBody { body, migrated } = loaded;
        if body.wie_version != env!("CARGO_PKG_VERSION")
            || body.key != key
            || body.opt_level != self.opt_level
            || body.entries.len() > MAX_DISK_ENTRIES
        {
            // Version mismatch resets the file entirely (requirement). A
            // missing file is equivalent to reset.
            if fs::remove_file(&path).is_ok() {
                tracing::info!(
                    key = format_args!("{key:#x}"),
                    "jit disk cache version mismatch — reset"
                );
            }
            return empty;
        }
        if migrated {
            tracing::debug!(
                key = format_args!("{key:#x}"),
                entries = body.entries.len(),
                "jit disk cache v3 file migrated (no entry evidence: none is eager)"
            );
        }
        let map = papaya::HashMap::with_capacity(body.entries.len());
        let mut rejected = 0_u64;
        {
            let pin = map.pin();
            for e in body.entries {
                if e.guest_end < e.va {
                    continue;
                }
                // Per-RECORD opt-level gate. The file-level checks above already
                // make this unreachable for a file this build wrote; it exists
                // because `Ready`/`Never` are claims about compiler settings, so
                // a record produced at the other level must not be served to a
                // compile expecting this one — even if a key collision or a
                // hand-edited file got it onto the right key.
                let Some(compiled_at_opt) = OptTier::from_code(e.compiled_at_opt) else {
                    rejected = rejected.saturating_add(1);
                    continue;
                };
                if compiled_at_opt.opt_level() != body.opt_level {
                    rejected = rejected.saturating_add(1);
                    continue;
                }
                pin.insert(
                    e.va,
                    LedgerRec {
                        va: e.va,
                        guest_end: e.guest_end,
                        bytes_hash: e.bytes_hash,
                        insn_count: e.insn_count,
                        inv_gen: e.inv_gen,
                        never: e.never,
                        compiled_at_opt,
                        entries: e.entries,
                    },
                );
            }
        }
        if rejected > 0 {
            // Not a file-level mismatch, so the file is NOT deleted: the bad
            // records are dropped here and the next flush rewrites the file
            // without them.
            tracing::info!(
                key = format_args!("{key:#x}"),
                rejected,
                "jit disk cache records rejected — opt level mismatch or unknown tier code"
            );
        }
        map
    }

    fn active_table(&self) -> Option<Arc<papaya::HashMap<u64, LedgerRec>>> {
        let key = self.active_key.load(Ordering::Acquire);
        if key == 0 {
            return None;
        }
        let tables = self.tables.read().unwrap_or_else(|e| e.into_inner());
        tables.get(&key).cloned()
    }

    /// Table holding TIER-level records for the attached PE (`None` when the
    /// tiers coincide or nothing is attached). Write-only for this process.
    fn tier_table(&self) -> Option<Arc<papaya::HashMap<u64, LedgerRec>>> {
        let key = self.tier_key.load(Ordering::Acquire);
        if key == 0 || key == self.active_key.load(Ordering::Acquire) {
            return None;
        }
        let tables = self.tables.read().unwrap_or_else(|e| e.into_inner());
        tables.get(&key).cloned()
    }

    /// Declare `va` as compiled at the tier opt level, so its next
    /// [`Self::record_ready`] files the record under the tier key.
    ///
    /// Called only after a tier compile has SUCCEEDED: a tier compile that the
    /// verifier rejects falls back to a base compile, and that base verdict
    /// must not be filed as a tier one.
    pub(super) fn mark_tiered(&self, va: u64) {
        if !self.enabled {
            return;
        }
        self.tiered
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(va);
    }

    /// Byte-validated probe of the CURRENT guest bytes at `va`.
    pub(super) fn probe(&self, mem: &GuestMemory, va: u64) -> Option<LedgerProbe> {
        let rec = self.active_table()?.pin().get(&va).copied()?;
        if rec.never {
            return None; // Never records are consumed via seed_never_entries()
        }
        let h = hash_guest_range(mem, va, rec.guest_end)?;
        (h == rec.bytes_hash).then_some(LedgerProbe {
            insn_count: rec.insn_count,
            entries: rec.entries,
            restored: false,
        })
    }

    /// Publish entry evidence for a block the guest has entered `level` times on
    /// **this** thread (see [`LedgerRec::entries`] for why several threads mean
    /// `max`, not a sum).
    ///
    /// The merge is `max(old, level)` and it only ever grows, which is what makes
    /// the two-thread cases agree with the intent: two threads that each enter a
    /// block once publish `1` and `1`, and the record stays `1` (not eager — one
    /// compile on the critical path next boot); one thread that enters it twice
    /// publishes `2`, and the record becomes `2` (eager). Order does not matter,
    /// because the operation is idempotent, commutative and associative.
    ///
    /// Called from the dispatcher's per-entry hook, but only when a per-thread
    /// tally crosses a publish level — that is, a handful of times per block per
    /// thread, never per entry. DOOM executes ~149 M block dispatches in 100 s, so
    /// a shared-counter lookup on each of them would cost seconds; the tally in
    /// `jit::shared` exists to make this call rare.
    ///
    /// Takes the same lock as [`Self::insert_rec`] so a publish can never race a
    /// re-install into "entries set on a record that was then replaced by a
    /// zero-count one". It does **not** go through `insert_rec`: an entry is not
    /// a write-wins event (it must not resurrect a `Never`, and it must not queue
    /// an append that would grow `pending`), it only ever raises a value that is
    /// already in the table — and `flush_table` snapshots the table, so a raised
    /// count reaches the next flush without one.
    pub(super) fn count_entry(&self, va: u64, level: u32) {
        if !self.enabled || level == 0 {
            return;
        }
        let Some(table) = self.active_table() else {
            return;
        };
        let mut st = self.flush.lock().unwrap_or_else(|e| e.into_inner());
        let pin = table.pin();
        let Some(old) = pin.get(&va).copied() else {
            return; // never compiled ⇒ nothing to describe
        };
        if old.never || old.entries >= level {
            return;
        }
        pin.insert(
            va,
            LedgerRec {
                entries: level,
                ..old
            },
        );
        // A raised count is a change to the file's contents even though it adds
        // no append row, so it has to mark the handle dirty on its own.
        st.dirty = true;
    }

    /// Flush the ledger now, fsyncing. The end-of-session hook.
    ///
    /// Without this the ledger of a short guest is never written at all: the
    /// append buffer drains only at [`APPEND_FLUSH_CAP`] records or after
    /// [`FLUSH_MIN_INTERVAL`], and `Drop for PersistentJitCache` does not run for
    /// console guests (the last `Arc<JitShared>` outlives the session — see
    /// `JitShared::finish_jit_caches`). `crt_hello` writes **one** record, so
    /// both thresholds missed it for its entire existence.
    pub(super) fn finish(&self) {
        // NOT `force_fsync`: a ledger is a cache, so the most a power loss can
        // cost is one recompile — while `sync_all` on this host costs 2-13 ms of
        // *exit* latency on every run of the guest, against a 12 ms cold boot for
        // `crt_hello`. The temp-file rename already guarantees a reader sees the
        // previous file or the new one, never a torn one.
        self.flush_now(false);
    }

    /// VAs of all `Never` (negative) records for the ACTIVE PE, for seeding
    /// the live in-memory cache at attach time. Unvalidated by design: any
    /// bytes diverged since recording were already dropped by
    /// [`Self::invalidate_range`] tombstones (SMC/protect paths), and a stale
    /// seed degrades to interpretation only — iced remains correct.
    pub(super) fn never_vas(&self) -> Vec<u64> {
        match self.active_table() {
            Some(table) => table
                .pin()
                .iter()
                .filter_map(|(&va, r)| r.never.then_some(va))
                .collect(),
            None => Vec::new(),
        }
    }

    #[cfg(test)]
    pub(super) fn test_entries_len(&self) -> usize {
        self.active_table().map_or(0, |t| t.pin().len())
    }

    #[cfg(test)]
    pub(super) fn test_tier_entries_len(&self) -> usize {
        self.tier_table().map_or(0, |t| t.pin().len())
    }

    /// Sorted VAs currently in the active in-memory table.
    ///
    /// Exists so a test can tell the three failure shapes apart: a row that was
    /// never *recorded* is absent here and absent from `pending`; a row recorded
    /// and then *dropped* has left this table; a row present here but missing
    /// from the file was lost by the *flush*.
    #[cfg(test)]
    pub(super) fn test_vas(&self) -> Vec<u64> {
        let mut vas: Vec<u64> = self
            .active_table()
            .map(|t| t.pin().iter().map(|(&va, _)| va).collect())
            .unwrap_or_default();
        vas.sort_unstable();
        vas
    }

    /// `(never, guest_end, insn_count)` for `va` in the active table.
    ///
    /// `Some((false, ..))` is the positive verdict a warm boot consumes;
    /// `Some((true, ..))` probes as *absent* everywhere, which is why a test has
    /// to look at the flag rather than at the row's presence.
    #[cfg(test)]
    pub(super) fn test_row(&self, va: u64) -> Option<(bool, u64, u32)> {
        self.active_table()
            .and_then(|t| t.pin().get(&va).copied())
            .map(|r| (r.never, r.guest_end, r.insn_count))
    }

    /// Whether a flush ever failed to write (the state that disables
    /// persistence for the rest of the run).
    #[cfg(test)]
    pub(super) fn test_write_failed(&self) -> bool {
        self.flush
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .warned_err
    }

    /// Number of records queued for the next flush (the append buffer).
    #[cfg(test)]
    pub(super) fn test_pending_len(&self) -> usize {
        self.flush
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
            .len()
    }

    /// Force a synchronous flush, exactly as `Drop` does.
    ///
    /// A test cannot reach the flush any other way: the append buffer drains at
    /// [`APPEND_FLUSH_CAP`] or after [`FLUSH_MIN_INTERVAL`], and a live
    /// `JitShared` never drops its handle inside a test process.
    #[cfg(test)]
    pub(super) fn test_flush(&self) {
        self.flush_now(true);
    }

    /// What a *fresh* handle would conclude about `va` when reloaded from disk,
    /// byte-validated against `mem` — the ledger's only real question.
    #[cfg(test)]
    pub(super) fn test_disk_probe(
        dir: PathBuf,
        pe_hash: u64,
        mem: &GuestMemory,
        va: u64,
    ) -> Option<u32> {
        let fresh = Self::with_base_dir(dir);
        fresh.attach(pe_hash);
        fresh.probe(mem, va).map(|p| p.insn_count)
    }

    /// Whether the row a *fresh* handle loads from disk for `va` is a `Never`
    /// verdict (`Some(true)`), a positive one (`Some(false)`), or absent
    /// (`None`) — the three shapes a reload can hand the next run.
    #[cfg(test)]
    pub(super) fn test_disk_row_never(dir: PathBuf, pe_hash: u64, va: u64) -> Option<bool> {
        let fresh = Self::with_base_dir(dir);
        fresh.attach(pe_hash);
        fresh.active_table()?.pin().get(&va).map(|r| r.never)
    }

    /// Sorted VAs a *fresh* handle loads from disk for `pe_hash`, without
    /// attaching to this process's handle.
    ///
    /// The engine's own ledger flushes on drop, which a live `JitShared` does
    /// not reach inside a test; this is how a test asks "what would the next
    /// process see", which is the only question a persistent ledger has to
    /// answer.
    #[cfg(test)]
    pub(super) fn test_disk_vas(dir: PathBuf, pe_hash: u64) -> Vec<u64> {
        let fresh = Self::with_base_dir(dir);
        fresh.attach(pe_hash);
        fresh.test_vas()
    }

    /// Record one successfully installed block (inline or worker install).
    ///
    /// The record is filed under the key for the tier that actually compiled
    /// it: a VA marked by [`Self::mark_tiered`] goes to the tier ledger, every
    /// other VA to the base ledger. That is what keeps a base run from ever
    /// reading (or writing) a tier-level verdict under its own key.
    pub(super) fn record_ready(
        &self,
        mem: &GuestMemory,
        va: u64,
        guest_end: u64,
        insn_count: u32,
        inv_gen: u64,
    ) {
        if !self.enabled || guest_end <= va {
            return;
        }
        let Some(hash) = hash_guest_range(mem, va, guest_end) else {
            return;
        };
        let tier = if self.is_tiered(va) {
            OptTier::Speed
        } else {
            OptTier::Base
        };
        self.insert_rec(
            LedgerRec {
                va,
                guest_end,
                bytes_hash: hash,
                insn_count,
                inv_gen,
                never: false,
                compiled_at_opt: tier,
                // A fresh install carries no entry evidence; `count_entry` adds
                // it once the guest actually runs the block, and `insert_rec`
                // preserves what a previous install of the same bytes recorded.
                entries: 0,
            },
            tier,
        );
    }

    fn is_tiered(&self, va: u64) -> bool {
        self.tiered
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&va)
    }

    /// Record a `Never` verdict for `va` (fixed-window hash validation).
    ///
    /// Always the BASE ledger: a `Never` is only ever reached after a base
    /// compile failed, so a tier-level record would overstate the claim.
    pub(super) fn record_never(&self, mem: &GuestMemory, va: u64) {
        if !self.enabled {
            return;
        }
        let Some(table) = self.active_table() else {
            return;
        };
        // Fast path only — it skips the hash for the common "already recorded"
        // case. It is NOT what enforces "Ready beats Never": a concurrent
        // install can insert between this read and the write below, so the
        // authority is [`Self::write_wins`], applied inside the write's own
        // critical section.
        if table.pin().get(&va).is_some() {
            return;
        }
        let win = u64::try_from(NEVER_WINDOW).unwrap_or(u64::MAX);
        let Some(hash) = hash_guest_range(mem, va, va.saturating_add(win)) else {
            return;
        };
        self.insert_rec(
            LedgerRec {
                va,
                guest_end: va.saturating_add(win),
                bytes_hash: hash,
                insn_count: 0,
                inv_gen: 0,
                never: true,
                compiled_at_opt: OptTier::Base,
                // A `Never` verdict is not a block that ran: no evidence.
                entries: 0,
            },
            OptTier::Base,
        );
    }

    fn insert_rec(&self, rec: LedgerRec, tier: OptTier) {
        let table = match tier {
            OptTier::Base => self.active_table(),
            OptTier::Speed => self.tier_table(),
        };
        let Some(table) = table else {
            return;
        };
        // ONE critical section for the whole write — the merge rule, the table
        // upsert and the append to the buffer. Splitting them is what used to
        // let two recorders of the same key disagree: the check that enforces
        // "Ready beats Never" lived in `record_never`, *before* the hash, so a
        // concurrent install could insert a Ready row in the gap and be
        // overwritten by the Never that had already decided to write. Measured
        // on a synchronised first contact, the old shape lost the Ready row in
        // 44 % of rounds (0 rows ever *missing*: the row was always there,
        // saying the opposite). See the module docs' write-wins contract.
        {
            let mut st = self.flush.lock().unwrap_or_else(|e| e.into_inner());
            let pin = table.pin();
            let old = pin.get(&rec.va).copied();
            if !Self::write_wins(old, &rec) {
                return;
            }
            // Entry evidence describes the *bytes*, so it carries forward across
            // a re-install of the same bytes and is dropped the moment they
            // change: `Ready` is re-recorded after a resync/invalidation, and the
            // document that replaces a block says nothing about whether the old
            // one was entered. `Never → Ready` carries nothing either — a `Never`
            // has no entry count to keep.
            let mut rec = rec;
            if let Some(old) = old
                && !old.never
                && old.bytes_hash == rec.bytes_hash
            {
                rec.entries = rec.entries.max(old.entries);
            }
            // Ready upserts overwrite older Never records for the same VA.
            pin.insert(rec.va, rec);
            st.pending.push(rec);
            st.dirty = true;
        }
        // Outside the lock: `flush_tick` re-takes it (and `flush_now` holds it
        // across the table snapshot); a std `Mutex` is not reentrant.
        self.flush_tick();
    }

    /// Whether `incoming` may replace `existing` for the same ledger key.
    ///
    /// This is the whole write-wins contract for one key, in one place, so
    /// [`Self::insert_rec`] is its only caller and every writer obeys it:
    ///
    /// - **`Ready` beats `Never`.** `Never` claims "these bytes cannot be
    ///   compiled"; a successful install at the same VA is direct evidence
    ///   against it, and the reverse is never true — so a `Never` may not
    ///   displace a `Ready`, whichever thread wrote first.
    /// - **Among `Ready` records, the last write wins.** A re-install is what
    ///   replaces a block after a resync or an invalidation, so its extent and
    ///   byte hash describe the bytes that were live when the surviving block
    ///   was installed. Keeping the older row would persist a hash of bytes
    ///   that no longer exist, which `probe` would then refuse anyway.
    /// - **A `Never` may replace a `Never`.** The window re-hashes under the
    ///   same rule, so the newest verdict about the current bytes wins.
    fn write_wins(existing: Option<LedgerRec>, incoming: &LedgerRec) -> bool {
        match existing {
            None => true,
            Some(old) => !(incoming.never && !old.never),
        }
    }

    /// Drop ledger records overlapping `[addr, addr+len)` (in-memory now, on
    /// disk at next flush via full rewrite) — SMC / X-loss invalidations.
    ///
    /// Both ledgers are purged: the tier ledger holds records for the same guest
    /// bytes, and a stale entry there would be served to a later `speed` run.
    /// The **append buffer is purged too**: a record queued in this window is no
    /// longer in the table, and `flush_table` folds queued records back in for
    /// any key the table does not hold — so without this the flush triggered
    /// just below would write the invalidated row straight back out (and a
    /// crash before the next flush would persist it for a whole warm boot).
    /// `clear_all` drops the buffer for the same reason.
    pub(super) fn invalidate_range(&self, addr: u64, len: usize) {
        if !self.enabled || len == 0 {
            return;
        }
        let end = addr.saturating_add(u64::try_from(len).unwrap_or(u64::MAX));
        if !self.drop_overlapping(addr, end) {
            return;
        }
        {
            let mut st = self.flush.lock().unwrap_or_else(|e| e.into_inner());
            st.pending.retain(|r| !r.overlaps(addr, end));
            st.dirty_rewrite = true;
            // Dropping a row IS a change even though nothing was appended.
            st.dirty = true;
            st.last_flush = Instant::now(); // invalidation flushes soon (below)
        }
        // Rewrite promptly (metadata files are small).
        self.flush_now(false);
    }

    /// Remove every record overlapping `[addr, end)` from the base and (when
    /// present) tier ledgers. Returns whether anything was dropped.
    fn drop_overlapping(&self, addr: u64, end: u64) -> bool {
        let Some(base) = self.active_table() else {
            return false;
        };
        let tier = self.tier_table();
        let mut dropped = false;
        for table in [Some(base), tier].into_iter().flatten() {
            let pin = table.pin();
            let doomed: Vec<u64> = pin
                .iter()
                .filter(|(_, r)| r.overlaps(addr, end))
                .map(|(&va, _)| va)
                .collect();
            dropped |= !doomed.is_empty();
            for va in &doomed {
                pin.remove(va);
            }
        }
        dropped
    }

    /// Full-clear handling.
    ///
    /// `full == true` (guest-triggered FlushInstructionCache(0) / pending-code
    /// overflow): purge the whole table AND mark the file for rewrite.
    ///
    /// `full == false` (init-time clears from `configure_fast_path` /
    /// `install_runtime_hooks`, which run BEFORE any guest execution): the
    /// ledger facts about static image bytes stay valid — every consumption
    /// is hash-validated anyway — so only records learned THIS run (pending)
    /// are dropped. This keeps a warm boot's knowledge alive through session
    /// initialization order.
    pub(super) fn clear_all(&self, full: bool) {
        if !self.enabled {
            return;
        }
        {
            let mut st = self.flush.lock().unwrap_or_else(|e| e.into_inner());
            st.pending.clear();
            if !full {
                return;
            }
            st.dirty_rewrite = true;
            st.dirty = true;
        }
        let Some(base) = self.active_table() else {
            return;
        };
        base.pin().clear();
        if let Some(tier) = self.tier_table() {
            tier.pin().clear();
        }
        self.flush_now(true);
    }

    /// Lazy flush gate: append-buffered records are written when the buffer
    /// exceeds [`APPEND_FLUSH_CAP`] or after [`FLUSH_MIN_INTERVAL`].
    fn flush_tick(&self) {
        let due = {
            let st = self.flush.lock().unwrap_or_else(|e| e.into_inner());
            st.pending.len() >= APPEND_FLUSH_CAP
                || st.dirty_rewrite
                || st.last_flush.elapsed() >= FLUSH_MIN_INTERVAL
        };
        if due {
            self.flush_now(false);
        }
    }

    /// Serialize the attached PE's ledgers to `<dir>/<ledger-key>.bin` via
    /// temp-file rename — the base ledger always, the tier ledger when the two
    /// tiers differ and something was recorded there. `force_fsync` also calls
    /// `sync_all` (the lazy-fsync policy keeps ordinary flushes unsynced).
    fn flush_now(&self, force_fsync: bool) {
        if !self.enabled {
            return;
        }
        let key = self.active_key.load(Ordering::Acquire);
        if key == 0 {
            return;
        }
        // Drain the append buffer ONCE and split it: the routing is a pure
        // function of `compiled_at_opt`, so one drain feeds both files. Draining
        // per file would hand the first call everything and starve the second.
        //
        // One writer at a time, for the whole snapshot+write: see `flush_io`.
        let _io = self.flush_io.lock().unwrap_or_else(|e| e.into_inner());
        // `dirty` is cleared *here*, inside the drain's own critical section, so
        // a write that lands after this point re-marks the state and reaches the
        // next flush; and a flush of a clean handle returns without touching the
        // disk at all.
        let (base_pending, tier_pending) = {
            let mut st = self.flush.lock().unwrap_or_else(|e| e.into_inner());
            if !st.dirty {
                return;
            }
            st.dirty = false;
            let pending = std::mem::take(&mut st.pending);
            let mut base_pending = Vec::new();
            let mut tier_pending = Vec::new();
            for r in pending {
                if r.compiled_at_opt == OptTier::Base {
                    base_pending.push(r);
                } else {
                    tier_pending.push(r);
                }
            }
            st.dirty_rewrite = false;
            (base_pending, tier_pending)
        };
        if let Some(table) = self.active_table() {
            self.flush_table(key, table, OptTier::Base, &base_pending, force_fsync);
        }
        let tier_key = self.tier_key.load(Ordering::Acquire);
        // An all-empty tier ledger is not written at all: creating an empty file
        // would materialise a second ledger for a level this process compiled
        // nothing at, and a base run must leave the other level's ledger
        // namespace alone. A non-empty one is rewritten, so an invalidation
        // flush reaches it too.
        if tier_key != 0
            && tier_key != key
            && let Some(table) = self.tier_table()
            && !(table.pin().is_empty() && tier_pending.is_empty())
        {
            self.flush_table(tier_key, table, OptTier::Speed, &tier_pending, force_fsync);
        }
    }

    /// Snapshot one ledger table (plus the matching buffered appends) and
    /// write it under `key`.
    fn flush_table(
        &self,
        key: u64,
        table: Arc<papaya::HashMap<u64, LedgerRec>>,
        tier: OptTier,
        pending: &[LedgerRec],
        force_fsync: bool,
    ) {
        let mut snapshot: Vec<DiskEntry> = {
            let pin = table.pin();
            pin.iter()
                .filter(|(_, r)| r.compiled_at_opt == tier)
                .map(|(_, r)| disk_entry(r))
                .collect()
        };
        // Pending additions may have raced the snapshot above; fold them back in
        // so a very short-lived process still persists.
        for r in pending {
            if !snapshot.iter().any(|e| e.va == r.va) {
                snapshot.push(disk_entry(r));
            }
        }
        let body = FileBody {
            wie_version: env!("CARGO_PKG_VERSION").to_string(),
            format_version: FORMAT_VERSION,
            key,
            opt_level: tier.opt_level().to_string(),
            entries: snapshot,
        };
        let path = self.file_path_for(key);
        let res = write_body(&path, &body).and_then(|()| {
            if force_fsync {
                fs::File::open(&path)
                    .and_then(|f| f.sync_all())
                    .map_err(|e| e.to_string())
            } else {
                Ok(())
            }
        });
        match res {
            Ok(()) => {
                let mut st = self.flush.lock().unwrap_or_else(|e| e.into_inner());
                st.last_flush = Instant::now();
            }
            Err(e) => {
                // Warn once, then disable persistence entirely for this
                // process (fall back to pure cold-compilation behavior).
                let mut st = self.flush.lock().unwrap_or_else(|e| e.into_inner());
                st.dirty_rewrite = false;
                if !st.warned_err {
                    st.warned_err = true;
                    tracing::warn!(
                        error = %e,
                        path = %path.display(),
                        "jit disk cache write failed — persistence disabled for this run"
                    );
                }
            }
        }
    }
}

/// Drop-flush best effort. Guard-poison `into_inner` mirrors sibling modules.
impl Drop for PersistentJitCache {
    fn drop(&mut self) {
        self.flush_now(true);
    }
}
