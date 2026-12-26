//! Cross-process `DuplicateHandle`: the pid → session registry and the executor
//! that carries one handle across two sessions' handle tables.
//!
//! # Why the runtime owns this and not a handler
//!
//! `DuplicateHandle(hSourceProcess, hSource, hTargetProcess, …)` with either
//! process in another session has to touch TWO `WinApiState` mutexes — the
//! source's, to read what the handle names, and the target's, to insert under a
//! value that session allocates. A WinAPI handler always runs with its own
//! session's lock held (`HandlerContext` borrows the locked state), so a handler
//! that also took the peer's lock would hold two session locks at once. That is
//! precisely the shape that deadlocks when a parent and a child duplicate into
//! each other — Chromium's Mojo broker does exactly that — and no locking order
//! can fix it from inside a handler, because the handler cannot release the lock
//! it was called under.
//!
//! So the handler does the part it can: it decides whose tables are involved,
//! records a per-thread write-back slot, and returns
//! [`wie_winapi::port::WinApiControlSignal::CrossProcessDuplicateRequested`].
//! This module then runs with the caller's guard **dropped**, and takes each
//! session's lock on its own:
//!
//! 1. lock the source, describe the object, release;
//! 2. lock the target, insert it, release;
//! 3. `DUPLICATE_CLOSE_SOURCE`: lock the source again, close, release;
//! 4. lock the caller's state, record the outcome for the handler's re-entry.
//!
//! **No two session locks are ever held at once**, so there is no lock order to
//! get wrong and no cycle to break. The alternative shapes were considered and
//! rejected: a pid-ordered acquisition still deadlocks here (the caller's lock is
//! already held and cannot be released from inside the handler), and a
//! per-session pending-insert queue would hand the guest a handle value that does
//! not resolve until the target's next dispatch, i.e. a real `DuplicateHandle`
//! that briefly returns a value `WaitForSingleObject` rejects.
//!
//! # The registry
//!
//! A pid names a session only through process-wide state, so the registry is
//! process-wide: one entry per pid holding the session's shared
//! `Mutex<WinApiState>` **and** its `RwLock<GuestMemory>`. It is filled by
//! `RuntimeSession::new_with_options` — before the guest runs, because a parent
//! may duplicate into a child the instant `CreateProcessW` returns — and emptied
//! in `RuntimeSession`'s `Drop`. `Weak` rather than `Arc` because the registry
//! must never be the reason a finished session's state stays alive.
//!
//! The memory half is what makes the cross-process memory APIs possible
//! ([`complete_memory`]): each session owns its guest address space, so
//! `VirtualAllocEx(child, …)` has to allocate in the CHILD's `GuestMemory` or
//! the child never sees the bytes. Reaching it needs no session lock at all —
//! `GuestMemory` has its own lock, and `IcedCpu` is a thin wrapper over it for
//! every memory primitive — which is why a memory operation cannot deadlock
//! against the target's execution the way two handle tables could.
//!
//! The registry mutex is a leaf: it is never held while a session lock is taken,
//! and a session lock is never taken while it is held (the lookup clones the
//! `Arc` and releases). A pid that is gone — a child that exited, or one whose
//! session was never built — is `ERROR_INVALID_HANDLE`, which is Windows'
//! answer for a handle to a dead process.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};

use wie_cpu::{GuestMemory, IcedCpu};
use wie_winapi::port::{ProcessFacts, ProcessObject, RemoteMemoryOp, WinApiState};

use crate::mt_runtime::{LockWaitStats, OrderedState, lock_wait};
use crate::quantum::{QuantumCore, Step};

/// Win32 `ERROR_INVALID_HANDLE` — the source or target session is gone, or its
/// table does not know the source handle.
const ERROR_INVALID_HANDLE: u32 = 6;

/// One cross-process `DuplicateHandle`, as the handler handed it over.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CrossDuplicate {
    /// Source process pid, `None` when the source is the calling session.
    pub(crate) source_pid: Option<u32>,
    /// The handle to copy, valid in the source session's table.
    pub(crate) source_handle: u64,
    /// Target process pid, `None` when the target is the calling session.
    pub(crate) target_pid: Option<u32>,
    /// `dwDesiredAccess`; `0` means "same access as the source".
    pub(crate) desired_access: u32,
    /// `bInheritHandle` — marks the copy `HANDLE_FLAG_INHERIT` in the target.
    pub(crate) inherit: bool,
    /// `DUPLICATE_CLOSE_SOURCE` — close the source handle afterwards.
    pub(crate) close_source: bool,
}

