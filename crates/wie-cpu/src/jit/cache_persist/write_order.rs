use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "wie-ledger-write-order-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _c: std::io::Result<()> = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch");
    dir
}

const PE: u64 = 0xA11C_E000_0000_0005;
const BASE: u64 = 0x0080_0000;

fn mem_with(len: usize) -> GuestMemory {
    let mut mem = GuestMemory::new();
    let size = (len + 0x2000) & !0xFFF;
    mem.map(BASE & !0xFFF, size, crate::RwxPerms::ALL)
        .expect("map");
    mem.write(BASE, &vec![0x90_u8; len]).expect("write");
    mem
}

fn rec(va: u64, end: u64, never: bool) -> LedgerRec {
    LedgerRec {
        va,
        guest_end: end,
        bytes_hash: 1,
        insn_count: if never { 0 } else { 3 },
        inv_gen: 0,
        never,
        compiled_at_opt: OptTier::Base,
        entries: 0,
    }
}

/// Concurrent flushes must not lose the ledger.
///
/// `flush_now` deliberately does not hold the bookkeeping mutex across its
/// I/O, and `write_body`'s temp path is per-process — so two flushes running
/// at once used to write the *same* temp file and the loser's `rename` failed
/// `ENOENT`, which the error path reports as "persistence disabled for this
/// run". On DOOM Retro's exit that dropped the whole ledger. With `flush_io`
/// serialising the writes, every record reaches the file and no flush fails.
#[test]
fn concurrent_flushes_all_reach_the_file() {
    const THREADS: usize = 4;
    const PER: u64 = 8;
    let dir = scratch("flush-race");
    let cache = Arc::new(PersistentJitCache::with_base_dir(dir.clone()));
    cache.attach(PE);
    let barrier = Arc::new(Barrier::new(THREADS));
    let mut handles = Vec::new();
    for t in 0..THREADS {
        let cache = Arc::clone(&cache);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            let mem = mem_with(0x4000);
            let base = BASE + 0x400 * u64::try_from(t).expect("t");
            for i in 0..PER {
                let va = base + 0x10 * i;
                cache.record_ready(&mem, va, va + 8, 3, 0);
                // Every thread flushes while the others are still recording.
                cache.test_flush();
            }
            barrier.wait();
        }));
    }
    for h in handles {
        h.join().expect("thread");
    }
    assert!(
        !cache.test_write_failed(),
        "a flush must never fail just because another one is running"
    );
    cache.test_flush();
    drop(cache);
    let want: Vec<u64> = (0..THREADS)
        .flat_map(|t| {
            let base = BASE + 0x400 * u64::try_from(t).expect("t");
            (0..PER).map(move |i| base + 0x10 * i)
        })
        .collect();
    let got = PersistentJitCache::test_disk_vas(dir.clone(), PE);
    for va in &want {
        assert!(got.contains(va), "record {va:#x} reached the file");
    }
}

/// The write-wins contract, exhaustively and without threads.
#[test]
fn ready_beats_never_and_the_last_ready_wins() {
    let ready = rec(BASE, BASE + 8, false);
    let never = rec(BASE, BASE + 32, true);
    // Into an empty key, either write is admissible.
    assert!(PersistentJitCache::write_wins(None, &ready));
    assert!(PersistentJitCache::write_wins(None, &never));
    // Never may not displace a Ready, in either arrival order.
    assert!(!PersistentJitCache::write_wins(Some(ready), &never));
    // Ready displaces Never, and a later Ready displaces an earlier one.
    assert!(PersistentJitCache::write_wins(Some(never), &ready));
    assert!(PersistentJitCache::write_wins(
        Some(rec(BASE, BASE + 4, false)),
        &ready
    ));
    // Never re-hashes over Never: the newest verdict about the bytes wins.
    assert!(PersistentJitCache::write_wins(Some(never), &never));
}

/// Ten overlapping blocks queued off one 10-byte walk — what the JIT does
/// when the guest interprets and the entry block's install loses the race —
/// must all reach the file, the entry block included, in any order.
#[test]
fn overlapping_records_in_one_window_all_reach_the_file() {
    let mem = mem_with(16);
    let order = [
        BASE + 9,
        BASE + 1,
        BASE + 5,
        BASE + 2,
        BASE + 8,
        BASE,
        BASE + 3,
        BASE + 7,
        BASE + 4,
        BASE + 6,
    ];
    let dir = scratch("overlap");
    let cache = PersistentJitCache::with_base_dir(dir.clone());
    cache.attach(PE);
    for &va in &order {
        cache.record_ready(&mem, va, BASE + 10, 1, 0);
    }
    assert_eq!(cache.test_vas().len(), 10, "all ten rows in the table");
    cache.test_flush();
    let disk = PersistentJitCache::test_disk_vas(dir.clone(), PE);
    assert_eq!(
        disk.len(),
        10,
        "flush wrote {} of 10: {disk:x?}",
        disk.len()
    );
    assert!(disk.contains(&BASE), "entry block row on disk: {disk:x?}");
    assert_eq!(
        PersistentJitCache::test_disk_probe(dir, PE, &mem, BASE),
        Some(1),
        "entry block probes clean after reload"
    );
}

