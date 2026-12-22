//! The last few guest VA-space changes, for fault reports.
//!
//! A `[FAULT]` line says an access was refused and, once the page state is
//! printed beside it, whether the page is `Free`, `Reserved` or `Committed` with
//! a protection that denies the access. None of that says *which* op left the
//! page that way: a page the guest released is the guest's own bug, a page it
//! committed and this runtime then decommitted is this runtime's, and the two
//! look identical from the page map alone.
//!
//! So every `VirtualAlloc` / `VirtualFree` / `VirtualProtect` appends one
//! record here, and a fault report replays the ones that named the faulting
//! page. The ring is bounded and the record is four machine words, because the
//! alternative — a per-page history — costs a map entry per commit.
//!
//! What it does *not* see: the heap fast path (`HeapAlloc` and friends move a
//! bump cursor inside the process heap and never reach `GuestMemory`), the
//! fixed regions registered at session start, and `MapViewOfFile`, which is a
//! `virtual_alloc` here but records as one. A fault on a page with no record is
//! therefore "no VA op named this page since the ring filled", not "nothing
//! ever touched it".

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

/// How many VA changes the ring keeps.
///
/// Sized to the session rather than to the fault: the interesting record is
/// usually not the last one (a page is often released long before the store
/// that faults on it), and a session's *whole* VA history is small — a real
/// guest makes a few thousand of these, so 1024 covers the ones that matter
/// while staying one 40 KiB allocation.
const CAP: usize = 1024;

/// Which VA-space call produced a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaOp {
    /// `VirtualAlloc(MEM_RESERVE)` without `MEM_COMMIT`.
    Reserve,
    /// `VirtualAlloc(MEM_COMMIT)` on an existing reservation.
    Commit,
    /// `VirtualAlloc(MEM_RESERVE | MEM_COMMIT)` in one call.
    ReserveCommit,
    /// `VirtualFree(MEM_DECOMMIT)` — pages become `Reserved` and their bytes are
    /// dropped.
    Decommit,
    /// `VirtualFree(MEM_RELEASE)` — the whole allocation and its arena go.
    Release,
    /// `VirtualProtect` on a committed range.
    Protect,
    /// A fixed region registered by session init.
    Register,
}

impl VaOp {
    #[must_use]
    fn name(self) -> &'static str {
        match self {
            Self::Reserve => "reserve",
            Self::Commit => "commit",
            Self::ReserveCommit => "reserve+commit",
            Self::Decommit => "decommit",
            Self::Release => "release",
            Self::Protect => "protect",
            Self::Register => "register",
        }
    }
}

/// One VA-space change.
#[derive(Debug, Clone, Copy)]
pub struct VaEvent {
    /// Monotonic sequence number, oldest first across the ring.
    pub seq: u64,
    /// WIE's own thread ordinal — the guest tid is not known this far down, but
    /// two records with the same ordinal are the same host thread.
    pub thread: u32,
    /// Which call made the change.
    pub op: VaOp,
    /// First byte the call named.
    pub addr: u64,
    /// Bytes the call named (already page-aligned for the ones that round).
    pub size: u64,
    /// `alloc_type`, `free_type` or the new `PAGE_*`, by `op`.
    pub flags: u32,
    /// The guest-visible result: the base for the allocating ops, `1`/`0` for
    /// the others. A refused op records too — a page that is `Reserved` because
    /// its commit *failed* is a different bug from one that was decommitted.
    pub result: u64,
}

impl VaEvent {
    /// Whether this record covered `page` (a page-aligned VA).
    #[must_use]
    pub fn covers(self, page: u64) -> bool {
        let end = self.addr.saturating_add(self.size.max(1));
        self.addr <= page && page < end
    }

    /// One line, for a fault report.
    #[must_use]
    pub fn describe(self) -> String {
        format!(
            "#{} t{} {} {:#x}+{:#x} flags={:#x} -> {:#x}",
            self.seq,
            self.thread,
            self.op.name(),
            self.addr,
            self.size,
            self.flags,
            self.result
        )
    }
}

struct Ring {
    events: VecDeque<VaEvent>,
    next_seq: u64,
}

static RING: OnceLock<Mutex<Ring>> = OnceLock::new();

fn ring() -> MutexGuard<'static, Ring> {
    RING.get_or_init(|| {
        Mutex::new(Ring {
            events: VecDeque::with_capacity(CAP),
            next_seq: 0,
        })
    })
    .lock()
    .unwrap_or_else(PoisonError::into_inner)
}

thread_local! {
    /// This host thread's ordinal in the record, stable for the thread's life.
    static THREAD_ORDINAL: u32 = next_thread_ordinal();
}

static NEXT_THREAD: AtomicU32 = AtomicU32::new(0);