/// One session, as the cross-process machinery reaches it.
struct SessionEntry {
    /// The session's shared WinAPI state mutex (handle tables live behind it).
    state: Weak<Mutex<WinApiState>>,
    /// The session's guest address space. `None` only for a state registered
    /// without a backend memory handle — a unit-test fixture, never a live
    /// session, which always has one.
    memory: Option<Weak<RwLock<GuestMemory>>>,
    /// The session's VM, when it runs on the translated backend. Guest code
    /// written from another session has to invalidate whatever this one
    /// translated from those bytes, and only this handle can publish that
    /// (see [`wie_cpu::vm::VmShared::publish_code_written`]).
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    vm: Option<Weak<wie_cpu::vm::VmShared>>,
}

/// pid → the session that owns it.
static SESSIONS: OnceLock<Mutex<HashMap<u32, SessionEntry>>> = OnceLock::new();

fn sessions() -> &'static Mutex<HashMap<u32, SessionEntry>> {
    SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Make a session reachable by pid for a cross-process operation.
pub(crate) fn register(
    pid: u32,
    state: &Arc<Mutex<WinApiState>>,
    memory: Option<&Arc<RwLock<GuestMemory>>>,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))] vm: Option<
        &Arc<wie_cpu::vm::VmShared>,
    >,
) {
    let mut table = sessions()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    table.insert(
        pid,
        SessionEntry {
            state: Arc::downgrade(state),
            memory: memory.map(Arc::downgrade),
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            vm: vm.map(Arc::downgrade),
        },
    );
}

/// Forget `pid`'s session (`RuntimeSession::drop`).
pub(crate) fn unregister(pid: u32) {
    let mut table = sessions()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    drop(table.remove(&pid));
}

/// The live session that owns `pid`, if any.
fn session_state(pid: u32) -> Option<Arc<Mutex<WinApiState>>> {
    let table = sessions()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    table.get(&pid)?.state.upgrade()
}

/// The live session's VM for `pid`, when it runs on the translated backend.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn session_vm(pid: u32) -> Option<Arc<wie_cpu::vm::VmShared>> {
    let table = sessions()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    table.get(&pid)?.vm.as_ref()?.upgrade()
}

/// The guest range a cross-process memory operation may have replaced code in.
///
/// A write replaces bytes; a protection change can turn code read-only or
/// writable; a free unmaps it. Allocation and the read-only operations replace
/// nothing. An empty range invalidates nothing, so it is reported as `None`.
fn written_code_range(op: RemoteMemoryOp) -> Option<(u64, u64)> {
    let (base, size) = match op {
        RemoteMemoryOp::Write { base, size, .. } => (base, size),
        RemoteMemoryOp::Protect { addr, size, .. } | RemoteMemoryOp::Free { addr, size, .. } => {
            (addr, size as u64)
        }
        RemoteMemoryOp::Alloc { .. }
        | RemoteMemoryOp::Read { .. }
        | RemoteMemoryOp::Query { .. } => return None,
    };
    (size > 0).then(|| (base, base.saturating_add(size)))
}

/// The live session's guest memory for `pid`, if any.
fn session_memory(pid: u32) -> Option<Arc<RwLock<GuestMemory>>> {
    let table = sessions()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    table.get(&pid)?.memory.as_ref()?.upgrade()
}

/// The guest pid a session's state belongs to.
fn pid_of(session: &crate::RuntimeSession) -> u32 {
    session
        .process
        .with_winapi_ref(|state| state.process.process_id)
}

/// Register a freshly built session — `RuntimeSession::new_with_options`.
///
/// Before the guest runs on purpose: a parent may duplicate a handle into a
/// child the instant `CreateProcessW` returns, which is earlier than the
/// child's first instruction — and, for the same reason, may allocate or write
/// memory in it before it executes anything. A `CREATE_SUSPENDED` child is the
/// case this exists for: Chromium's sandbox fills the child's interception
/// buffer with `VirtualAllocEx`/`WriteProcessMemory` while the child is parked
/// on its start gate (`sync_obj::StartGate`), and only then resumes it.
pub(crate) fn register_session(session: &crate::RuntimeSession) {
    let memory = session.process.guest_mem_arc();
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    let vm = session.process.shared_vm.clone();
    register(
        pid_of(session),
        &session.process.winapi_arc(),
        memory.as_ref(),
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        vm.as_ref(),
    );
}

