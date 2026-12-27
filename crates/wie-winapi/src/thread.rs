//! Guest thread identity and thread-local storage (MT.0–MT.3).
//!
//! WIE models a Windows process with one or more guest threads. Primary runs on
//! the session host thread; workers (MT.2+) each get a host `std::thread` and
//! serialize guest execution on the shared CPU engine.
//!
//! Design notes (Apple Silicon / soft-translate):
//! - Guest TID is independent of host pthread id.
//! - TLS **indices** are process-wide (`TlsAlloc`); **values** live on the
//!   active [`GuestThread`].
//! - Last-error is per-guest-thread on the host side ([`GuestThread::last_error`],
//!   exactly like real Windows' per-TEB storage) and in guest memory: the
//!   primary engine's GS base is the fixed [`crate::GS_BASE`] page and each
//!   worker engine is bound to its own TEB page (`CpuEngine::set_gs_base`),
//!   so GS-relative last-error accesses resolve per thread, never to one
//!   shared mirror. The `WinApiState` absorb/publish helpers keep the ACTIVE
//!   engine's TEB slot and the host slot coherent across API dispatches.

use std::cell::Cell;

use foldhash::HashMap;
use foldhash::HashMapExt;

/// Documented primary (bootstrap) guest thread id.
///
/// Matches the historical constant used by `GetCurrentThreadId` stubs and
/// micro-tests that only require a non-zero TID.
///
/// Even on purpose: a guest `SRWLOCK` word holds an exclusive owner as its bare
/// TID and spends bit 0 on [`crate::sync_obj::SRW_SHARED_BIT`], so an **odd**
/// owner would read back as a shared hold. Every TID this module hands out is
/// therefore even (see [`FIRST_WORKER_TID`] and [`ThreadState::alloc_worker`]).
pub const PRIMARY_THREAD_ID: u32 = 0x5678;

/// First guest TID allocated for workers (`CreateThread`).
///
/// Even because `0x5678 + 1` would collide with [`crate::sync_obj::
/// SRW_SHARED_BIT`] in the low bit of an `SRWLOCK` owner word: `0x5679` reads
/// back as "shared, 0x2B3C readers", so a worker holding a lock exclusively was
/// indistinguishable from readers — the corruption that pairing this constant
/// with [`ThreadState::alloc_worker`]'s `+2` stride fixes. TIDs are never
/// required to be dense or Windows-shaped by a guest, only distinct and non-zero.
pub const FIRST_WORKER_TID: u32 = 0x567A;

/// Size of the TID block one guest process owns.
///
/// TIDs are a SYSTEM-wide namespace on Windows, not a per-process one, and WIE
/// runs one child guest process per in-process session on the same VM. Two
/// sessions numbering their threads from the same base would hand the parent and
/// its child the same `GetCurrentThreadId`, and Chromium's
/// `ThreadIdNameManager` / V8's `PerIsolateThreadData` key per-thread tables on
/// that value. Each session therefore owns `[base, base + TID_SESSION_STRIDE)`:
/// enough for ~11k threads per process (the stride is consumed two at a time),
/// far past what the host-thread-per-guest-thread model can carry.
pub const TID_SESSION_STRIDE: u32 = 0x1_0000;

/// The TID block offset the process with `process_id` owns.
///
/// Zero for the root process, so the root session keeps
/// [`PRIMARY_THREAD_ID`] / [`FIRST_WORKER_TID`] verbatim. Child pids are
/// allocated monotonically (see `SyncState::alloc_child_pid`), which makes this
/// distinct for every process in a run.
#[must_use]
pub fn session_tid_base(process_id: u32) -> u32 {
    process_id
        .wrapping_sub(wie_cpu::guest_layout::ROOT_GUEST_PROCESS_ID)
        .wrapping_mul(TID_SESSION_STRIDE)
}

/// The tid the primary thread of the process with `process_id` reports.
///
/// The TID lives in [`ThreadState`] of the session, so the parent can state the
/// child's `PROCESS_INFORMATION.dwThreadId` before the child exists and be right.
#[must_use]
pub fn session_primary_tid(process_id: u32) -> u32 {
    PRIMARY_THREAD_ID.wrapping_add(session_tid_base(process_id))
}

