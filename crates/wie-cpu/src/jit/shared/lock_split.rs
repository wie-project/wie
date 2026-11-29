//! Engine-lock wait vs hold accounting (`WIE_RUNTIME_PROFILE`).
//!
//! Split out of `shared.rs` (file-size policy, ADR-002). Report-only: nothing
//! on the compile path reads this, and the numbers exist because `compile_us`
//! times the engine-mutex acquisition inside its own window, so a worker that
//! queues behind others bills queueing as compile work.

use super::super::profile::{PROFILE_BUCKETS, TimeBuckets};
use super::JitShared;
use ahash::HashMap;
use ahash::HashMapExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Engine-lock wait vs hold, keyed per engine (`WIE_RUNTIME_PROFILE`).
//
// `compile_us` and every `jit_compile_cost` bucket are timed *around* the
// compile call, which acquires `self.engine` inside it — so a worker that
// queues behind others bills its queueing as compile work. Measured on DOOM
// Retro over a fixed 40 s window (compile counts within 8 %): the per-compile
// mean is 849 us (median of three) at `WIE_JIT_WORKERS=1` and 2 952 us at 4, a
// 3.48x inflation of the metric for the same work, and the uncontended figure
// agrees with the isolated single-threaded floor for a five-instruction block
// (447 us, `pipeline::tests::compile_cost_floor_split`).
//
// `wait_us` is time waiting to acquire the engine mutex; `hold_us` is time
// holding it. Each is recorded against the owning engine's `split_id`, because a
// process can hold more than one `JitShared` (the `open_x86_64` fixtures do, and
// any second VM does) while the profile's `compile_us` is primary-engine only —
// summing engines would produce a total nothing can be compared against. The
// report pairs every engine's `wait + hold` with that same engine's own
// `bg_compile.compile_us`, so "these add up to more than the compile time they
// are supposed to be part of" is visible per row instead of being hidden by the
// sum.
// ---------------------------------------------------------------------------

/// Which `JitShared` instance was created first in this process.
pub(in crate::jit) static NEXT_SPLIT_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Default, Clone)]
pub(super) struct EngineSplit {
    pub(super) acquisitions: u64,
    pub(super) wait_us: u64,
    pub(super) hold_us: u64,
    /// This engine's own `bg_compile.compile_us`, sampled at the last record.
    compile_us: u64,
    bucket_wait_us: [u64; PROFILE_BUCKETS],
    bucket_hold_us: [u64; PROFILE_BUCKETS],
    bucket_count: [u64; PROFILE_BUCKETS],
}

static LOCK_SPLIT: OnceLock<Mutex<HashMap<u64, EngineSplit>>> = OnceLock::new();

pub(in crate::jit) fn lock_split_on() -> bool {
    super::super::diag::profile_gate_on()
}

pub(in crate::jit) fn lock_split_tally() -> &'static Mutex<HashMap<u64, EngineSplit>> {
    LOCK_SPLIT.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Record one acquisition of `engine`'s compile lock: `wait` before it was
/// granted, `compile_us` as that engine's running bg-compile total.
pub(in crate::jit) fn lock_split_note_wait(
    engine: u64,
    compile_us: u64,
    insns: u64,
    wait: Duration,
) {
    if !lock_split_on() {
        return;
    }
    let us = u64::try_from(wait.as_micros()).unwrap_or(u64::MAX);
    let i = TimeBuckets::bucket_for(insns);
    if let Ok(mut g) = lock_split_tally().lock() {
        let e = g.entry(engine).or_default();
        e.acquisitions = e.acquisitions.saturating_add(1);
        e.wait_us = e.wait_us.saturating_add(us);
        e.compile_us = compile_us;
        if let Some(b) = e.bucket_wait_us.get_mut(i) {
            *b = b.saturating_add(us);
        }
        if let Some(c) = e.bucket_count.get_mut(i) {
            *c = c.saturating_add(1);
        }
    }
}

/// Record one release of `engine`'s compile lock.
fn lock_split_note_hold(engine: u64, compile_us: u64, insns: u64, hold: Duration) {
    if !lock_split_on() {
        return;
    }
    let us = u64::try_from(hold.as_micros()).unwrap_or(u64::MAX);
    let i = TimeBuckets::bucket_for(insns);
    if let Ok(mut g) = lock_split_tally().lock() {
        let e = g.entry(engine).or_default();
        e.hold_us = e.hold_us.saturating_add(us);
        e.compile_us = compile_us;
        if let Some(b) = e.bucket_hold_us.get_mut(i) {
            *b = b.saturating_add(us);
        }
    }
}