/// Make `process` the object of `session`, with what a process list says of it.
pub(crate) fn attach_process(session: &mut crate::RuntimeSession, process: Arc<ProcessObject>) {
    let memory = session.process.guest_mem_arc();
    let image_base = session.process.config.environment.image_base;
    session.process.with_mut(|_, state| {
        let facts = ProcessFacts {
            image_path: state.main_module_path().to_owned(),
            image_base,
            parent_pid: state.process.parent_process_id,
            created: wie_winapi::port::system_time_filetime(),
            memory: memory.as_ref().map(Arc::downgrade).unwrap_or_default(),
        };
        state.scheduler().attach_own_process(process, facts);
    });
}

/// Forget a session being dropped.
pub(crate) fn unregister_session(session: &crate::RuntimeSession) {
    unregister(pid_of(session));
}

/// Resolve one side of the request: `None` pid means the calling session.
fn side(pid: Option<u32>, own: &Arc<Mutex<WinApiState>>) -> Option<Arc<Mutex<WinApiState>>> {
    match pid {
        None => Some(Arc::clone(own)),
        Some(pid) => session_state(pid),
    }
}

/// Run a cross-process `DuplicateHandle` and store its outcome for the
/// handler's re-entry.
///
/// Called by the pump's and the worker's control-signal policies with the
/// caller's state guard in hand; that guard is released before any other
/// session's lock is taken, which is the invariant this whole module exists to
/// keep.
pub(crate) fn complete_duplicate(
    core: &mut QuantumCore<'_>,
    guard: OrderedState<'_>,
    caller_tid: u32,
    request: CrossDuplicate,
) -> Step {
    let own = core.winapi_arc();
    let stats = core.lock_wait_stats();
    drop(guard);

    let source = side(request.source_pid, &own);
    let target = side(request.target_pid, &own);
    let outcome = match (source, target) {
        (Some(source), Some(target)) => duplicate(stats, &source, &target, &request),
        (missing_source, _) => {
            // A pid whose session is gone: the child exited (or its session
            // failed to build). Windows reports the same error for a handle to
            // a terminated process.
            tracing::debug!(
                source_pid = ?request.source_pid,
                target_pid = ?request.target_pid,
                source_handle = request.source_handle,
                resolved = missing_source.is_some(),
                "cross-process DuplicateHandle: peer session is gone"
            );
            Err(ERROR_INVALID_HANDLE)
        }
    };
    // One line per crossing: a multi-process guest's handle graph is otherwise
    // invisible, and a Chromium channel that arrives in the wrong process shows
    // up here before it shows up as a `ReadFile` that never completes.
    tracing::debug!(
        source_pid = ?request.source_pid,
        target_pid = ?request.target_pid,
        source_handle = request.source_handle,
        handle = ?outcome,
        close_source = request.close_source,
        "cross-process DuplicateHandle"
    );

    // Back to the caller's own state for the write-back slot. Re-activating the
    // thread is the same bookkeeping the child-spawn arm does: the lock was
    // released, so a peer may have made itself active since.
    let mut own_state = lock_wait(&own, stats);
    if own_state.active_tid() != caller_tid {
        own_state.activate_thread(caller_tid);
    }
    if !own_state
        .window_state()
        .set_cross_duplicate_result(caller_tid, outcome)
    {
        tracing::warn!(
            caller_tid,
            "cross-process DuplicateHandle finished with no pending slot"
        );
    }
    Step::Next
}

/// One cross-process memory operation, as the handler handed it over.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CrossMemory {
    /// Target process pid — never the calling session.
    pub(crate) target_pid: u32,
    /// The operation, with every caller-side VA already resolved.
    pub(crate) op: RemoteMemoryOp,
}