thread_local! {
    /// Guest TID of the thread that *this host thread* is currently running.
    ///
    /// `ThreadState` lives inside the process-wide `Arc<Mutex<WinApiState>>`,
    /// so `active` is a single slot written by every guest thread's scheduler
    /// loop and read by every handler. WIE releases that mutex before running
    /// guest code (`QuantumCore::step` locks only around activation /
    /// dispatch), so two guest threads overlap: whichever loop called
    /// `activate()` last owns `active`, and a handler running on the *other*
    /// host thread would read that foreign TID. Identity must not be inferred
    /// from shared mutable state.
    ///
    /// WIE's threading is 1:1 — one host thread runs exactly one guest thread
    /// at a time — so a thread-local is the correct owner: the binding is
    /// written only by the loop that owns the guest thread and read only by
    /// that same host thread, which makes it race-free by construction with no
    /// lock on the hottest path (`GetCurrentThreadId` and friends).
    ///
    /// `UNBOUND` means "no guest thread bound on this host thread": the
    /// presenter and other non-guest host threads reach handlers that consult
    /// `current_tid()` without ever having run a quantum. Those fall back to
    /// `active`, preserving the previous behaviour.
    static BOUND_TID: Cell<u32> = const { Cell::new(UNBOUND_TID) };
}

/// Sentinel for "this host thread has no guest thread bound" (see [`BOUND_TID`]).
///
/// `0` is never a valid guest TID: [`PRIMARY_THREAD_ID`] is `0x5678` and
/// workers are allocated from [`FIRST_WORKER_TID`], so it cannot collide.
const UNBOUND_TID: u32 = 0;

/// Bind the guest TID that the calling host thread is running.
///
/// Called from the scheduler loops (`QuantumCore::step` and the primary pump)
/// immediately before each guest quantum, on the host thread that owns that
/// guest thread. This is the only writer, which is what makes [`ThreadState::
/// current_tid`] safe to read from a handler.
pub fn bind_current_tid(tid: u32) {
    BOUND_TID.with(|slot| slot.set(tid));
}

/// Clear the calling host thread's guest-TID binding.
pub fn unbind_current_tid() {
    BOUND_TID.with(|slot| slot.set(UNBOUND_TID));
}

/// Guest TID bound to the calling host thread, or [`UNBOUND_TID`] if none.
#[must_use]
pub fn bound_current_tid() -> u32 {
    BOUND_TID.with(Cell::get)
}

/// Process-wide TLS index bookkeeping + the currently scheduled guest thread.
///
/// Embedded in [`crate::WinApiState`]. Session / worker loops switch
/// [`Self::active`] when dispatching host API stops for that guest thread.
#[derive(Debug, Clone)]
pub struct ThreadState {
    /// Number of TLS indices allocated process-wide (`TlsAlloc` count).
    pub tls_index_count: u32,
    /// Thread that is currently running guest code / handling a WinAPI stop.
    pub active: GuestThread,
    /// All known guest threads (primary + workers), keyed by TID.
    ///
    /// The thread in [`Self::active`] is *moved out* of this table while it
    /// runs (`activate` swaps bodies instead of cloning them), so a reader that
    /// needs every thread's state must look at `active` plus these entries —
    /// never at this table alone. [`Self::save_active`] puts the running thread
    /// back when a caller wants a copy in the table.
    pub by_tid: HashMap<u32, GuestThread>,
    /// Impersonation tokens, keyed by the guest TID that holds them.
    ///
    /// Windows keeps the impersonation token in the thread's TEB, so it is
    /// per-thread state — but not per-*body*: a `SetThreadToken` handle can name
    /// a thread this session holds no [`GuestThread`] for (Chromium's sandbox
    /// broker applies its token to the target's primary-thread handle before the
    /// target runs, which in the parent is a detached object whose tid is the
    /// child's pid). Keying by TID keeps that round trip intact, and a tid this
    /// session never registers simply carries its entry until it exits.
    pub impersonation_tokens: HashMap<u32, u64>,
    /// Next TID for `CreateThread` (monotonic).
    pub next_tid: u32,
    /// First TID of this session's block ([`session_tid_base`]): 0 for the root
    /// session, the block offset for a guest child. [`Self::alloc_worker`]
    /// wraps back here instead of to the root's [`FIRST_WORKER_TID`].
    pub tid_base: u32,
}

