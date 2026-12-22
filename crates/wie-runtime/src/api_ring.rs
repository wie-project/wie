//! The last few WinAPI stops per guest thread, for fault reports.
//!
//! A fault report names the RIP and the guest stack, and neither says *why*
//! the guest was there: the call that produced the bad value is usually a
//! handler that returned a plausible-looking answer a few stops earlier. The
//! guest cannot help — a compiler-emitted trap (`int3`/`ud2` past a noreturn
//! path) prints no message, and a `LOG(FATAL)` is not reached at all when the
//! trap is the crash.
//!
//! So every dispatched stop is appended to a fixed-size per-thread ring, and a
//! fault dumps it. Two properties make this affordable and safe on the hot
//! path:
//!
//! - **Recorded by fake VA only.** No formatting, no allocation, no name
//!   lookup: one `u64` store. Names are resolved when the ring is read, which
//!   happens once per fault.
//! - **Per thread.** Guest threads are 1:1 with host threads, so a
//!   `thread_local!` ring means no lock and no cross-thread contamination —
//!   `record` cannot block, and the dumped entries belong to the dying thread.
//!
//! What it does *not* see, by construction: the heap fast path
//! (`HeapAlloc`/`HeapFree`/`HeapSize`/`HeapReAlloc`), guest stubs, and the
//! accelerators — all of which run guest code without reaching the dispatcher.
//! A ring full of nothing but a `CreateFileW` therefore means "no host stop in
//! between", not "no API call".

use std::cell::RefCell;

/// How many stops the ring keeps. Deep enough to cover the short run of calls
/// that leads to a fault (a device open is ~10), shallow enough that a fault
/// report stays one screen.
const CAP: usize = 24;

thread_local! {
    /// Most recent stops for this thread, oldest first.
    static RING: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
}

/// Remember one dispatched stop by its fake-API VA.
///
/// A re-entrant dispatch on the same thread (a handler that dispatches another
/// API through the guest) would find the ring borrowed; dropping that one entry
/// is correct — the ring is a diagnostic, and a fault must not be turned into a
/// borrow panic by the diagnostic itself.
pub(crate) fn record(fake_va: u64) {
    RING.with(|ring| {
        let Ok(mut ring) = ring.try_borrow_mut() else {
            return;
        };
        if ring.len() == CAP {
            ring.remove(0);
        }
        ring.push(fake_va);
    });
}

/// The stops recorded on this thread, oldest first, resolved to
/// `library!name` where the fake VA decodes and left as `0x<va>` where it does
/// not (a COM slot or a special trampoline).
///
/// `soft` is needed for the string-dispatched stops — their fake VA carries an
/// index into that table, not a dense id — and the caller has it: benchmarks
/// and micro runs reach a fault through the same session.
#[must_use]
pub(crate) fn snapshot(soft: &crate::hooks::SoftApiTable) -> Vec<String> {
    RING.with(|ring| {
        let Ok(ring) = ring.try_borrow() else {
            return Vec::new();
        };
        ring.iter().copied().map(|va| describe(va, soft)).collect()
    })
}

/// Forget this thread's stops. Guest threads in this runtime are host threads
/// created for the run, so no caller needs this today; it exists so a test can
/// exercise `record`/`snapshot` without depending on ring state left by another
/// test that happened to run on the same nextest worker thread.
#[cfg(test)]
pub(crate) fn clear() {
    RING.with(|ring| {
        if let Ok(mut ring) = ring.try_borrow_mut() {
            ring.clear();
        }
    });
}

/// `library!name` for a fake VA the tables can name, else the raw address.
fn describe(fake_va: u64, soft: &crate::hooks::SoftApiTable) -> String {
    let name = match wie_winapi::port::decode_fake_va(fake_va) {
        Some(wie_winapi::port::FakeVa::Export(id) | wie_winapi::port::FakeVa::Alias(id)) => {
            wie_winapi::port::winapi_id_export(id)
                .map(|(library, export)| (library.to_owned(), export.to_owned()))
        }
        Some(
            wie_winapi::port::FakeVa::Unresolved(index)
            | wie_winapi::port::FakeVa::UnresolvedAlias(index),
        ) => soft
            .get(index)
            .map(|entry| (entry.library.to_string(), entry.name.to_string())),
        Some(wie_winapi::port::FakeVa::Com { .. } | wie_winapi::port::FakeVa::Special(_))
        | None => None,
    };
    match name {
        Some((library, export)) => format!("{library}!{export}"),
        None => format!("{fake_va:#x}"),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

    use super::*;

    #[test]
    fn the_ring_keeps_the_most_recent_stops_oldest_first() {
        clear();
        for va in 0..u64::try_from(CAP).unwrap() + 3 {
            record(va);
        }
        let seen = snapshot(&crate::hooks::SoftApiTable::default());
        assert_eq!(seen.len(), CAP);
        assert_eq!(seen.first().map(String::as_str), Some("0x3"));
        assert_eq!(
            seen.last().map(String::as_str),
            Some(format!("{:#x}", CAP + 2).as_str())
        );
        clear();
    }

    #[test]
    fn a_dense_fake_va_is_named_and_an_unknown_one_is_not_guessed() {
        clear();
        // Encode any dense id through the same path the session plants stops
        // with, so the name is the dispatch table's, not this test's.
        let id = wie_winapi::port::WinApiId::Kernel32Getlasterror;
        record(wie_winapi::port::encode_export(id));
        record(0);
        let seen = snapshot(&crate::hooks::SoftApiTable::default());
        assert!(
            seen[0].contains("getlasterror"),
            "expected a resolved name, got {:?}",
            seen[0]
        );
        assert_eq!(seen[1], "0x0");
        clear();
    }
}