/// RAII: charges the engine-lock hold from construction to drop, so every exit
/// path from the compile — including the early `return None` — is accounted.
pub(in crate::jit) struct LockHold<'a> {
    shared: &'a JitShared,
    insns: u64,
    start: Instant,
}

impl<'a> LockHold<'a> {
    pub(super) fn new(shared: &'a JitShared, insns: u64) -> Self {
        Self {
            shared,
            insns,
            start: Instant::now(),
        }
    }
}

impl Drop for LockHold<'_> {
    fn drop(&mut self) {
        let compile_us = self.shared.bg_compile.compile_us.load(Ordering::Relaxed);
        lock_split_note_hold(
            self.shared.split_id,
            compile_us,
            self.insns,
            self.start.elapsed(),
        );
    }
}

/// One engine's row, plus the aggregate buckets, for rendering.
#[derive(Default)]
pub(super) struct LockSplitSnapshot {
    pub(super) engines: Vec<(u64, u64, u64, u64, u64)>,
    pub(super) buckets: Vec<(u64, u64, u64, u64)>,
}

/// Render: one row per engine, then the aggregate per-bucket means.
pub(in crate::jit) fn lock_split_lines(snap: &LockSplitSnapshot) -> Vec<String> {
    if snap.engines.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for &(id, acq, wait, hold, compile_us) in &snap.engines {
        let share = if wait.saturating_add(hold) == 0 {
            0.0
        } else {
            #[expect(clippy::cast_precision_loss, reason = "report percentage only")]
            {
                100.0 * (wait as f64) / (wait.saturating_add(hold) as f64)
            }
        };
        // The self-check: `wait + hold` is a subset of this engine's own
        // `compile_us` (which also contains the pre-lock work), so anything
        // else means the two are measuring different sets and the row must
        // say so rather than be quietly compared.
        let span = wait.saturating_add(hold);
        let consistent = if compile_us == 0 {
            "n/a"
        } else if span <= compile_us {
            "yes"
        } else {
            "NO"
        };
        out.push(format!(
            "[wie] jit_compile_lock: engine {id}: acquisitions={acq} wait_us={wait} \
             hold_us={hold} (per acquisition wait={} us hold={} us, wait_share={share:.1}%) \
             engine_compile_us={compile_us} subset_of_compile_us={consistent}",
            wait.checked_div(acq).unwrap_or(0),
            hold.checked_div(acq).unwrap_or(0)
        ));
    }
    let mut rows: Vec<String> = snap
        .buckets
        .iter()
        .filter(|(_, _, _, count)| *count > 0)
        .map(|(lo, bw, bh, count)| {
            format!(
                "[wie] jit_compile_lock:   insns>={lo}: wait={bw} us hold={bh} us n={count} \
                 (mean wait={} hold={})",
                bw.checked_div(*count).unwrap_or(0),
                bh.checked_div(*count).unwrap_or(0)
            )
        })
        .collect();
    out.append(&mut rows);
    out
}

/// The engine-lock split as report lines; empty when nothing was recorded.
pub(in crate::jit) fn lock_split_report_lines() -> Vec<String> {
    if !lock_split_on() {
        return Vec::new();
    }
    let Some(tally) = LOCK_SPLIT.get() else {
        return Vec::new();
    };
    let Ok(g) = tally.lock() else {
        return Vec::new();
    };
    let mut engines: Vec<(u64, u64, u64, u64, u64)> = g
        .iter()
        .map(|(id, e)| (*id, e.acquisitions, e.wait_us, e.hold_us, e.compile_us))
        .collect();
    engines.sort_unstable_by_key(|r| r.0);
    let mut buckets = Vec::new();
    for i in 0..PROFILE_BUCKETS {
        let mut wait = 0_u64;
        let mut hold = 0_u64;
        let mut count = 0_u64;
        for e in g.values() {
            wait = wait.saturating_add(e.bucket_wait_us.get(i).copied().unwrap_or(0));
            hold = hold.saturating_add(e.bucket_hold_us.get(i).copied().unwrap_or(0));
            count = count.saturating_add(e.bucket_count.get(i).copied().unwrap_or(0));
        }
        buckets.push((1_u64 << i, wait, hold, count));
    }
    lock_split_lines(&LockSplitSnapshot { engines, buckets })
}