impl Default for ThreadState {
    fn default() -> Self {
        Self::primary()
    }
}

impl ThreadState {
    /// Primary thread only (session bootstrap), in the ROOT process's TID block.
    #[must_use]
    pub fn primary() -> Self {
        Self::with_tid_base(0)
    }

    /// Primary thread only, for the session that owns `tid_base`.
    #[must_use]
    pub fn with_tid_base(tid_base: u32) -> Self {
        let primary = GuestThread::with_tid(PRIMARY_THREAD_ID.wrapping_add(tid_base));
        let mut by_tid = HashMap::new();
        by_tid.insert(primary.tid, primary.clone());
        Self {
            tls_index_count: 0,
            active: primary,
            by_tid,
            impersonation_tokens: HashMap::new(),
            next_tid: FIRST_WORKER_TID.wrapping_add(tid_base),
            tid_base,
        }
    }

    /// Guest TID of the calling thread.
    ///
    /// Prefers the thread-local binding established by the scheduler loop that
    /// owns this host thread ([`bind_current_tid`]) and falls back to
    /// [`Self::active`] only on host threads that never ran a quantum (the
    /// presenter, unit tests driving a bare [`ThreadState`]).
    ///
    /// Reading `active` unconditionally is wrong in the MT runtime: `active`
    /// is one slot in state shared by all guest threads, and the WinAPI mutex
    /// is released while guest code runs, so a peer thread's `activate()` can
    /// land between this thread's activation and its handler dispatch. That
    /// made `GetCurrentThreadId` report a peer's TID, which winpthreads'
    /// `pthread_mutex_unlock` compares against the mutex owner and rejects,
    /// driving the guest into its never-release spin.
    #[must_use]
    pub fn current_tid(&self) -> u32 {
        let bound = bound_current_tid();
        if bound != UNBOUND_TID {
            return bound;
        }
        self.active.tid
    }

    /// Whether `tid` names a live guest thread.
    ///
    /// Both halves are required: `activate` **moves** the running thread out of
    /// [`Self::by_tid`], so a reader that consults the table alone reports the
    /// thread that is executing right now — the one a caller is most likely to
    /// ask about (`PostThreadMessage(tid, …)` from inside that thread) — as
    /// unknown.
    #[must_use]
    pub fn contains_tid(&self, tid: u32) -> bool {
        self.active.tid == tid || self.by_tid.contains_key(&tid)
    }

    /// The token `tid` is impersonating, `None` when it runs as itself.
    #[must_use]
    pub fn impersonation_token(&self, tid: u32) -> Option<u64> {
        self.impersonation_tokens.get(&tid).copied()
    }

    /// Record `token` as `tid`'s impersonation token (`None` clears it).
    pub fn set_impersonation_token(&mut self, tid: u32, token: Option<u64>) {
        match token {
            Some(token) => {
                self.impersonation_tokens.insert(tid, token);
            }
            None => {
                self.impersonation_tokens.remove(&tid);
            }
        }
    }

    /// Number of live guest threads, the running one included.
    ///
    /// [`Self::by_tid`] holds every thread that is *not* running, so its length
    /// undercounts by one — except after [`Self::save_active`], which spills a
    /// copy of the running thread into the table without taking it out of
    /// `active`. Both shapes are counted once.
    #[must_use]
    pub fn total_threads(&self) -> usize {
        self.by_tid.len() + usize::from(!self.by_tid.contains_key(&self.active.tid))
    }

    /// Whether the running thread or any parked thread satisfies `predicate`.
    ///
    /// The projection readers that ask about *all* threads (the cursor state
    /// that composes across the process) must ask this rather than walk
    /// [`Self::by_tid`], which never holds the running thread.
    #[must_use]
    pub fn any_thread(&self, predicate: impl Fn(&GuestThread) -> bool) -> bool {
        predicate(&self.active) || self.by_tid.values().any(predicate)
    }