/// Run a cross-process memory operation against the target session and store
/// its outcome for the handler's re-entry.
///
/// The caller's `WinApiState` guard is dropped first, exactly like
/// [`complete_duplicate`] — but there is no second session lock to take: the
/// target is reached through its `RwLock<GuestMemory>`, which is the same lock
/// the target's own engine takes around a memory primitive. So the two-lock
/// hazard does not exist here, and the target keeps executing while the
/// operation runs (guest memory is designed for concurrent engines).
pub(crate) fn complete_memory(
    core: &mut QuantumCore<'_>,
    guard: OrderedState<'_>,
    caller_tid: u32,
    request: CrossMemory,
) -> Step {
    let own = core.winapi_arc();
    drop(guard);

    let outcome = match session_memory(request.target_pid) {
        Some(memory) => {
            // `IcedCpu` over the target's memory is the whole of what a memory
            // primitive needs: `virtual_alloc` / `mem_read` / `mem_write` /
            // `virtual_query` all go straight to `GuestMemory`. Borrowing the
            // target's engine would be wrong as well as impossible — its vCPU
            // belongs to the target's host thread.
            let mut target = IcedCpu::new_standalone_with_mem(memory);
            wie_winapi::port::xproc_mem::execute(&mut target, core.engine(), request.op)
        }
        // The target exited, or its session was never built. Windows reports a
        // dead process's memory operations as ERROR_INVALID_HANDLE.
        None => Err(ERROR_INVALID_HANDLE),
    };

    // The target's engines did not see this write go past them: it ran on this
    // thread, against the target's `GuestMemory`, so whatever it translated
    // from these bytes still names the old code. Only its own vCPUs may drop a
    // translation, so publish the range and let each of them catch up — and
    // kick them, because one inside a run would otherwise keep executing the
    // bytes this call replaced.
    if outcome.is_ok()
        && let Some((start, end)) = written_code_range(request.op)
    {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if let Some(vm) = session_vm(request.target_pid) {
            vm.publish_code_written(start, end);
        }
    }

    tracing::debug!(
        target_pid = request.target_pid,
        op = ?request.op,
        outcome = ?outcome,
        "cross-process memory operation"
    );

    // Back to the caller's own state for the write-back slot, re-activating the
    // thread because the lock was released across the operation. The
    // accumulator borrow starts here, not before the operation: `core.engine()`
    // borrows the executor mutably for the caller's half.
    let stats = core.lock_wait_stats();
    let mut own_state = lock_wait(&own, stats);
    if own_state.active_tid() != caller_tid {
        own_state.activate_thread(caller_tid);
    }
    if !own_state
        .window_state()
        .set_cross_memory_result(caller_tid, outcome)
    {
        tracing::warn!(
            caller_tid,
            "cross-process memory operation finished with no pending slot"
        );
    }
    Step::Next
}