/// Two instals of the *same* key in one flush window: the newest wins, and
/// the file holds exactly one row for that key.
#[test]
fn newest_ready_wins_for_a_key_written_twice_in_one_window() {
    let mem = mem_with(16);
    let dir = scratch("twice");
    {
        let cache = PersistentJitCache::with_base_dir(dir.clone());
        cache.attach(PE);
        cache.record_ready(&mem, BASE, BASE + 4, 1, 0);
        cache.record_ready(&mem, BASE, BASE + 12, 3, 0);
        cache.test_flush();
        assert_eq!(cache.test_vas(), vec![BASE], "one key, one row");
    }
    assert_eq!(
        PersistentJitCache::test_disk_probe(dir.clone(), PE, &mem, BASE),
        Some(3),
        "on-disk row carries the newest install's insn_count"
    );
    assert_eq!(PersistentJitCache::test_disk_vas(dir, PE), vec![BASE]);
}

/// The bug this module was opened for: `Ready` and `Never` for the same VA
/// reach the ledger from different threads (a worker's failure verdict for a
/// queued block against a guest thread's successful install). Whichever
/// lands last, the row must be the `Ready` one — a `Never` makes `probe`
/// report *absent*, so a lost race used to erase a block that compiles fine
/// from the next run's ledger entirely.
///
/// Synchronised two-thread first contact, so each round has exactly one
/// window. Against the pre-fix code this failed in ~44 % of rounds (0 rows
/// ever missing — the row was always there, saying the opposite), so
/// [`ROUNDS`] is two orders of magnitude more than enough.
#[test]
fn ready_beats_never_under_a_concurrent_first_contact() {
    const ROUNDS: usize = 4_000;
    let mem = Arc::new(mem_with(ROUNDS + 0x1000));
    let cache = Arc::new(PersistentJitCache::with_base_dir(scratch("race")));
    cache.attach(PE);
    let round = Arc::new(AtomicUsize::new(0));
    let wrong = Arc::new(AtomicUsize::new(0));
    let go = Arc::new(Barrier::new(3));
    let done = Arc::new(Barrier::new(3));
    let mut handles = Vec::new();
    for records_ready in [true, false] {
        let (cache, mem, round, go, done) = (
            Arc::clone(&cache),
            Arc::clone(&mem),
            Arc::clone(&round),
            Arc::clone(&go),
            Arc::clone(&done),
        );
        handles.push(std::thread::spawn(move || {
            for _ in 0..ROUNDS {
                go.wait();
                let va = BASE + round.load(Ordering::Relaxed) as u64;
                if records_ready {
                    cache.record_ready(&mem, va, va + 8, 3, 0);
                } else {
                    cache.record_never(&mem, va);
                }
                done.wait();
            }
        }));
    }
    for i in 0..ROUNDS {
        round.store(i, Ordering::Relaxed);
        go.wait(); // both writers start together
        done.wait(); // both have finished
        let va = BASE + i as u64;
        let row = cache.active_table().and_then(|t| t.pin().get(&va).copied());
        // A `Ready` was recorded for this VA in this round, so the surviving
        // row must be that `Ready` — and it must exist.
        match row {
            Some(r) if !r.never => {}
            _ => {
                wrong.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    for h in handles {
        h.join().expect("join");
    }
    assert_eq!(
        wrong.load(Ordering::Relaxed),
        0,
        "a concurrent Never verdict erased a Ready row in {} of {ROUNDS} rounds",
        wrong.load(Ordering::Relaxed)
    );
}

/// An invalidation must reach the append buffer, not only the table: the
/// flush it triggers folds queued rows back in for keys the table no longer
/// holds, so a row invalidated in the same window it was recorded in would
/// be written straight back to disk.
#[test]
fn invalidated_pending_record_is_not_written_back() {
    let mem = mem_with(16);
    let dir = scratch("tombstone");
    let cache = PersistentJitCache::with_base_dir(dir.clone());
    cache.attach(PE);
    cache.record_ready(&mem, BASE, BASE + 16, 4, 0);
    assert_eq!(cache.test_pending_len(), 1, "queued");
    // The invalidation's own flush must leave nothing on disk for this VA —
    // no second flush to clean up after it.
    cache.invalidate_range(BASE, 16);
    assert!(cache.test_vas().is_empty(), "dropped in memory");
    assert_eq!(cache.test_pending_len(), 0, "dropped from the buffer");
    let disk = PersistentJitCache::test_disk_vas(dir, PE);
    assert!(
        disk.is_empty(),
        "invalidated row written back from the append buffer: {disk:x?}"
    );
}