    /// Drop the body of a finished guest thread; returns whether one was found.
    ///
    /// A thread harvested right after it returned can still own the `active`
    /// slot, where a bare `by_tid.remove` would silently leave its state behind.
    /// The slot is reset to an empty body of the same identity instead of being
    /// removed — every reader may fall back to `active`.
    pub fn remove_tid(&mut self, tid: u32) -> bool {
        // The impersonation token dies with the thread it belongs to.
        self.impersonation_tokens.remove(&tid);
        let from_table = self.by_tid.remove(&tid).is_some();
        if self.active.tid == tid {
            self.active = GuestThread::with_tid(tid);
            return true;
        }
        from_table
    }

    /// Allocate a new worker TID and register an empty [`GuestThread`].
    ///
    /// The stride is **two**: see [`FIRST_WORKER_TID`] for why every guest TID
    /// must be even. Wrapping back to this session's first worker TID before the
    /// top of the range keeps the stride from overflowing into an odd (or zero)
    /// TID.
    pub fn alloc_worker(&mut self) -> u32 {
        let tid = self.next_tid;
        self.next_tid = self
            .next_tid
            .checked_add(2)
            .filter(|next| *next <= u32::MAX - 2)
            .unwrap_or(FIRST_WORKER_TID.wrapping_add(self.tid_base));
        let mut guest_thread = GuestThread::with_tid(tid);
        let need = usize::try_from(self.tls_index_count).unwrap_or(0);
        if guest_thread.tls_values.len() < need {
            guest_thread.tls_values.resize(need, 0);
        }
        self.by_tid.insert(tid, guest_thread);
        tid
    }

    /// Ensure `active.tls_values` can index `[0, tls_index_count)`.
    pub fn grow_active_tls_to_process_count(&mut self) {
        let need = usize::try_from(self.tls_index_count).unwrap_or(0);
        if self.active.tls_values.len() < need {
            self.active.tls_values.resize(need, 0);
        }
    }

    /// Persist `active` into `by_tid` (after host API that mutated TLS, or
    /// before parking a thread that keeps running).
    pub fn save_active(&mut self) {
        let tid = self.active.tid;
        self.by_tid.insert(tid, self.active.clone());
    }

    /// Load `tid` into `active` (before running that guest thread).
    ///
    /// The switch **moves** thread bodies: `activate` runs on every scheduling
    /// quantum, and the old `by_tid` clone + re-insert copied the thread's TLS
    /// `Vec` (a heap allocation, twice per switch — once saved, once loaded) on
    /// the hottest path in the runtime. The outgoing body is moved into its own
    /// slot and the incoming one is moved out of the table, so `active` is the
    /// only live copy of the running thread and `by_tid` holds every thread that
    /// is not running. [`Self::save_active`] remains the explicit spill for a
    /// parked thread that keeps running (a park, not a switch).
    pub fn activate(&mut self, tid: u32) {
        if self.active.tid != tid {
            // Outgoing body → its slot: a move that also drops whatever
            // snapshot `save_active` may have left in that slot.
            let outgoing = std::mem::replace(&mut self.active, GuestThread::with_tid(tid));
            self.by_tid.insert(outgoing.tid, outgoing);
            // Incoming body → `active`. A TID this session never registered
            // starts empty (it is the placeholder from above).
            if let Some(incoming) = self.by_tid.remove(&tid) {
                self.active = incoming;
            }
        }
        self.grow_active_tls_to_process_count();
    }
}