fn next_thread_ordinal() -> u32 {
    NEXT_THREAD.fetch_add(1, Ordering::Relaxed)
}

/// Append one VA-space change. Called from the `GuestMemory` mutators, which
/// are the only place that knows what the page map just became.
pub(crate) fn record(op: VaOp, addr: u64, size: u64, flags: u32, result: u64) {
    let thread = THREAD_ORDINAL.with(|ordinal| *ordinal);
    let mut ring = ring();
    let seq = ring.next_seq;
    ring.next_seq = seq.saturating_add(1);
    if ring.events.len() == CAP {
        ring.events.pop_front();
    }
    ring.events.push_back(VaEvent {
        seq,
        thread,
        op,
        addr,
        size,
        flags,
        result,
    });
}

/// Every kept record that named `page`, oldest first, at most `limit` of the
/// most recent ones.
///
/// The page is what a fault report knows; replaying only the ops that covered
/// it is what makes the answer readable, because a session's ring is mostly
/// other pages' allocations by the time a fault happens.
#[must_use]
pub fn records_for_page(page: u64, limit: usize) -> Vec<VaEvent> {
    let ring = ring();
    let mut hits: Vec<VaEvent> = ring
        .events
        .iter()
        .copied()
        .filter(|event| event.covers(page))
        .collect();
    let len = hits.len();
    if len > limit {
        hits.drain(..len - limit);
    }
    hits
}

/// The `limit` most recent records, oldest first, whatever page they named.
#[must_use]
pub fn recent(limit: usize) -> Vec<VaEvent> {
    let ring = ring();
    let len = ring.events.len();
    let from = len.saturating_sub(limit);
    ring.events.iter().skip(from).copied().collect()
}

/// Forget every record. Tests only: the ring is process-global, so a test that
/// asserts on counts needs a clean slate that no other test's session shares.
#[cfg(test)]
pub(crate) fn clear() {
    let mut ring = ring();
    ring.events.clear();
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    /// A record answers for the pages the call named and no others — the query
    /// a fault report makes, since a fault knows one page and nothing else.
    #[test]
    fn records_cover_exactly_the_pages_the_call_named() {
        clear();
        record(VaOp::ReserveCommit, 0x4000_0000, 0x2000, 0, 0x4000_0000);
        record(VaOp::Protect, 0x4000_1000, 0x1000, 0x04, 1);
        record(VaOp::Release, 0x8000_0000, 0x1000, 0x8000, 1);

        let hit = records_for_page(0x4000_0000, 8);
        assert_eq!(hit.len(), 1, "only the reservation named the first page");
        assert_eq!(hit[0].op, VaOp::ReserveCommit);

        // The second page of the reservation is covered by the reservation and
        // by the protect that named it, and nothing named the page below.
        let second = records_for_page(0x4000_1000, 8);
        assert_eq!(second.len(), 2, "the reservation and the protect");
        assert_eq!(second[0].op, VaOp::ReserveCommit);
        assert_eq!(second[1].op, VaOp::Protect);
        let outside = records_for_page(0x4000_2000, 8);
        assert!(outside.is_empty(), "nothing named page three");
    }

    /// `limit` keeps the *newest* records, which is the half a fault cares
    /// about: the oldest record of a page that was re-committed a hundred times
    /// says nothing about the state the access found it in.
    #[test]
    fn a_limited_query_keeps_the_newest_records() {
        clear();
        for i in 0..8_u64 {
            record(VaOp::Decommit, 0x1000_0000, 0x1000, 0x4000, 1);
            record(VaOp::Commit, 0x1000_0000, 0x1000, 0x1000, 0x1000_0000);
            let _ = i;
        }
        let last = records_for_page(0x1000_0000, 2);
        assert_eq!(last.len(), 2);
        assert_eq!(last[0].op, VaOp::Decommit);
        assert_eq!(last[1].op, VaOp::Commit);
        assert!(last[0].seq < last[1].seq, "oldest first");
    }

    /// The ring is bounded, and what it drops is the oldest record — a fault
    /// report must never be able to say "no record" about a page whose record
    /// is still in the ring while a newer one for another page was dropped.
    #[test]
    fn the_ring_drops_its_oldest_record() {
        clear();
        for i in 0..u64::try_from(CAP).expect("cap fits u64") + 4 {
            record(VaOp::Commit, i * 0x1000, 0x1000, 0x1000, i * 0x1000);
        }
        let kept = recent(CAP * 2);
        assert_eq!(kept.len(), CAP);
        assert_eq!(
            kept.first().map(|event| event.addr),
            Some(4 * 0x1000),
            "the four records past capacity pushed the first four out"
        );
        assert!(
            records_for_page(0, 8).is_empty(),
            "the dropped page is gone"
        );
    }
}
