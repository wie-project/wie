//! What translating costs each guest session, for the `WIE_RUNTIME_PROFILE`
//! report.
//!
//! Kept beside the session and not in [`crate::VmStats`] because a guest child
//! runs on a detached thread that the end of the run does not join: its engines
//! never reach the report, so the numbers have to be readable without them.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use foldhash::HashSet;

/// Every session this process opened, in order, including the ones that ended.
static SESSIONS: Mutex<Vec<Arc<TranslationCounters>>> = Mutex::new(Vec::new());

/// Whether the counters are kept. Off, a session records nothing: the sets of
/// addresses below are only worth their memory to a profile.
pub(super) fn armed() -> bool {
    static ARMED: OnceLock<bool> = OnceLock::new();
    *ARMED.get_or_init(|| std::env::var_os("WIE_RUNTIME_PROFILE").is_some())
}

/// One session's totals over all of its engines.
#[derive(Default)]
pub(super) struct TranslationCounters {
    /// The host thread that opened the session (`wie-child-<pid>` for a child).
    name: String,
    engines: AtomicU64,
    translations: AtomicU64,
    /// Translations of an address the engine had not translated before.
    engine_first: AtomicU64,
    /// Unit addresses any engine of the session translated.
    starts: Mutex<HashSet<u64>>,
    instructions: AtomicU64,
    words: AtomicU64,
    translate_ns: AtomicU64,
    recycles: AtomicU64,
    flushes: AtomicU64,
    /// Whole-cache flushes because the engine fell behind the code-drop log.
    log_overruns: AtomicU64,
    code_drops: AtomicU64,
    /// Units asked of the store, the ones whose bytes compared equal, and the
    /// ones it had for other bytes.
    store_lookups: AtomicU64,
    store_hits: AtomicU64,
    store_mismatches: AtomicU64,
    /// The part of `translate_ns` spent on units the store had.
    store_hit_ns: AtomicU64,
}

/// Why an engine gave translations up.
#[derive(Clone, Copy)]
pub(super) enum Lost {
    Segment,
    Everything,
    LogOverrun,
}

fn add(counter: &AtomicU64, by: u64) {
    counter.fetch_add(by, Ordering::Relaxed);
}

impl TranslationCounters {
    /// Counters for a session the calling thread is opening, or `None` when no
    /// profile was asked for.
    pub(super) fn open() -> Option<Arc<Self>> {
        armed().then(|| {
            let counters = Arc::new(Self {
                name: std::thread::current().name().unwrap_or("?").to_owned(),
                ..Self::default()
            });
            crate::lock::lock_unpoisoned(&SESSIONS).push(Arc::clone(&counters));
            counters
        })
    }

    pub(super) fn engine(&self) {
        add(&self.engines, 1);
    }

    pub(super) fn translated(&self, start: u64, first: bool, instructions: usize, words: usize) {
        add(&self.translations, 1);
        add(&self.engine_first, u64::from(first));
        add(&self.instructions, instructions as u64);
        add(&self.words, words as u64);
        if first {
            crate::lock::lock_unpoisoned(&self.starts).insert(start);
        }
    }

    pub(super) fn spent(&self, ns: u64, stored: bool) {
        add(&self.translate_ns, ns);
        if stored {
            add(&self.store_hits, 1);
            add(&self.store_hit_ns, ns);
        }
    }

    /// The store was asked for a unit, and had one for other bytes.
    pub(super) fn looked_up(&self, mismatch: bool) {
        add(&self.store_lookups, 1);
        add(&self.store_mismatches, u64::from(mismatch));
    }

    pub(super) fn lost(&self, what: Lost) {
        add(
            match what {
                Lost::Segment => &self.recycles,
                Lost::Everything => &self.flushes,
                Lost::LogOverrun => &self.log_overruns,
            },
            1,
        );
    }

    pub(super) fn code_drop(&self) {
        add(&self.code_drops, 1);
    }

    fn line(&self) -> String {
        let get = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        let starts = crate::lock::lock_unpoisoned(&self.starts).len();
        format!(
            "vm session {}: engines={} translations={} engine_distinct={} distinct={starts} insns={} words={} translate_ms={:.0} recycles={} flushes={} log_overruns={} code_drops={} store_lookups={} store_hits={} store_mismatches={} store_hit_ms={:.0}",
            self.name,
            get(&self.engines),
            get(&self.translations),
            get(&self.engine_first),
            get(&self.instructions),
            get(&self.words),
            get(&self.translate_ns) as f64 / 1e6,
            get(&self.recycles),
            get(&self.flushes),
            get(&self.log_overruns),
            get(&self.code_drops),
            get(&self.store_lookups),
            get(&self.store_hits),
            get(&self.store_mismatches),
            get(&self.store_hit_ns) as f64 / 1e6,
        )
    }
}

/// One line per guest session of the process, children included.
pub(super) fn report_lines() -> Vec<String> {
    crate::lock::lock_unpoisoned(&SESSIONS)
        .iter()
        .map(|session| session.line())
        .collect()
}