/// Per-guest-thread private state (registers live on the CPU engine / sync table).
#[derive(Debug, Clone)]
pub struct GuestThread {
    /// Guest `GetCurrentThreadId` value.
    pub tid: u32,
    /// Values for process TLS indices (`TlsGetValue` / `TlsSetValue`).
    pub tls_values: Vec<u64>,
    /// This thread's last-error value — the per-thread authoritative store.
    ///
    /// Windows keeps last-error in the per-thread TEB; `handle_get_last_error`
    /// / `handle_set_last_error` and every host handler that sets
    /// `ProcessState::last_error` operate on the ACTIVE thread through the
    /// `process.last_error` alias. The `WinApiState` absorb/publish helpers
    /// hydrate this slot from the ACTIVE engine's GS-relative TEB slot before
    /// a dispatch and publish it back (to that same per-engine slot) after —
    /// each thread's value lives in its own TEB page, never a shared mirror.
    pub last_error: u32,
    /// The cursor handle this thread last selected with `SetCursor`.
    ///
    /// `None` until the thread selects one — the window's class cursor still
    /// applies, so the pointer shows; `Some(0)` after `SetCursor(NULL)`, the
    /// documented hide (SDL2's way of hiding the pointer); `Some(hcursor)`
    /// after selecting a real cursor, which is how SDL2 restores it.
    /// `GetCursor` answers this slot, so the distinction between "never
    /// selected" and "selected NULL" has to be representable.
    pub cursor: Option<u64>,
    /// `ShowCursor`'s display counter for this thread: the pointer is
    /// displayed while it is `>= 0`. Starts at 0, the documented initial
    /// value, so the first `ShowCursor(FALSE)` (-1) hides.
    pub cursor_show_count: i32,
}

impl GuestThread {
    /// New thread with the given guest TID (the primary thread's included —
    /// see [`ThreadState::with_tid_base`], which owns the session's numbering).
    #[must_use]
    pub fn with_tid(tid: u32) -> Self {
        Self {
            tid,
            tls_values: Vec::new(),
            last_error: 0,
            cursor: None,
            cursor_show_count: 0,
        }
    }

    /// Whether this thread's cursor state asks for the pointer to be hidden:
    /// it selected no cursor with `SetCursor(NULL)`, or `ShowCursor` took its
    /// display counter below zero.
    ///
    /// The one definition of the rule — the host projection
    /// ([`crate::WinApiState::cursor_hidden`]) and the presentation layer both
    /// read it, so the two cannot disagree about what "hidden" means.
    #[must_use]
    pub fn cursor_hidden(&self) -> bool {
        matches!(self.cursor, Some(0 | crate::user32::BLANK_CURSOR_HANDLE))
            || self.cursor_show_count < 0
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::indexing_slicing, clippy::as_conversions)]
mod tests {
    use super::{
        FIRST_WORKER_TID, PRIMARY_THREAD_ID, TID_SESSION_STRIDE, ThreadState, bind_current_tid,
        session_primary_tid, session_tid_base, unbind_current_tid,
    };

    /// The regression this guards: `WinApiState` (and therefore
    /// [`ThreadState`]) is shared by every guest thread's host thread, and the
    /// WinAPI mutex is released while guest code runs. So a peer's
    /// `activate()` landing between this thread's activation and its handler
    /// dispatch must not change what `current_tid()` reports here — that is
    /// what made winpthreads' `pthread_mutex_unlock` reject the owner and spin
    /// the guest forever (the `cpp_threads.exe` hang).
    ///
    /// Deterministic: each host thread binds its own TID and then the peer
    /// deliberately re-activates the shared slot, after which both must still
    /// observe their own identity. No timing, no sleeping, no load.
    #[test]
    fn current_tid_is_per_host_thread_not_the_shared_active_slot() {
        let state = std::sync::Arc::new(std::sync::Mutex::new(ThreadState::primary()));
        let worker_tid = {
            let mut guard = state.lock().expect("state lock");
            guard.alloc_worker()
        };

        let peer = state.clone();
        let observed = std::thread::spawn(move || {
            // This host thread owns `worker_tid`.
            bind_current_tid(worker_tid);

            // A peer host thread claims the shared `active` slot — exactly
            // what the runtime does when another guest thread takes a quantum.
            {
                let mut guard = peer.lock().expect("state lock");
                guard.activate(PRIMARY_THREAD_ID);
            }

            // Identity must still be this thread's, not the slot's new owner.
            let mine = guard_current_tid(&peer);
            unbind_current_tid();
            mine
        })
        .join()
        .expect("worker thread join");

        assert_eq!(
            observed, worker_tid,
            "a host thread bound to {worker_tid:#x} must keep reporting its own TID \
             after a peer re-activated the shared `active` slot"
        );
    }

    /// Read `current_tid()` through the shared state, as a handler would.
    fn guard_current_tid(state: &std::sync::Arc<std::sync::Mutex<ThreadState>>) -> u32 {
        let guard = state.lock().expect("state lock");
        guard.current_tid()
    }