/// Describe the source handle under the source's lock, insert it under the
/// target's, then honour `DUPLICATE_CLOSE_SOURCE`.
///
/// Each lock is taken and released in its own statement group, so the three
/// boundaries are visible: a future edit that holds two guards alive at once
/// would fail the debug lock-order detector (`lock_order.rs`), which is the
/// reason it exists.
fn duplicate(
    stats: &LockWaitStats,
    source: &Arc<Mutex<WinApiState>>,
    target: &Arc<Mutex<WinApiState>>,
    request: &CrossDuplicate,
) -> Result<u64, u32> {
    let described = {
        let mut source_state = lock_wait(source, stats);
        wie_winapi::port::xproc::describe(&mut source_state, request.source_handle)
    };
    let outcome = match described {
        Ok(object) => {
            let mut target_state = lock_wait(target, stats);
            wie_winapi::port::xproc::insert(
                &mut target_state,
                object,
                request.desired_access,
                request.inherit,
            )
        }
        Err(code) => Err(code),
    };
    // Windows closes the source handle whether or not the copy succeeded
    // ("this occurs regardless of any error status returned"), so the close is
    // outside the match rather than an `if outcome.is_ok()`.
    if request.close_source {
        let mut source_state = lock_wait(source, stats);
        let _closed =
            wie_winapi::port::xproc::close_source(&mut source_state, request.source_handle);
    }
    outcome
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    /// Which cross-process operations can have replaced guest code.
    ///
    /// A write or a protection change over code is the sandbox patching its
    /// child's `ntdll` stub: the bytes the child translated keep naming the old
    /// code unless the range is published. A read, an allocation and a query
    /// replace nothing, and an empty range invalidates nothing.
    #[test]
    fn only_the_operations_that_replace_bytes_name_a_code_range() {
        assert_eq!(
            written_code_range(RemoteMemoryOp::Write {
                base: 0x6103_1590,
                buffer: 0x1000,
                size: 32,
                written_va: 0,
            }),
            Some((0x6103_1590, 0x6103_15B0))
        );
        assert_eq!(
            written_code_range(RemoteMemoryOp::Protect {
                addr: 0x6103_0000,
                size: 0x1000,
                new_protect: 0x20,
                old_protect_va: 0,
            }),
            Some((0x6103_0000, 0x6103_1000))
        );
        assert_eq!(
            written_code_range(RemoteMemoryOp::Write {
                base: 0x1000,
                buffer: 0,
                size: 0,
                written_va: 0,
            }),
            None
        );
        assert_eq!(
            written_code_range(RemoteMemoryOp::Read {
                base: 0x6103_0000,
                buffer: 0x2000,
                size: 32,
                read_va: 0,
            }),
            None
        );
        assert_eq!(
            written_code_range(RemoteMemoryOp::Alloc {
                addr: 0,
                size: 0x1000,
                alloc_type: 0x3000,
                protect: 0x40,
            }),
            None
        );
    }

    /// The registry resolves a registered pid and forgets a session whose state
    /// was dropped, which is what makes a `DuplicateHandle` into an exited
    /// child `ERROR_INVALID_HANDLE` instead of a hang.
    #[test]
    fn the_registry_resolves_live_sessions_and_forgets_dead_ones() {
        let pid = 0x7000_0001;
        let state = Arc::new(Mutex::new(WinApiState::empty(0x2000, 0x10000)));
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        register(pid, &state, None, None);
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        register(pid, &state, None);
        assert!(
            session_state(pid).is_some_and(|found| Arc::ptr_eq(&found, &state)),
            "a registered pid resolves to its own state"
        );

        // A dropped session's entry must not upgrade: the registry holds a
        // Weak precisely so it cannot keep a finished session alive.
        let weak_copy = Arc::downgrade(&state);
        drop(state);
        assert!(weak_copy.upgrade().is_none());
        assert!(
            session_state(pid).is_none(),
            "a dropped session is no longer reachable by pid"
        );

        // `unregister` is the explicit path the session's Drop takes.
        let again = Arc::new(Mutex::new(WinApiState::empty(0x2000, 0x10000)));
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        register(pid, &again, None, None);
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        register(pid, &again, None);
        unregister(pid);
        assert!(session_state(pid).is_none());
    }

    /// The memory half of the entry: a pid resolves to its own address space,
    /// a drop is still `None`, and a state registered without memory (a
    /// fixture) resolves the one thing it can.
    ///
    /// This is the property `complete_memory` depends on for
    /// `VirtualAllocEx(child, …)` — an allocation in the wrong `GuestMemory` is
    /// an address the child cannot read.
    #[test]
    fn the_registry_resolves_a_sessions_guest_memory() {
        let pid = 0x7000_0003;
        let state = Arc::new(Mutex::new(WinApiState::empty(0x2000, 0x10000)));
        // A real `GuestMemory` through the public constructor: `GuestMemory::new`
        // is crate-private to `wie-cpu`.
        let memory = Arc::clone(IcedCpu::open_x86_64().guest_mem_arc());
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        register(pid, &state, Some(&memory), None);
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        register(pid, &state, Some(&memory));
        assert!(
            session_memory(pid).is_some_and(|found| Arc::ptr_eq(&found, &memory)),
            "a registered pid resolves to its own guest memory"
        );

        let weak_copy = Arc::downgrade(&memory);
        drop(memory);
        assert!(weak_copy.upgrade().is_none());
        assert!(
            session_memory(pid).is_none(),
            "a dropped session's memory is no longer reachable"
        );

        let state_only = 0x7000_0004;
        let state = Arc::new(Mutex::new(WinApiState::empty(0x2000, 0x10000)));
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        register(state_only, &state, None, None);
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        register(state_only, &state, None);
        assert!(
            session_state(state_only).is_some() && session_memory(state_only).is_none(),
            "a state-only registration resolves its state and no memory"
        );
        unregister(state_only);
    }

    /// Resolving a side of the request: `None` (the calling process) must be the
    /// caller's own state, not a lookup of some other pid.
    #[test]
    fn a_side_with_no_pid_is_the_calling_session() {
        let own = Arc::new(Mutex::new(WinApiState::empty(0x2000, 0x10000)));
        let resolved = side(None, &own).expect("the own session always resolves");
        assert!(Arc::ptr_eq(&resolved, &own));
        assert!(
            side(Some(0x7000_0002), &own).is_none(),
            "an unregistered pid resolves to nothing"
        );
    }
}