    /// With nothing bound, `current_tid()` falls back to `active` so
    /// non-guest host threads (presenter) and bare-`ThreadState` unit tests
    /// keep their previous behaviour.
    #[test]
    fn current_tid_falls_back_to_active_when_unbound() {
        unbind_current_tid();
        let mut state = ThreadState::primary();
        assert_eq!(state.current_tid(), PRIMARY_THREAD_ID);
        let worker = state.alloc_worker();
        state.activate(worker);
        assert_eq!(state.current_tid(), worker);
        unbind_current_tid();
    }

    /// Switching threads must carry each thread's TLS values, cursor state and
    /// last-error with it.
    ///
    /// The regression this guards: `activate` used to `clone` the outgoing body
    /// into `by_tid` and clone the incoming one back out — two TLS `Vec` heap
    /// allocations per quantum. It now moves the bodies, so the test pins the
    /// invariant that made the clone look safe: after a switch, the body in
    /// `active` is the *same* state the thread had when it was switched away,
    /// and the running thread is the only copy of itself.
    #[test]
    fn activate_carries_tls_and_last_error_between_threads() {
        let mut state = ThreadState::primary();
        state.tls_index_count = 2;
        state.grow_active_tls_to_process_count();
        let primary = state.active.tid;
        let worker_a = state.alloc_worker();
        let worker_b = state.alloc_worker();

        // Each thread's own TLS slots + last error.
        state.active.tls_values = vec![11, 12];
        state.active.last_error = 0xAA;

        state.activate(worker_a);
        assert_eq!(state.active.tid, worker_a);
        assert_eq!(
            state.active.tls_values,
            vec![0, 0],
            "a fresh worker starts with zeroed TLS values, sized to the process count"
        );
        state.active.tls_values = vec![21, 22];
        state.active.last_error = 0xBB;
        state.active.cursor_show_count = -1;

        state.activate(worker_b);
        assert_eq!(state.active.tls_values, vec![0, 0]);
        state.active.tls_values = vec![31, 32];
        state.active.last_error = 0xCC;

        // Every switch back restores exactly what that thread left behind.
        state.activate(primary);
        assert_eq!(state.active.tid, primary);
        assert_eq!(state.active.tls_values, vec![11, 12]);
        assert_eq!(state.active.last_error, 0xAA);

        state.activate(worker_a);
        assert_eq!(state.active.tls_values, vec![21, 22]);
        assert_eq!(state.active.last_error, 0xBB);
        assert_eq!(
            state.active.cursor_show_count, -1,
            "cursor state rides the same body"
        );

        state.activate(worker_b);
        assert_eq!(state.active.tls_values, vec![31, 32]);
        assert_eq!(state.active.last_error, 0xCC);

        // The running thread is the only copy: it is out of `by_tid` while it
        // runs, and re-activating it is a no-op rather than a reload of a stale
        // snapshot.
        assert!(
            !state.by_tid.contains_key(&worker_b),
            "the running thread is moved out of `by_tid`, not duplicated in it"
        );
        state.active.last_error = 0xDD;
        state.activate(worker_b);
        assert_eq!(
            state.active.last_error, 0xDD,
            "activating the running thread keeps its unsaved state"
        );

        // Switching away and back must not lose that mutation either.
        state.activate(primary);
        state.activate(worker_b);
        assert_eq!(state.active.last_error, 0xDD);
    }

    /// Every guest TID this module hands out is even.
    ///
    /// `SRWLOCK` spends bit 0 of its owner word on "held shared", so an odd TID
    /// would be read back as a reader count — worker 1's exclusive hold then
    /// looked shared to every peer. Pinned here because the invariant lives in
    /// the allocator, not in the lock code.
    #[test]
    fn every_allocated_tid_is_even() {
        assert_eq!(
            PRIMARY_THREAD_ID % 2,
            0,
            "the primary TID must be even for the SRW owner word"
        );
        let mut state = ThreadState::primary();
        let mut seen = Vec::new();
        for _ in 0..512 {
            let tid = state.alloc_worker();
            assert_eq!(tid % 2, 0, "worker TID {tid:#x} must be even");
            seen.push(tid);
        }
        assert_eq!(
            seen[0], 0x567A,
            "worker 1 is the first even TID past 0x5678"
        );
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), 512, "allocated TIDs are distinct");

        // The stride wraps back to the first worker instead of overflowing into
        // an odd TID (or zero).
        state.next_tid = u32::MAX - 3;
        assert_eq!(state.alloc_worker(), u32::MAX - 3);
        assert_eq!(state.next_tid, FIRST_WORKER_TID);
    }

    /// Two guest processes never number a thread the same.
    ///
    /// TIDs are a system-wide namespace on Windows and WIE runs each guest child
    /// process as its own session on the shared VM, so the root session and a
    /// child would otherwise both report `0x5678` for their primary thread —
    /// which is the value the parent also writes into the child's
    /// `PROCESS_INFORMATION.dwThreadId`.
    #[test]
    fn each_process_owns_a_distinct_tid_block() {
        let root_pid = wie_cpu::guest_layout::ROOT_GUEST_PROCESS_ID;
        let child_pid = root_pid + 1;
        assert_eq!(
            session_tid_base(root_pid),
            0,
            "the root keeps the constants"
        );
        assert_eq!(session_primary_tid(root_pid), PRIMARY_THREAD_ID);
        assert_eq!(
            session_tid_base(child_pid),
            TID_SESSION_STRIDE,
            "a child's block starts one stride up"
        );
        assert_eq!(
            session_primary_tid(child_pid),
            PRIMARY_THREAD_ID + TID_SESSION_STRIDE
        );

        let mut child = ThreadState::with_tid_base(session_tid_base(child_pid));
        let mut root = ThreadState::primary();
        let mut tids: Vec<u32> = vec![root.active.tid, child.active.tid];
        for _ in 0..64 {
            tids.push(root.alloc_worker());
            tids.push(child.alloc_worker());
        }
        let allocated = tids.len();
        tids.sort_unstable();
        tids.dedup();
        assert_eq!(tids.len(), allocated, "every allocated TID is distinct");
        assert!(tids.iter().all(|tid| tid % 2 == 0), "still all even");
    }

    /// The table alone is the wrong answer to "is this thread alive": the
    /// running thread is *moved out* of `by_tid` while it runs.
    ///
    /// The regression this guards: `PostThreadMessageW` rejected a TID it could
    /// not find in `by_tid` (`ERROR_INVALID_THREAD_ID`) and the `CreateThread`
    /// worker cap sized itself from the same length, so the thread making the
    /// call — always the one missing from the table — was reported as unknown
    /// and uncounted.
    #[test]
    fn readers_account_for_the_running_thread_that_by_tid_holds_out() {
        let mut state = ThreadState::primary();
        let primary = state.active.tid;
        let worker = state.alloc_worker();

        assert!(
            state.contains_tid(primary),
            "the running thread is a thread"
        );
        assert!(state.contains_tid(worker), "a parked worker is a thread");
        assert!(!state.contains_tid(0xDEAD), "an unknown TID is not one");
        assert_eq!(state.total_threads(), 2, "primary + one worker");

        // The running thread leaves the table but must stay known and counted.
        state.activate(worker);
        assert!(
            !state.by_tid.contains_key(&worker),
            "activation moves the running thread out of the table"
        );
        assert!(state.contains_tid(worker), "but it is still a live thread");
        assert_eq!(state.total_threads(), 2, "and is still counted");

        // `save_active` spills a copy without removing the slot: still two.
        state.save_active();
        assert_eq!(
            state.total_threads(),
            2,
            "a spilled copy of the running thread is not a second thread"
        );

        // A finished thread is dropped from whichever half holds it.
        assert!(state.remove_tid(primary), "parked primary is dropped");
        assert!(!state.contains_tid(primary));
        assert_eq!(state.total_threads(), 1);
        assert!(
            state.remove_tid(worker),
            "a finished thread that still owns `active` is dropped too"
        );
        assert!(
            state.active.tid == worker && state.active.tls_values.is_empty(),
            "the slot keeps its identity but none of the finished thread's state"
        );
    }
}
