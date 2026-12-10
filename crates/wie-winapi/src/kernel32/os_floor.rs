//! Host OS floor primitives in `KERNEL32.dll`:
//! * I/O Completion Ports (IOCP) & Overlapped I/O (`CreateIoCompletionPort`,
//!   `PostQueuedCompletionStatus`, `GetQueuedCompletionStatus(Ex)`, `CancelIo(Ex)`,
//!   `GetOverlappedResult(Ex)`)
//! * Named Pipes (`CreateNamedPipeW/A`, `ConnectNamedPipe`, `DisconnectNamedPipe`,
//!   `WaitNamedPipeW/A`, `SetNamedPipeHandleState`, `PeekNamedPipe`, `GetNamedPipeInfo`,
//!   `GetNamedPipeHandleStateW`, `CallNamedPipeW/A`, `TransactNamedPipe`) over
//!   in-process duplex rings wired into `CreateFileW/A` / `ReadFile` /
//!   `WriteFile` / `FlushFileBuffers` / `CloseHandle`
//! * Vista+ Threadpool (`CreateThreadpool*`, `SubmitThreadpoolWork`,
//!   `QueueUserWorkItem`, `RegisterWaitForSingleObject`, …) with real guest
//!   callback dispatch on guest worker threads
//! * Job Objects (`CreateJobObjectW/A`, `OpenJobObjectW/A`, `AssignProcessToJobObject`,
//!   `SetInformationJobObject`, `QueryInformationJobObject`, `TerminateJobObject`,
//!   `IsProcessInJob`)
//!
//! All state lives in [`OsFloorState`] inside `DllStateMap` (`DllId::OsFloor`),
//! pure Rust with zero `unsafe`.
//!
//! # How pipes work
//!
//! A pipe **name** owns one or more [`PipeInstance`]s; each instance pairs one
//! server end (the `CreateNamedPipeW` handle) with one client end (the
//! `CreateFileW("\\\\.\\pipe\\…")` handle). Data crosses through two
//! [`PipeRing`]s — client→server and server→client — sized from the buffer
//! arguments.
//!
//! Blocking is cooperative, using the mechanism the directory-watch surface
//! already established: when a read has nothing to take (or a write does not
//! fit) the handler returns [`crate::WinApiControlSignal::HostPark`] with
//! [`crate::HostParkReason::PthreadWait`]. The runtime drops the process locks
//! for ~1 ms and re-dispatches the same fake API stop, so the handler re-enters
//! with its original arguments, re-reads the shared ring, and finds whatever the
//! peer guest thread wrote meanwhile. Nothing inside a handler ever blocks while
//! holding the `WinApiState` lock.
//!
//! # How the threadpool works
//!
//! Posted work runs on **guest threads** — the ones `CreateThread` starts. A
//! dispatch becomes a `ThreadContext` whose argument registers are filled from
//! the callback ABI plus a [`crate::PendingSpawn`], which the session's existing
//! drain turns into a host thread with its own TEB and stack. When the callback
//! returns the thread exits, and `WinApiState::finish_thread_object` tells
//! [`TpRuntime`] the callback completed — which is exactly what the
//! `WaitForThreadpool…Callbacks` / `TpWaitFor…Callbacks` waits observe.
//!
//! Dispatch is driven from two places, without re-architecting the runtime:
//! [`poll_threadpool`] (called from the session's spawn drain every quantum, so
//! timers and wait-handle callbacks fire on the clock) and the posting handlers
//! themselves (so a `SubmitThreadpoolWork` starts its worker immediately when a
//! slot is free).

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use ahash::{HashMap, HashMapExt, HashSet, HashSetExt};
use anyhow::Result;

use crate::guest_memory::{read_u32, read_u64, write_u32, write_u64};
use crate::kernel32::{low_u32, read_ansi_string_from_cpu, read_wide_string_from_cpu};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};
use wie_cpu::CpuEngine;

const INVALID_HANDLE_VALUE: u64 = u64::MAX;
const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_ACCESS_DENIED: u32 = 5;
const ERROR_INVALID_HANDLE: u32 = 6;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_BROKEN_PIPE: u32 = 109;
const ERROR_PIPE_BUSY: u32 = 231;
const ERROR_NO_DATA: u32 = 232;
const ERROR_PIPE_NOT_CONNECTED: u32 = 233;
const ERROR_MORE_DATA: u32 = 234;
const ERROR_PIPE_CONNECTED: u32 = 535;
const WAIT_TIMEOUT: u32 = 258;

const FIRST_OS_FLOOR_HANDLE: u64 = 0x5700_0001;

// Named-pipe request bits (winbase.h).
const PIPE_ACCESS_INBOUND: u32 = 0x0000_0001;
const PIPE_ACCESS_OUTBOUND: u32 = 0x0000_0002;
const PIPE_TYPE_MESSAGE: u32 = 0x0000_0004;
const PIPE_READMODE_MESSAGE: u32 = 0x0000_0002;
const PIPE_NOWAIT: u32 = 0x0000_0001;
const PIPE_UNLIMITED_INSTANCES: u32 = 255;

/// Capacity a pipe falls back to when the guest asks for an unbounded (0)
/// buffer, and the ceiling any request is clamped to.
const DEFAULT_PIPE_BUFFER: usize = 4096;
const MAX_PIPE_BUFFER: usize = 1 << 20;

/// How many threadpool callbacks may run at once.
///
/// A real threadpool sizes itself from the machine; WIE caps it so a guest that
/// posts a thousand work items gets a bounded number of guest threads instead of
/// a thousand. Four covers the producer/consumer shapes that appear in practice
/// and leaves room under `DEFAULT_MT_MAX_THREADS`.
const TP_MAX_CONCURRENT_CALLBACKS: u32 = 4;

/// `TP_CALLBACK_INSTANCE` handed to every callback WIE dispatches.
///
/// The guest may pass it back to `CallbackMayRunLong` and friends, which are
/// accepted and ignored, so any non-zero value serves.
const TP_CALLBACK_INSTANCE: u64 = 0x01D0_0001;

#[derive(Debug, Clone, Copy)]
struct CompletionPacket {
    bytes: u32,
    key: u64,
    overlapped: u64,
}

/// One completion port: its packet queue and the wake parked dequeue calls wait
/// on.
///
/// The two are inseparable — a packet is only useful to a thread that is parked
/// on *this* port's generation — so they live in one record instead of a queue
/// table plus a wake table keyed by the same handle.
#[derive(Debug, Default)]
struct IocpPort {
    packets: VecDeque<CompletionPacket>,
    wake: Arc<IocpWake>,
}

/// Wake generation for one I/O completion port.
///
/// Lost-wakeup safe by construction: a `GetQueuedCompletionStatus` handler
/// samples [`Self::generation`] **while still holding the WinAPI lock**, then
/// parks outside it, so a `PostQueuedCompletionStatus` that lands in between
/// bumps the generation and the park's first check sees the difference. The
/// generation, not the queue, is the signal: the packet itself is re-read from
/// the shared table after the wake, and a wake that arrives before every waiter
/// has parked still wakes all of them.
#[derive(Debug, Default)]
pub struct IocpWake {
    generation: Mutex<u64>,
    cv: Condvar,
}

impl IocpWake {
    /// Current generation — sample it before dropping the WinAPI lock.
    #[must_use]
    pub fn generation(&self) -> u64 {
        *self.generation.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Announce a packet: bump the generation and wake every parked dequeue.
    ///
    /// `notify_all`, not `notify_one`: one posted packet may be taken by any
    /// parked thread, and the ones that wake to an empty queue must re-park
    /// rather than wait for a generation that has already moved on.
    pub fn post(&self) {
        let mut current = self.generation.lock().unwrap_or_else(|e| e.into_inner());
        *current = current.wrapping_add(1);
        drop(current);
        self.cv.notify_all();
    }

    /// Block outside the WinAPI lock until a packet is posted, `timeout_ms`
    /// elapses, or `poll_dying()` returns `true`.
    ///
    /// Same shape as [`crate::sync_obj::CvWaitQueue::wait`]: an `INFINITE` park
    /// is sliced into 50 ms naps so a dying process and the runtime's spawn
    /// drain are observed without the caller holding any process lock, and the
    /// generation is re-checked under the mutex before every sleep so no wakeup
    /// can be lost between the check and the park.
    ///
    /// Returns `true` if woken by a post, `false` on timeout or teardown.
    pub fn wait(
        &self,
        observed_gen: u64,
        timeout_ms: u32,
        mut poll_dying: impl FnMut() -> bool,
    ) -> bool {
        let deadline = (timeout_ms != crate::INFINITE)
            .then(|| Instant::now() + Duration::from_millis(u64::from(timeout_ms)));
        let mut current = self.generation.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if *current != observed_gen {
                return true;
            }
            // Drop the inner mutex before calling `poll_dying` (which may lock
            // the WinAPI mutex) to keep lock ordering strictly one-way.
            drop(current);
            if poll_dying() {
                return false;
            }
            let slice = match deadline {
                Some(end) => {
                    let now = Instant::now();
                    if now >= end {
                        return false;
                    }
                    (end - now).min(Duration::from_millis(50))
                }
                None => Duration::from_millis(50),
            };
            current = self.generation.lock().unwrap_or_else(|e| e.into_inner());
            if *current != observed_gen {
                return true;
            }
            let (next, _) = self
                .cv
                .wait_timeout(current, slice)
                .unwrap_or_else(|e| e.into_inner());
            current = next;
        }
    }
}

/// A `GetQueuedCompletionStatus(Ex)` call parked on an empty port.
///
/// Keyed by guest TID because the handler re-enters on the same thread with its
/// original arguments: the port, the output pointers and the timeout all arrive
/// again, so only what the *park* learned has to be carried — whether it ended
/// in a timeout, and how many entries the `Ex` form may take.
#[derive(Debug, Clone, Copy)]
struct PendingIocpPark {
    /// Entries the caller can accept: `1` for the singular form, `ulCount` for
    /// the `Ex` form.
    max_entries: usize,
    /// The park ended on its deadline, so an empty queue is `WAIT_TIMEOUT`
    /// rather than another park.
    timed_out: bool,
}

#[derive(Debug, Default)]
struct JobObject {
    processes: HashSet<u64>,
    limit_info: Vec<u8>,
}

// ── Named-pipe model ────────────────────────────────────────────────────────

/// FIFO of written chunks feeding one direction of a pipe.
///
/// A **byte-mode** pipe concatenates everything written (reads take what fits),
/// so chunk boundaries are irrelevant. A **message-mode** pipe keeps them: one
/// read returns exactly one chunk, and a short destination buffer reports
/// `ERROR_MORE_DATA` with the remainder still at the head of the queue — the
/// continuation Windows documents.
#[derive(Debug)]
struct PipeRing {
    chunks: VecDeque<Vec<u8>>,
    len: usize,
    capacity: usize,
}

impl PipeRing {
    fn new(capacity: usize) -> Self {
        Self {
            chunks: VecDeque::new(),
            len: 0,
            capacity,
        }
    }

    /// Free bytes.
    fn space(&self) -> usize {
        self.capacity.saturating_sub(self.len)
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Bytes of the head chunk (the next message), `0` when empty.
    fn head_len(&self) -> usize {
        self.chunks.front().map_or(0, Vec::len)
    }

    /// Append one chunk. `false` when it does not fit — a blocking pipe write is
    /// all-or-nothing, so the caller parks and retries rather than splitting.
    fn try_push(&mut self, data: &[u8]) -> bool {
        if data.len() > self.space() {
            return false;
        }
        if !data.is_empty() {
            self.chunks.push_back(data.to_vec());
            self.len = self.len.saturating_add(data.len());
        }
        true
    }

    /// Take as much as fits, honouring chunk order. Returns the byte count.
    fn read_bytes_into(&mut self, dst: &mut [u8]) -> usize {
        let mut total = 0;
        while total < dst.len() {
            let Some(front) = self.chunks.front_mut() else {
                break;
            };
            let take = front.len().min(dst.len().saturating_sub(total));
            if let (Some(target), Some(source)) = (
                dst.get_mut(total..total.saturating_add(take)),
                front.get(..take),
            ) {
                target.copy_from_slice(source);
            }
            total = total.saturating_add(take);
            if take == front.len() {
                drop(self.chunks.pop_front());
            } else {
                drop(front.drain(..take));
            }
            self.len = self.len.saturating_sub(take);
        }
        total
    }

    /// Take one message. Returns `(bytes_copied, truncated)`; a truncated read
    /// leaves the remainder as the new head so the guest can continue, and the
    /// caller reports `ERROR_MORE_DATA`.
    fn read_message_into(&mut self, dst: &mut [u8]) -> (usize, bool) {
        let Some(front) = self.chunks.pop_front() else {
            return (0, false);
        };
        self.len = self.len.saturating_sub(front.len());
        let take = front.len().min(dst.len());
        if let (Some(target), Some(source)) = (dst.get_mut(..take), front.get(..take)) {
            target.copy_from_slice(source);
        }
        if take < front.len() {
            let rest = front.get(take..).unwrap_or_default().to_vec();
            self.len = self.len.saturating_add(rest.len());
            self.chunks.push_front(rest);
            return (take, true);
        }
        (take, false)
    }

    /// Copy up to `take` leading bytes without consuming them.
    fn peek_prefix(&self, take: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(take.min(self.len));
        for chunk in &self.chunks {
            if out.len() >= take {
                break;
            }
            let want = take.saturating_sub(out.len()).min(chunk.len());
            out.extend_from_slice(chunk.get(..want).unwrap_or_default());
        }
        out
    }
}

/// One pipe instance: a server end and (once connected) one client end.
#[derive(Debug)]
struct PipeInstance {
    name: String,
    /// Client → server bytes.
    to_server: PipeRing,
    /// Server → client bytes.
    to_client: PipeRing,
    /// A client end is attached and has not disconnected.
    connected: bool,
    /// The server end was closed; clients see `ERROR_BROKEN_PIPE`.
    server_closed: bool,
    /// Message mode, from `PIPE_TYPE_MESSAGE`.
    byte_mode: bool,
    max_instances: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PipeEnd {
    Server,
    Client,
}

/// What a pipe handle is: which instance, which end, and the per-handle state
/// `SetNamedPipeHandleState` writes.
#[derive(Debug, Clone, Copy)]
struct PipeHandleRecord {
    instance: u64,
    end: PipeEnd,
    nowait: bool,
    read_mode_byte: bool,
}

/// Progress of a `TransactNamedPipe` / `CallNamedPipe` call.
///
/// Both write before they read, and a blocking call re-enters the handler with
/// its original arguments, so the write half must not repeat. Keyed by guest TID
/// because the re-entry happens on the same thread.
#[derive(Debug, Clone, Copy)]
struct PendingTransact {
    handle: u64,
    written: bool,
    /// `CallNamedPipe` opened this end and closes it when done.
    owned: bool,
}

// ── Threadpool model ────────────────────────────────────────────────────────

/// Which threadpool surface a callback belongs to.
///
/// Selects where the per-object counters live and what the callback receives.
/// `Simple` covers the callbacks with no guest-visible object; `RegisterWait` is
/// `RegisterWaitForSingleObject`'s `(lpParameter, TimerOrWaitFired)` ABI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TpKind {
    Work,
    Timer,
    Wait,
    Simple,
    RegisterWait,
}

#[derive(Debug, Default)]
struct TpWork {
    callback: u64,
    parameter: u64,
    /// Posted, not yet started.
    queued: u32,
    /// Started, not yet returned.
    running: u32,
}

#[derive(Debug, Default)]
struct TpTimer {
    callback: u64,
    parameter: u64,
    /// Absolute fire time; `None` = disarmed.
    due: Option<Instant>,
    period_ms: u32,
    running: u32,
}

#[derive(Debug, Default)]
struct TpWait {
    callback: u64,
    parameter: u64,
    /// Kernel handle waited on; `0` = disarmed.
    target: u64,
    /// Deadline for the current arm; `None` = `INFINITE`.
    deadline: Option<Instant>,
    armed: bool,
    /// `RegisterWaitForSingleObject` without `WT_EXECUTEONLYONCE` re-arms.
    rearm: bool,
    timeout_ms: u32,
    /// Distinguishes `RegisterWaitForSingleObject`'s two-argument ABI from
    /// `PTP_WAIT_CALLBACK`'s four-argument one.
    register_wait: bool,
    running: u32,
}

/// A callback with no object behind it (`TpSimpleTryPost`,
/// `TrySubmitThreadpoolCallback`, `QueueUserWorkItem`).
#[derive(Debug, Default)]
struct TpSimple {
    callback: u64,
    parameter: u64,
    queued: u32,
    running: u32,
    /// `QueueUserWorkItem` passes the context in RCX, not a callback instance.
    queue_user_work: bool,
}

/// One callback ready to start on a guest thread.
#[derive(Debug, Clone, Copy)]
struct TpDispatch {
    kind: TpKind,
    /// The object handle.
    object: u64,
    callback: u64,
    /// The Win64 argument registers for this ABI.
    args: [u64; 4],
}

impl TpDispatch {
    fn entry_args(self) -> crate::kernel32::process_thread::GuestEntryArgs {
        crate::kernel32::process_thread::GuestEntryArgs {
            rcx: self.args.first().copied().unwrap_or(0),
            rdx: self.args.get(1).copied().unwrap_or(0),
            r8: self.args.get(2).copied().unwrap_or(0),
            r9: self.args.get(3).copied().unwrap_or(0),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct RunningCallback {
    kind: TpKind,
    object: u64,
}

/// The threadpool's live state.
///
/// Behind an `Arc<Mutex<…>>` rather than a plain field because the completion
/// event arrives through `WinApiState::finish_thread_object`, which holds only
/// `&WinApiState` — the one threadpool write that is not on a handler path.
#[derive(Debug)]
pub(crate) struct TpRuntime {
    works: HashMap<u64, TpWork>,
    timers: HashMap<u64, TpTimer>,
    waits: HashMap<u64, TpWait>,
    simples: HashMap<u64, TpSimple>,
    /// Guest TID → the object whose callback that thread is running.
    running: HashMap<u32, RunningCallback>,
    /// TIDs whose callback returned, waiting for the session to reap them.
    finished: Vec<u32>,
    /// Callback threads issued and not yet returned (bounds the concurrency).
    live: u32,
    /// Handle source for guest-visible threadpool objects.
    next_handle: u64,
}

impl Default for TpRuntime {
    fn default() -> Self {
        Self {
            works: HashMap::new(),
            timers: HashMap::new(),
            waits: HashMap::new(),
            simples: HashMap::new(),
            running: HashMap::new(),
            finished: Vec::new(),
            live: 0,
            next_handle: FIRST_OS_FLOOR_HANDLE,
        }
    }
}

impl TpRuntime {
    fn alloc(&mut self) -> u64 {
        let handle = self.next_handle;
        self.next_handle = handle.saturating_add(1);
        handle
    }

    /// Record that `tid` started `dispatch`.
    fn note_started(&mut self, tid: u32, dispatch: TpDispatch) {
        let _previous = self.running.insert(
            tid,
            RunningCallback {
                kind: dispatch.kind,
                object: dispatch.object,
            },
        );
    }

    /// Undo a dispatch that could not be started (no free slot, or the session
    /// refused the thread): the work goes back to its queue.
    fn requeue(&mut self, dispatch: TpDispatch) {
        self.live = self.live.saturating_sub(1);
        match dispatch.kind {
            TpKind::Work => {
                if let Some(work) = self.works.get_mut(&dispatch.object) {
                    work.queued = work.queued.saturating_add(1);
                }
            }
            TpKind::Simple => {
                if let Some(simple) = self.simples.get_mut(&dispatch.object) {
                    simple.queued = simple.queued.saturating_add(1);
                }
            }
            // A timer re-arms for "now": the callback the guest asked for runs on
            // the next poll instead of being lost.
            TpKind::Timer => {
                if let Some(timer) = self.timers.get_mut(&dispatch.object) {
                    timer.due = Some(Instant::now());
                }
            }
            TpKind::Wait | TpKind::RegisterWait => {
                if let Some(wait) = self.waits.get_mut(&dispatch.object) {
                    wait.armed = true;
                }
            }
        }
    }

    /// A callback thread returned.
    fn complete(&mut self, tid: u32) {
        let Some(running) = self.running.remove(&tid) else {
            return;
        };
        self.live = self.live.saturating_sub(1);
        self.finished.push(tid);
        match running.kind {
            TpKind::Work => {
                if let Some(work) = self.works.get_mut(&running.object) {
                    work.running = work.running.saturating_sub(1);
                }
            }
            TpKind::Timer => {
                if let Some(timer) = self.timers.get_mut(&running.object) {
                    timer.running = timer.running.saturating_sub(1);
                }
            }
            TpKind::Wait | TpKind::RegisterWait => {
                if let Some(wait) = self.waits.get_mut(&running.object) {
                    wait.running = wait.running.saturating_sub(1);
                }
            }
            TpKind::Simple => {
                if let Some(simple) = self.simples.get_mut(&running.object) {
                    simple.running = simple.running.saturating_sub(1);
                    if simple.queued == 0 && simple.running == 0 {
                        let _removed = self.simples.remove(&running.object);
                    }
                }
            }
        }
    }

    fn take_finished(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.finished)
    }

    /// Handles armed waits are watching, so the caller can resolve them against
    /// the kernel-object table without this struct seeing it.
    fn wait_targets(&self) -> Vec<u64> {
        self.waits
            .values()
            .filter(|wait| wait.armed && wait.target != 0)
            .map(|wait| wait.target)
            .collect()
    }

    /// Callbacks that are due now, up to the concurrency cap.
    ///
    /// `signaled` holds the wait targets the caller already observed as
    /// signalled — resolving a kernel handle needs the object table, which this
    /// struct cannot see.
    fn take_due_dispatches(&mut self, now: Instant, signaled: &HashSet<u64>) -> Vec<TpDispatch> {
        let mut out = Vec::new();
        let mut budget = TP_MAX_CONCURRENT_CALLBACKS.saturating_sub(self.live);

        for (&handle, work) in self.works.iter_mut() {
            if budget == 0 {
                break;
            }
            if work.queued == 0 {
                continue;
            }
            work.queued = work.queued.saturating_sub(1);
            work.running = work.running.saturating_add(1);
            out.push(TpDispatch {
                kind: TpKind::Work,
                object: handle,
                callback: work.callback,
                args: [TP_CALLBACK_INSTANCE, work.parameter, handle, 0],
            });
            budget = budget.saturating_sub(1);
        }

        for (&handle, simple) in self.simples.iter_mut() {
            if budget == 0 {
                break;
            }
            if simple.queued == 0 {
                continue;
            }
            simple.queued = simple.queued.saturating_sub(1);
            simple.running = simple.running.saturating_add(1);
            let args = if simple.queue_user_work {
                [simple.parameter, 0, 0, 0]
            } else {
                [TP_CALLBACK_INSTANCE, simple.parameter, 0, 0]
            };
            out.push(TpDispatch {
                kind: TpKind::Simple,
                object: handle,
                callback: simple.callback,
                args,
            });
            budget = budget.saturating_sub(1);
        }

        for (&handle, timer) in self.timers.iter_mut() {
            if budget == 0 {
                break;
            }
            let Some(due) = timer.due else {
                continue;
            };
            if due > now {
                continue;
            }
            timer.running = timer.running.saturating_add(1);
            timer.due = if timer.period_ms > 0 {
                Some(
                    now.checked_add(Duration::from_millis(u64::from(timer.period_ms)))
                        .unwrap_or(now),
                )
            } else {
                None
            };
            out.push(TpDispatch {
                kind: TpKind::Timer,
                object: handle,
                callback: timer.callback,
                args: [TP_CALLBACK_INSTANCE, timer.parameter, handle, 0],
            });
            budget = budget.saturating_sub(1);
        }

        for (&handle, wait) in self.waits.iter_mut() {
            if budget == 0 {
                break;
            }
            if !wait.armed || wait.target == 0 {
                continue;
            }
            let fired = if signaled.contains(&wait.target) {
                crate::WAIT_OBJECT_0
            } else if wait.deadline.is_some_and(|deadline| deadline <= now) {
                WAIT_TIMEOUT
            } else {
                continue;
            };
            wait.running = wait.running.saturating_add(1);
            // `TpSetWait` / `SetThreadpoolWait` are one-shot: the guest re-arms
            // explicitly. `RegisterWaitForSingleObject` re-arms unless
            // `WT_EXECUTEONLYONCE` was asked for.
            if wait.rearm {
                wait.deadline = arm_deadline(wait.timeout_ms);
            } else {
                wait.armed = false;
                wait.deadline = None;
            }
            let args = if wait.register_wait {
                [wait.parameter, u64::from(fired == WAIT_TIMEOUT), 0, 0]
            } else {
                [
                    TP_CALLBACK_INSTANCE,
                    wait.parameter,
                    handle,
                    u64::from(fired),
                ]
            };
            out.push(TpDispatch {
                kind: if wait.register_wait {
                    TpKind::RegisterWait
                } else {
                    TpKind::Wait
                },
                object: handle,
                callback: wait.callback,
                args,
            });
            budget = budget.saturating_sub(1);
        }

        self.live = self
            .live
            .saturating_add(u32::try_from(out.len()).unwrap_or(0));
        out
    }
}

/// Absolute deadline for a relative timeout (`INFINITE` → none).
fn arm_deadline(timeout_ms: u32) -> Option<Instant> {
    let now = Instant::now();
    if timeout_ms == crate::INFINITE {
        None
    } else {
        Some(
            now.checked_add(Duration::from_millis(u64::from(timeout_ms)))
                .unwrap_or(now),
        )
    }
}

/// Process-wide host state for IOCPs, named pipes, threadpool objects, and job objects.
#[derive(Debug)]
pub struct OsFloorState {
    iocps: HashMap<u64, IocpPort>,
    /// Per-thread progress of a parked `GetQueuedCompletionStatus(Ex)`.
    pending_iocp_park: HashMap<u32, PendingIocpPark>,
    /// Pipe instance id → instance.
    pipes: HashMap<u64, PipeInstance>,
    /// Normalized name → instance ids, in creation order.
    pipes_by_name: HashMap<String, Vec<u64>>,
    /// Guest handle → which instance/end it is.
    pipe_handles: HashMap<u64, PipeHandleRecord>,
    next_pipe_id: u64,
    /// Per-thread progress for the write-then-read pipe calls.
    pending_transacts: HashMap<u32, PendingTransact>,
    /// Threadpool objects, callbacks and counters.
    threadpool: Arc<Mutex<TpRuntime>>,
    /// `CreateThreadpool` / `CreateThreadpoolCleanupGroup` handles. WIE keeps no
    /// per-pool state: every callback runs on the one process-wide pool.
    pools: HashSet<u64>,
    jobs: HashMap<u64, JobObject>,
    jobs_by_name: HashMap<String, u64>,
    next_handle: u64,
}

impl Default for OsFloorState {
    fn default() -> Self {
        Self {
            iocps: HashMap::new(),
            pending_iocp_park: HashMap::new(),
            pipes: HashMap::new(),
            pipes_by_name: HashMap::new(),
            pipe_handles: HashMap::new(),
            next_pipe_id: 1,
            pending_transacts: HashMap::new(),
            threadpool: Arc::new(Mutex::new(TpRuntime::default())),
            pools: HashSet::new(),
            jobs: HashMap::new(),
            jobs_by_name: HashMap::new(),
            next_handle: FIRST_OS_FLOOR_HANDLE,
        }
    }
}

/// Lock the threadpool runtime, recovering a poisoned guard.
///
/// A panic while the guard is held can only come from guest-driven handler code
/// that already failed; recovering keeps the emulator running rather than
/// turning one fault into a session-wide abort.
fn tp_lock(runtime: &Mutex<TpRuntime>) -> MutexGuard<'_, TpRuntime> {
    runtime
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl OsFloorState {
    fn alloc_handle(&mut self) -> u64 {
        let h = self.next_handle;
        self.next_handle = h.saturating_add(1);
        h
    }

    fn alloc_pipe_id(&mut self) -> u64 {
        let id = self.next_pipe_id;
        self.next_pipe_id = id.saturating_add(1);
        id
    }

    /// The threadpool runtime (shared with the thread-death completion path).
    pub(crate) fn threadpool(&self) -> &Arc<Mutex<TpRuntime>> {
        &self.threadpool
    }

    /// Report that the guest thread `tid` returned — a threadpool callback
    /// finished if this process owns that TID.
    ///
    /// `&self` because the runtime reports thread death through
    /// `WinApiState::finish_thread_object`, which holds only a shared borrow.
    pub(crate) fn complete_callback_thread(&self, tid: u32) {
        tp_lock(&self.threadpool).complete(tid);
    }

    /// `CreateIoCompletionPort`'s "new port" half: an empty queue plus its wake.
    fn alloc_iocp(&mut self) -> u64 {
        let handle = self.alloc_handle();
        let _previous = self.iocps.insert(
            handle,
            IocpPort {
                packets: VecDeque::new(),
                wake: Arc::new(IocpWake::default()),
            },
        );
        handle
    }

    /// Queue one packet on `port` and wake every parked dequeue.
    ///
    /// `false` when `port` is not a completion port. The wake fires *after* the
    /// queue is written and while the WinAPI lock is still held: a parked
    /// thread cannot dequeue before this handler returns, so the generation it
    /// sampled in its own handler is strictly older than the packet.
    fn post_packet(&mut self, port: u64, packet: CompletionPacket) -> bool {
        let Some(state) = self.iocps.get_mut(&port) else {
            return false;
        };
        state.packets.push_back(packet);
        state.wake.post();
        true
    }

    /// The wake parked `GetQueuedCompletionStatus` callers watch for `port`.
    fn iocp_wake(&mut self, port: u64) -> Option<Arc<IocpWake>> {
        self.iocps.get(&port).map(|state| Arc::clone(&state.wake))
    }

    /// Take up to `max_entries` packets from `port`, oldest first.
    ///
    /// `None` when `port` is not a completion port; `Some(vec![])` when it is
    /// and the queue was empty.
    fn pop_packets(&mut self, port: u64, max_entries: usize) -> Option<Vec<CompletionPacket>> {
        let state = self.iocps.get_mut(&port)?;
        let mut popped = Vec::new();
        for _ in 0..max_entries {
            let Some(packet) = state.packets.pop_front() else {
                break;
            };
            popped.push(packet);
        }
        Some(popped)
    }

    /// Record that `tid` is about to park in `GetQueuedCompletionStatus(Ex)`.
    fn park_iocp(&mut self, tid: u32, park: PendingIocpPark) {
        let _previous = self.pending_iocp_park.insert(tid, park);
    }

    /// The pending park of `tid`, if its `GetQueuedCompletionStatus(Ex)` is in
    /// flight.
    fn take_iocp_park(&mut self, tid: u32) -> Option<PendingIocpPark> {
        self.pending_iocp_park.remove(&tid)
    }

    /// Record whether the park for `tid` was woken by a post or ended on its
    /// deadline. Kept (not taken) so the re-entry reads it: the handler is the
    /// one that removes the entry, once it has answered.
    fn finish_iocp_park(&mut self, tid: u32, woken: bool) {
        if let Some(park) = self.pending_iocp_park.get_mut(&tid) {
            park.timed_out = !woken;
        }
    }

    /// Wake every parked `GetQueuedCompletionStatus` (process teardown).
    ///
    /// The woken threads find either a packet or a dying process and stop; the
    /// alternative is leaving one host thread per port parked on a session that
    /// is going away.
    fn wake_all_iocp_waiters(&mut self) {
        for state in self.iocps.values() {
            state.wake.post();
        }
    }

    fn pipe_handle(&self, handle: u64) -> Option<PipeHandleRecord> {
        self.pipe_handles.get(&handle).copied()
    }

    fn pipe_mut(&mut self, handle: u64) -> Option<(PipeHandleRecord, &mut PipeInstance)> {
        let record = self.pipe_handle(handle)?;
        let instance = self.pipes.get_mut(&record.instance)?;
        Some((record, instance))
    }

    fn is_pipe_handle(&self, handle: u64) -> bool {
        self.pipe_handles.contains_key(&handle)
    }

    /// First instance of `name` with no client attached.
    fn free_instance(&self, name: &str) -> Option<u64> {
        self.pipes_by_name.get(name).and_then(|ids| {
            ids.iter()
                .copied()
                .find(|id| self.pipes.get(id).is_some_and(|p| !p.connected))
        })
    }

    fn name_exists(&self, name: &str) -> bool {
        self.pipes_by_name
            .get(name)
            .is_some_and(|ids| !ids.is_empty())
    }
}

// ── IOCP & Overlapped I/O ───────────────────────────────────────────────────

/// `HANDLE CreateIoCompletionPort(HANDLE FileHandle, HANDLE ExistingCompletionPort,
/// ULONG_PTR CompletionKey, DWORD NumberOfConcurrentThreads)`
pub(crate) fn handle_create_io_completion_port(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _file_handle = ctx.engine.read_rcx()?;
    let existing = ctx.engine.read_rdx()?;
    let _key = ctx.engine.read_r8()?;
    let _threads = ctx.engine.read_r9()?;
    let os = ctx.state.os_floor();
    if existing != 0 {
        if os.iocps.contains_key(&existing) {
            return ctx.finish(existing);
        }
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    }
    let handle = os.alloc_iocp();
    ctx.finish(handle)
}

/// `BOOL PostQueuedCompletionStatus(HANDLE CompletionPort, DWORD dwNumberOfBytesTransferred,
/// ULONG_PTR dwCompletionKey, LPOVERLAPPED lpOverlapped)`
pub(crate) fn handle_post_queued_completion_status(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let port = ctx.engine.read_rcx()?;
    let bytes = low_u32(ctx.engine.read_rdx()?, "PostQueuedCompletionStatus bytes")?;
    let key = ctx.engine.read_r8()?;
    let overlapped = ctx.engine.read_r9()?;
    if !ctx.state.os_floor().post_packet(
        port,
        CompletionPacket {
            bytes,
            key,
            overlapped,
        },
    ) {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    }
    ctx.finish(1)
}

/// What one `GetQueuedCompletionStatus(Ex)` dispatch does after looking at the
/// port.
enum IocpDequeue {
    /// Packets to hand the guest: exactly one for the singular form, up to
    /// `ulCount` for the `Ex` form. Never empty.
    Packets(Vec<CompletionPacket>),
    /// Nothing arrived and the caller may wait: park and resume this call.
    Park(crate::WinApiControlSignal),
    /// Nothing arrived and the call must answer `WAIT_TIMEOUT` now.
    Timeout,
}

/// Decide what one `GetQueuedCompletionStatus(Ex)` dispatch does.
///
/// `None` means `port` is not a completion port (`ERROR_INVALID_HANDLE`).
///
/// The park is what makes these calls blocking. Returning "no packet" instead —
/// which is what the handlers used to do — turned a guest server thread polling
/// an idle port into a spin loop through the entire WinAPI dispatch path, a
/// million dispatches a second for a `GetQueuedCompletionStatus(INFINITE)` that
/// Windows would have parked on a kernel wait.
fn iocp_dequeue(
    state: &mut crate::WinApiState,
    tid: u32,
    port: u64,
    timeout_ms: u32,
    max_entries: usize,
) -> Option<IocpDequeue> {
    // A re-entry after a park: the park is spent either way, and the one thing
    // it learned — whether its deadline passed with nothing posted — decides
    // what an empty queue means now.
    let pending = state.os_floor().take_iocp_park(tid);
    let max_entries = pending.map_or(max_entries, |park| park.max_entries);
    let packets = state.os_floor().pop_packets(port, max_entries)?;
    if !packets.is_empty() {
        return Some(IocpDequeue::Packets(packets));
    }
    // A zero timeout never parks (`GetQueuedCompletionStatus(…, 0)` is the
    // documented poll), and a park that already timed out must not be repeated:
    // the guest's deadline has passed, so the answer is `WAIT_TIMEOUT`.
    if timeout_ms == 0 || pending.is_some_and(|park| park.timed_out) {
        return Some(IocpDequeue::Timeout);
    }
    // Sample the generation while the caller still holds the WinAPI lock: a
    // `PostQueuedCompletionStatus` that lands after this point bumps it, and the
    // first check inside the park sees the change instead of sleeping through a
    // packet that is already queued.
    let observed_gen = state.os_floor().iocp_wake(port)?.generation();
    state.os_floor().park_iocp(
        tid,
        PendingIocpPark {
            max_entries,
            timed_out: false,
        },
    );
    Some(IocpDequeue::Park(crate::WinApiControlSignal::HostPark {
        reason: crate::HostParkReason::IocpWait {
            port,
            observed_gen,
            timeout_ms,
        },
    }))
}

/// `BOOL GetQueuedCompletionStatus(HANDLE CompletionPort, LPDWORD lpNumberOfBytesTransferred,
/// PULONG_PTR lpCompletionKey, LPOVERLAPPED *lpOverlapped, DWORD dwMilliseconds)`
pub(crate) fn handle_get_queued_completion_status(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let port = ctx.engine.read_rcx()?;
    let bytes_out = ctx.engine.read_rdx()?;
    let key_out = ctx.engine.read_r8()?;
    let ovl_out = ctx.engine.read_r9()?;
    let timeout_ms = low_u32(
        arg(&mut *ctx.engine, 4)?,
        "GetQueuedCompletionStatus timeout",
    )?;
    let tid = ctx.state.kernel.threads.current_tid();
    let Some(outcome) = iocp_dequeue(ctx.state, tid, port, timeout_ms, 1) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    let packets = match outcome {
        IocpDequeue::Park(signal) => return Err(signal.into()),
        IocpDequeue::Timeout => {
            if ovl_out != 0 {
                write_u64(&mut *ctx.engine, ovl_out, 0)?;
            }
            ctx.state.set_last_error(WAIT_TIMEOUT);
            return ctx.finish(0);
        }
        IocpDequeue::Packets(packets) => packets,
    };
    // `Packets` is only built from a non-empty dequeue, with `max_entries == 1`.
    let Some(pkt) = packets.into_iter().next() else {
        ctx.state.set_last_error(WAIT_TIMEOUT);
        return ctx.finish(0);
    };
    if bytes_out != 0 {
        write_u32(&mut *ctx.engine, bytes_out, pkt.bytes)?;
    }
    if key_out != 0 {
        write_u64(&mut *ctx.engine, key_out, pkt.key)?;
    }
    if ovl_out != 0 {
        write_u64(&mut *ctx.engine, ovl_out, pkt.overlapped)?;
    }
    ctx.finish(1)
}

/// `BOOL GetQueuedCompletionStatusEx(HANDLE CompletionPort, LPOVERLAPPED_ENTRY lpCompletionPortEntries,
/// ULONG ulCount, PULONG ulNumEntriesRemoved, DWORD dwMilliseconds, BOOL fAlertable)`
pub(crate) fn handle_get_queued_completion_status_ex(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let port = ctx.engine.read_rcx()?;
    let entries_va = ctx.engine.read_rdx()?;
    let max_count = usize::try_from(low_u32(ctx.engine.read_r8()?, "GQCSEx count")?).unwrap_or(0);
    let removed_out = ctx.engine.read_r9()?;
    if entries_va == 0 || removed_out == 0 || max_count == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    // `dwMilliseconds` is the fifth argument, i.e. the first stack slot.
    let timeout_ms = low_u32(
        arg(&mut *ctx.engine, 4)?,
        "GetQueuedCompletionStatusEx timeout",
    )?;
    let tid = ctx.state.kernel.threads.current_tid();
    let Some(outcome) = iocp_dequeue(ctx.state, tid, port, timeout_ms, max_count) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    let popped = match outcome {
        IocpDequeue::Park(signal) => return Err(signal.into()),
        IocpDequeue::Timeout => {
            write_u32(&mut *ctx.engine, removed_out, 0)?;
            ctx.state.set_last_error(WAIT_TIMEOUT);
            return ctx.finish(0);
        }
        IocpDequeue::Packets(popped) => popped,
    };
    let engine = &mut *ctx.engine;
    for (idx, pkt) in popped.iter().enumerate() {
        // OVERLAPPED_ENTRY on x64 (32 bytes):
        // +0x00 lpCompletionKey (8), +0x08 lpOverlapped (8), +0x10 Internal (8), +0x18 dwNumberOfBytesTransferred (4)
        let entry = entries_va + (idx as u64) * 32;
        write_u64(engine, entry, pkt.key)?;
        write_u64(engine, entry + 8, pkt.overlapped)?;
        write_u64(engine, entry + 16, 0)?;
        write_u32(engine, entry + 24, pkt.bytes)?;
        write_u32(engine, entry + 28, 0)?;
    }
    write_u32(
        engine,
        removed_out,
        u32::try_from(popped.len()).unwrap_or(0),
    )?;
    ctx.finish(1)
}

/// The wake a parked `GetQueuedCompletionStatus(Ex)` waits on, for `port`.
///
/// The runtime takes this `Arc` under the WinAPI lock, drops the lock, and then
/// parks on the generation alone — a parked host thread holding `shared_winapi`
/// would block the `PostQueuedCompletionStatus` that is supposed to wake it.
#[must_use]
pub fn resolve_iocp_wake(state: &mut crate::WinApiState, port: u64) -> Option<Arc<IocpWake>> {
    state.os_floor().iocp_wake(port)
}

/// Record whether the park for `tid` was woken by a post (`true`) or ended on
/// its deadline (`false`).
///
/// Called by the runtime after the park, before it re-enters the handler: the
/// re-entry is what reads it, and an empty queue then means `WAIT_TIMEOUT`
/// instead of another park.
pub fn finish_iocp_park(state: &mut crate::WinApiState, tid: u32, woken: bool) {
    state.os_floor().finish_iocp_park(tid, woken);
}

/// Wake every `GetQueuedCompletionStatus(Ex)` parked on any port.
///
/// Teardown companion to [`crate::sync_obj::SyncState::wake_all_waiters`]: the
/// parked threads find a packet or a dying process and stop instead of holding
/// one host thread per port for a session that is going away.
pub fn wake_all_iocp_waiters(state: &mut crate::WinApiState) {
    state.os_floor().wake_all_iocp_waiters();
}

pub(crate) fn handle_cancel_io(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(1)
}

/// `BOOL GetOverlappedResult(HANDLE hFile, LPOVERLAPPED lpOverlapped,
/// LPDWORD lpNumberOfBytesTransferred, BOOL bWait)`
pub(crate) fn handle_get_overlapped_result(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _file = ctx.engine.read_rcx()?;
    let ovl = ctx.engine.read_rdx()?;
    let bytes_out = ctx.engine.read_r8()?;
    if ovl == 0 || bytes_out == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    // OVERLAPPED.InternalHigh at +0x08 stores bytes transferred.
    let transferred = read_u64(&mut *ctx.engine, ovl + 8).unwrap_or(0);
    write_u32(
        &mut *ctx.engine,
        bytes_out,
        u32::try_from(transferred).unwrap_or(0),
    )?;
    ctx.finish(1)
}

// ── Named pipes: names ──────────────────────────────────────────────────────

/// Normalize a Windows pipe name to `\\.\pipe\<lowercased name>`.
///
/// Accepts `\\.\pipe\x`, `\\?\pipe\x` and `\\machine\pipe\x`; every machine name
/// maps to this bottle because WIE emulates one machine. `None` when the path is
/// not a pipe name at all.
fn normalize_pipe_name(name: &str) -> Option<String> {
    let lower = name.trim().to_ascii_lowercase();
    let rest = lower.strip_prefix(r"\\")?;
    let (server, tail) = rest.split_once('\\')?;
    if server.is_empty() {
        return None;
    }
    let pipe_name = tail.strip_prefix("pipe\\")?;
    if pipe_name.is_empty() {
        return None;
    }
    Some(format!(r"\\.\pipe\{pipe_name}"))
}

/// Whether `path` names a pipe (`\\.\pipe\…`), which `CreateFileW` must route
/// through the pipe table rather than the file table.
pub(crate) fn is_pipe_path(path: &str) -> bool {
    normalize_pipe_name(path).is_some()
}

// ── Named pipes: server side ────────────────────────────────────────────────

pub(crate) fn handle_create_named_pipe_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let name_va = ctx.engine.read_rcx()?;
    if name_va == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(INVALID_HANDLE_VALUE);
    }
    let name = read_wide_string_from_cpu(&mut *ctx.engine, name_va, 512)?;
    create_named_pipe(ctx, &name)
}

pub(crate) fn handle_create_named_pipe_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let name_va = ctx.engine.read_rcx()?;
    if name_va == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(INVALID_HANDLE_VALUE);
    }
    let name = read_ansi_string_from_cpu(&mut *ctx.engine, name_va, 512)?;
    create_named_pipe(ctx, &name)
}

fn create_named_pipe(ctx: &mut HandlerContext<'_>, raw_name: &str) -> Result<WinApiHandlerResult> {
    let open_mode = low_u32(ctx.engine.read_rdx()?, "CreateNamedPipe open mode")?;
    let pipe_mode = low_u32(ctx.engine.read_r8()?, "CreateNamedPipe pipe mode")?;
    let max_instances_raw = low_u32(ctx.engine.read_r9()?, "CreateNamedPipe max instances")?;
    let out_buffer = arg(&mut *ctx.engine, 4).unwrap_or(0);
    let in_buffer = arg(&mut *ctx.engine, 5).unwrap_or(0);

    let Some(name) = normalize_pipe_name(raw_name) else {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(INVALID_HANDLE_VALUE);
    };
    // PIPE_ACCESS_* asks for a direction. WIE models every instance as duplex:
    // the guest-visible difference is which calls fail, and a half-duplex pipe
    // still rejects the unrequested direction by having no peer for it.
    let _direction = open_mode & (PIPE_ACCESS_INBOUND | PIPE_ACCESS_OUTBOUND);
    let byte_mode = (pipe_mode & PIPE_TYPE_MESSAGE) == 0;
    let nowait = (pipe_mode & PIPE_NOWAIT) != 0;
    let read_mode_byte = (pipe_mode & PIPE_READMODE_MESSAGE) == 0;
    let max_instances = if max_instances_raw == 0 {
        PIPE_UNLIMITED_INSTANCES
    } else {
        max_instances_raw.min(PIPE_UNLIMITED_INSTANCES)
    };

    let state = &mut *ctx.state;
    let os = state.os_floor();
    if let Some(instances) = os.pipes_by_name.get(&name) {
        // Every instance of a name must agree on the pipe type, and the count is
        // capped by what the first instance asked for.
        if let Some(first) = instances.first().and_then(|id| os.pipes.get(id)) {
            if first.byte_mode != byte_mode {
                state.process.last_error = ERROR_ACCESS_DENIED;
                return ctx.finish(INVALID_HANDLE_VALUE);
            }
            if u32::try_from(instances.len()).unwrap_or(u32::MAX) >= first.max_instances {
                state.process.last_error = ERROR_PIPE_BUSY;
                return ctx.finish(INVALID_HANDLE_VALUE);
            }
        }
    }

    let capacity = |requested: u64| -> usize {
        let requested = usize::try_from(requested).unwrap_or(0);
        if requested == 0 {
            DEFAULT_PIPE_BUFFER
        } else {
            requested.clamp(DEFAULT_PIPE_BUFFER, MAX_PIPE_BUFFER)
        }
    };
    let instance_id = os.alloc_pipe_id();
    let handle = os.alloc_handle();
    os.pipes.insert(
        instance_id,
        PipeInstance {
            name: name.clone(),
            to_server: PipeRing::new(capacity(in_buffer)),
            to_client: PipeRing::new(capacity(out_buffer)),
            connected: false,
            server_closed: false,
            byte_mode,
            max_instances,
        },
    );
    os.pipes_by_name.entry(name).or_default().push(instance_id);
    os.pipe_handles.insert(
        handle,
        PipeHandleRecord {
            instance: instance_id,
            end: PipeEnd::Server,
            nowait,
            read_mode_byte,
        },
    );
    state.process.last_error = 0;
    ctx.finish(handle)
}

pub(crate) fn handle_connect_named_pipe(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let Some(record) = ctx.state.os_floor().pipe_handle(handle) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    if record.end != PipeEnd::Server {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    }
    let connected = ctx
        .state
        .os_floor()
        .pipes
        .get(&record.instance)
        .is_some_and(|pipe| pipe.connected);
    if connected {
        // Already attached: Windows reports failure with ERROR_PIPE_CONNECTED,
        // which callers treat as success.
        ctx.state.set_last_error(ERROR_PIPE_CONNECTED);
        return ctx.finish(0);
    }
    // Block until a client opens the name, then re-enter and observe it.
    park_for_retry()
}

pub(crate) fn handle_disconnect_named_pipe(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let Some((record, pipe)) = ctx.state.os_floor().pipe_mut(handle) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    if record.end != PipeEnd::Server || !pipe.connected {
        ctx.state.set_last_error(ERROR_PIPE_NOT_CONNECTED);
        return ctx.finish(0);
    }
    pipe.connected = false;
    // Undelivered data belongs to the dropped connection.
    pipe.to_server = PipeRing::new(pipe.to_server.capacity);
    pipe.to_client = PipeRing::new(pipe.to_client.capacity);
    ctx.state.process.last_error = 0;
    ctx.finish(1)
}

pub(crate) fn handle_wait_named_pipe_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let name_va = ctx.engine.read_rcx()?;
    if name_va == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let name = read_wide_string_from_cpu(&mut *ctx.engine, name_va, 512)?;
    wait_named_pipe(ctx, &name)
}

pub(crate) fn handle_wait_named_pipe_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let name_va = ctx.engine.read_rcx()?;
    if name_va == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let name = read_ansi_string_from_cpu(&mut *ctx.engine, name_va, 512)?;
    wait_named_pipe(ctx, &name)
}

fn wait_named_pipe(ctx: &mut HandlerContext<'_>, raw_name: &str) -> Result<WinApiHandlerResult> {
    let Some(name) = normalize_pipe_name(raw_name) else {
        ctx.state.set_last_error(ERROR_FILE_NOT_FOUND);
        return ctx.finish(0);
    };
    let os = ctx.state.os_floor();
    if !os.name_exists(&name) {
        ctx.state.set_last_error(ERROR_FILE_NOT_FOUND);
        return ctx.finish(0);
    }
    if os.free_instance(&name).is_some() {
        ctx.state.process.last_error = 0;
        return ctx.finish(1);
    }
    // Every instance is attached. A real WaitNamedPipe waits for one to free up;
    // WIE re-enters through the same park, so the caller observes its peer
    // hanging up.
    park_for_retry()
}

pub(crate) fn handle_get_named_pipe_info(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let flags_out = ctx.engine.read_rdx()?;
    let out_buf = ctx.engine.read_r8()?;
    let in_buf = ctx.engine.read_r9()?;
    let max_inst = arg(&mut *ctx.engine, 4)?;
    let Some(record) = ctx.state.os_floor().pipe_handle(handle) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    let Some(pipe) = ctx.state.os_floor().pipes.get(&record.instance) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    let mut flags = 0_u32;
    if record.end == PipeEnd::Server {
        flags |= 0x0000_0001; // PIPE_SERVER_END
    }
    if !pipe.byte_mode {
        flags |= 0x0000_0004; // PIPE_TYPE_MESSAGE
    }
    let out_capacity = u32::try_from(pipe.to_client.capacity).unwrap_or(0);
    let in_capacity = u32::try_from(pipe.to_server.capacity).unwrap_or(0);
    let max_instances = pipe.max_instances;
    let engine = &mut *ctx.engine;
    if flags_out != 0 {
        write_u32(engine, flags_out, flags)?;
    }
    if out_buf != 0 {
        write_u32(engine, out_buf, out_capacity)?;
    }
    if in_buf != 0 {
        write_u32(engine, in_buf, in_capacity)?;
    }
    if max_inst != 0 {
        write_u32(engine, max_inst, max_instances)?;
    }
    ctx.state.process.last_error = 0;
    ctx.finish(1)
}

pub(crate) fn handle_get_named_pipe_handle_state_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let state_out = ctx.engine.read_rdx()?;
    let instances_out = ctx.engine.read_r8()?;
    let Some(record) = ctx.state.os_floor().pipe_handle(handle) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    let mut mode = 0_u32;
    if !record.read_mode_byte {
        mode |= PIPE_READMODE_MESSAGE;
    }
    if record.nowait {
        mode |= PIPE_NOWAIT;
    }
    let engine = &mut *ctx.engine;
    if state_out != 0 {
        write_u32(engine, state_out, mode)?;
    }
    if instances_out != 0 {
        write_u32(engine, instances_out, 1)?;
    }
    ctx.state.process.last_error = 0;
    ctx.finish(1)
}

pub(crate) fn handle_set_named_pipe_handle_state(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let mode_va = ctx.engine.read_rdx()?;
    if mode_va == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let mode = read_u32(&mut *ctx.engine, mode_va)?;
    let Some((record, pipe)) = ctx.state.os_floor().pipe_mut(handle) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    let mut record = record;
    // A byte-mode pipe cannot be switched to message reads (Windows rejects the
    // request with ERROR_INVALID_PARAMETER).
    if !record.read_mode_byte && pipe.byte_mode {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    record.read_mode_byte = (mode & PIPE_READMODE_MESSAGE) == 0;
    record.nowait = (mode & PIPE_NOWAIT) != 0;
    let _previous = ctx.state.os_floor().pipe_handles.insert(handle, record);
    ctx.state.process.last_error = 0;
    ctx.finish(1)
}

pub(crate) fn handle_peek_named_pipe(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let buffer_va = ctx.engine.read_rdx()?;
    let buffer_len = ctx.engine.read_r8()?;
    let bytes_read_out = ctx.engine.read_r9()?;
    let total_out = arg(&mut *ctx.engine, 4)?;
    let left_out = arg(&mut *ctx.engine, 5)?;

    let Some((record, pipe)) = ctx.state.os_floor().pipe_mut(handle) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    let message_mode = !record.read_mode_byte && !pipe.byte_mode;
    let ring = match record.end {
        PipeEnd::Server => &pipe.to_server,
        PipeEnd::Client => &pipe.to_client,
    };
    let available = ring.len;
    let head = ring.head_len();
    let requested = usize::try_from(buffer_len).unwrap_or(0);
    let take = if buffer_va == 0 {
        0
    } else if message_mode {
        requested.min(head)
    } else {
        requested.min(available)
    };
    let bytes = ring.peek_prefix(take);
    let copied = u32::try_from(bytes.len()).unwrap_or(0);

    if buffer_va != 0 && !bytes.is_empty() {
        ctx.engine.mem_write(buffer_va, &bytes)?;
    }
    if bytes_read_out != 0 {
        write_u32(&mut *ctx.engine, bytes_read_out, copied)?;
    }
    if total_out != 0 {
        write_u32(
            &mut *ctx.engine,
            total_out,
            u32::try_from(available).unwrap_or(0),
        )?;
    }
    if left_out != 0 {
        let left = if message_mode {
            u32::try_from(head).unwrap_or(0)
        } else {
            0
        };
        write_u32(&mut *ctx.engine, left_out, left)?;
    }
    ctx.state.process.last_error = 0;
    ctx.finish(1)
}

/// Why a pipe end has nobody to talk to, as the error code Windows reports.
///
/// The distinction matters to callers: a *disconnected* instance can reconnect
/// (`ERROR_PIPE_NOT_CONNECTED`), while a *closed* server end is gone for good
/// (`ERROR_BROKEN_PIPE` on read, `ERROR_NO_DATA` on write).
fn peer_read_failure(end: PipeEnd, pipe: &PipeInstance) -> Option<u32> {
    if pipe.server_closed {
        return Some(if end == PipeEnd::Server {
            ERROR_PIPE_NOT_CONNECTED
        } else {
            ERROR_BROKEN_PIPE
        });
    }
    if !pipe.connected {
        return Some(ERROR_PIPE_NOT_CONNECTED);
    }
    None
}

/// The write-side counterpart of [`peer_read_failure`].
fn peer_write_failure(end: PipeEnd, pipe: &PipeInstance) -> Option<u32> {
    if pipe.server_closed {
        return Some(if end == PipeEnd::Server {
            ERROR_PIPE_NOT_CONNECTED
        } else {
            ERROR_NO_DATA
        });
    }
    if !pipe.connected {
        return Some(ERROR_PIPE_NOT_CONNECTED);
    }
    None
}

// ── Named pipes: client side and data transfer ──────────────────────────────

/// `CreateFileW` on `\\.\pipe\…`: attach a client end to a free instance.
pub(crate) fn handle_create_pipe_client(
    ctx: &mut HandlerContext<'_>,
    raw_name: &str,
) -> Result<WinApiHandlerResult> {
    match open_pipe_client(ctx.state, raw_name) {
        Some(handle) => {
            ctx.state.process.last_error = 0;
            ctx.finish(handle)
        }
        None => ctx.finish(INVALID_HANDLE_VALUE),
    }
}

/// Attach a client end to a free instance of `raw_name`, or fail with the
/// documented last-error (`ERROR_FILE_NOT_FOUND` / `ERROR_PIPE_BUSY`).
fn open_pipe_client(state: &mut crate::WinApiState, raw_name: &str) -> Option<u64> {
    let Some(name) = normalize_pipe_name(raw_name) else {
        state.process.last_error = ERROR_FILE_NOT_FOUND;
        return None;
    };
    let os = state.os_floor();
    let Some(instance_id) = os.free_instance(&name) else {
        state.process.last_error = if os.name_exists(&name) {
            ERROR_PIPE_BUSY
        } else {
            ERROR_FILE_NOT_FOUND
        };
        return None;
    };
    let handle = os.alloc_handle();
    let Some(pipe) = os.pipes.get_mut(&instance_id) else {
        state.process.last_error = ERROR_FILE_NOT_FOUND;
        return None;
    };
    pipe.connected = true;
    let read_mode_byte = pipe.byte_mode;
    os.pipe_handles.insert(
        handle,
        PipeHandleRecord {
            instance: instance_id,
            end: PipeEnd::Client,
            nowait: false,
            read_mode_byte,
        },
    );
    Some(handle)
}

/// Whether `handle` is a pipe end (so the file I/O handlers must route to it).
pub(crate) fn is_pipe_handle(state: &mut crate::WinApiState, handle: u64) -> bool {
    state.os_floor().is_pipe_handle(handle)
}

/// `ReadFile` on a pipe end.
pub(crate) fn handle_pipe_read(
    ctx: &mut HandlerContext<'_>,
    handle: u64,
    buffer_va: u64,
    to_read: u64,
    read_out: u64,
) -> Result<WinApiHandlerResult> {
    let requested = usize::try_from(to_read).unwrap_or(0);
    if requested == 0 || buffer_va == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let Some((record, pipe)) = ctx.state.os_floor().pipe_mut(handle) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    let message_mode = !record.read_mode_byte && !pipe.byte_mode;
    let peer_failure = peer_read_failure(record.end, pipe);
    let ring = match record.end {
        PipeEnd::Server => &mut pipe.to_server,
        PipeEnd::Client => &mut pipe.to_client,
    };
    if ring.is_empty() {
        if let Some(error) = peer_failure {
            ctx.state.set_last_error(error);
            return ctx.finish(0);
        }
        if record.nowait {
            // PIPE_NOWAIT reads never block: zero bytes, success.
            ctx.state.process.last_error = 0;
            return ctx.finish(1);
        }
        return park_for_retry();
    }
    let mut data = vec![0_u8; requested];
    let (read, truncated) = if message_mode {
        ring.read_message_into(&mut data)
    } else {
        let read = ring.read_bytes_into(&mut data);
        (read, false)
    };
    ctx.engine.mem_write(buffer_va, &data[..read])?;
    if read_out != 0 {
        write_u32(&mut *ctx.engine, read_out, u32::try_from(read).unwrap_or(0))?;
    }
    if truncated {
        // Windows documents a short message-mode read this way: the bytes that
        // fit are returned, the remainder stays for the next read.
        ctx.state.set_last_error(ERROR_MORE_DATA);
        return ctx.finish(0);
    }
    ctx.state.process.last_error = 0;
    ctx.finish(1)
}

/// `WriteFile` on a pipe end.
pub(crate) fn handle_pipe_write(
    ctx: &mut HandlerContext<'_>,
    handle: u64,
    buffer_va: u64,
    to_write: u64,
    written_out: u64,
) -> Result<WinApiHandlerResult> {
    let length = usize::try_from(to_write).unwrap_or(0);
    let mut data = vec![0_u8; length];
    if length > 0 {
        if buffer_va == 0 {
            ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
            return ctx.finish(0);
        }
        ctx.engine.mem_read(buffer_va, &mut data)?;
    }

    let Some((record, pipe)) = ctx.state.os_floor().pipe_mut(handle) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    let peer_failure = peer_write_failure(record.end, pipe);
    let ring = match record.end {
        PipeEnd::Server => &mut pipe.to_client,
        PipeEnd::Client => &mut pipe.to_server,
    };
    if let Some(error) = peer_failure {
        ctx.state.set_last_error(error);
        return ctx.finish(0);
    }
    if !ring.try_push(&data) {
        if !record.nowait {
            // A blocking pipe write is all-or-nothing: wait for the reader to
            // drain the ring, then re-enter and write everything.
            return park_for_retry();
        }
        // PIPE_NOWAIT writes report what fits.
        let fits = ring.space().min(data.len());
        let head = data.get(..fits).unwrap_or_default().to_vec();
        if !ring.try_push(&head) {
            ctx.state.set_last_error(ERROR_NO_DATA);
            return ctx.finish(0);
        }
        if written_out != 0 {
            write_u32(
                &mut *ctx.engine,
                written_out,
                u32::try_from(fits).unwrap_or(0),
            )?;
        }
        ctx.state.process.last_error = 0;
        return ctx.finish(1);
    }
    if written_out != 0 {
        write_u32(
            &mut *ctx.engine,
            written_out,
            u32::try_from(length).unwrap_or(0),
        )?;
    }
    ctx.state.process.last_error = 0;
    ctx.finish(1)
}

/// `FlushFileBuffers` on a pipe end: the ring is the buffer, so there is nothing
/// to push to the host.
pub(crate) fn handle_pipe_flush(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.process.last_error = 0;
    ctx.finish(1)
}

/// `CloseHandle` on a pipe end: detach the end and drop undelivered data.
pub(crate) fn handle_pipe_close(
    ctx: &mut HandlerContext<'_>,
    handle: u64,
) -> Result<WinApiHandlerResult> {
    let Some(record) = ctx.state.os_floor().pipe_handles.remove(&handle) else {
        return ctx.finish(0);
    };
    let os = ctx.state.os_floor();
    let Some(pipe) = os.pipes.get_mut(&record.instance) else {
        ctx.state.process.last_error = 0;
        return ctx.finish(1);
    };
    match record.end {
        PipeEnd::Client => {
            pipe.connected = false;
            pipe.to_server = PipeRing::new(pipe.to_server.capacity);
            pipe.to_client = PipeRing::new(pipe.to_client.capacity);
        }
        PipeEnd::Server => {
            pipe.server_closed = true;
            pipe.connected = false;
            // The name frees the moment the server closes its last end.
            let name = pipe.name.clone();
            if let Some(ids) = os.pipes_by_name.get_mut(&name) {
                ids.retain(|id| *id != record.instance);
                if ids.is_empty() {
                    let _removed = os.pipes_by_name.remove(&name);
                }
            }
        }
    }
    ctx.state.process.last_error = 0;
    ctx.finish(1)
}

pub(crate) fn handle_transact_named_pipe(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let in_buffer = ctx.engine.read_rdx()?;
    let in_size = ctx.engine.read_r8()?;
    let out_buffer = ctx.engine.read_r9()?;
    let out_size = arg(&mut *ctx.engine, 4)?;
    let read_out = arg(&mut *ctx.engine, 5)?;
    transact(
        ctx, handle, in_buffer, in_size, out_buffer, out_size, read_out, false,
    )
}

pub(crate) fn handle_call_named_pipe_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let name_va = ctx.engine.read_rcx()?;
    let in_buffer = ctx.engine.read_rdx()?;
    let in_size = ctx.engine.read_r8()?;
    let out_buffer = ctx.engine.read_r9()?;
    let out_size = arg(&mut *ctx.engine, 4)?;
    let read_out = arg(&mut *ctx.engine, 5)?;
    call_named_pipe(
        ctx, name_va, true, in_buffer, in_size, out_buffer, out_size, read_out,
    )
}

pub(crate) fn handle_call_named_pipe_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let name_va = ctx.engine.read_rcx()?;
    let in_buffer = ctx.engine.read_rdx()?;
    let in_size = ctx.engine.read_r8()?;
    let out_buffer = ctx.engine.read_r9()?;
    let out_size = arg(&mut *ctx.engine, 4)?;
    let read_out = arg(&mut *ctx.engine, 5)?;
    call_named_pipe(
        ctx, name_va, false, in_buffer, in_size, out_buffer, out_size, read_out,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "one parameter per Win32 argument of CallNamedPipeW"
)]
fn call_named_pipe(
    ctx: &mut HandlerContext<'_>,
    name_va: u64,
    wide: bool,
    in_buffer: u64,
    in_size: u64,
    out_buffer: u64,
    out_size: u64,
    read_out: u64,
) -> Result<WinApiHandlerResult> {
    if name_va == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let name = if wide {
        read_wide_string_from_cpu(&mut *ctx.engine, name_va, 512)?
    } else {
        read_ansi_string_from_cpu(&mut *ctx.engine, name_va, 512)?
    };
    let tid = ctx.state.kernel.threads.current_tid();
    let existing = ctx.state.os_floor().pending_transacts.get(&tid).copied();
    let handle = match existing {
        Some(pending) if pending.owned => pending.handle,
        _ => match open_pipe_client(ctx.state, &name) {
            Some(handle) => {
                ctx.state.os_floor().pending_transacts.insert(
                    tid,
                    PendingTransact {
                        handle,
                        written: false,
                        owned: true,
                    },
                );
                handle
            }
            None => return ctx.finish(0),
        },
    };
    // Message mode by definition: CallNamedPipe reads exactly one reply message.
    let result = transact(
        ctx, handle, in_buffer, in_size, out_buffer, out_size, read_out, true,
    );
    // A completed call releases its temporary client end; a parked one keeps it
    // so the re-entry reads the reply from the same instance.
    if !ctx.state.os_floor().pending_transacts.contains_key(&tid) {
        close_client_end(ctx.state, handle);
    }
    result
}

/// Detach a client end without going through `CloseHandle`.
fn close_client_end(state: &mut crate::WinApiState, handle: u64) {
    let os = state.os_floor();
    let Some(record) = os.pipe_handles.remove(&handle) else {
        return;
    };
    if let Some(pipe) = os.pipes.get_mut(&record.instance) {
        pipe.connected = false;
        pipe.to_server = PipeRing::new(pipe.to_server.capacity);
        pipe.to_client = PipeRing::new(pipe.to_client.capacity);
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "one parameter per Win32 argument of TransactNamedPipe"
)]
fn transact(
    ctx: &mut HandlerContext<'_>,
    handle: u64,
    in_buffer: u64,
    in_size: u64,
    out_buffer: u64,
    out_size: u64,
    read_out: u64,
    force_message_mode: bool,
) -> Result<WinApiHandlerResult> {
    let tid = ctx.state.kernel.threads.current_tid();
    let pending = ctx.state.os_floor().pending_transacts.get(&tid).copied();

    // Phase 1 — write the request, exactly once per call.
    let already_written = pending.is_some_and(|p| p.written && p.handle == handle);
    if !already_written {
        let length = usize::try_from(in_size).unwrap_or(0);
        let mut data = vec![0_u8; length];
        if length > 0 && in_buffer != 0 {
            ctx.engine.mem_read(in_buffer, &mut data)?;
        }
        let Some((record, pipe)) = ctx.state.os_floor().pipe_mut(handle) else {
            ctx.state.set_last_error(ERROR_INVALID_HANDLE);
            return ctx.finish(0);
        };
        if let Some(error) = peer_write_failure(record.end, pipe) {
            ctx.state.set_last_error(error);
            return ctx.finish(0);
        }
        let ring = match record.end {
            PipeEnd::Server => &mut pipe.to_client,
            PipeEnd::Client => &mut pipe.to_server,
        };
        if !ring.try_push(&data) {
            return park_for_retry();
        }
        ctx.state.os_floor().pending_transacts.insert(
            tid,
            PendingTransact {
                handle,
                written: true,
                owned: pending.is_some_and(|p| p.owned),
            },
        );
    }

    // Phase 2 — read one reply message.
    let Some((record, pipe)) = ctx.state.os_floor().pipe_mut(handle) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    let message_mode = force_message_mode || (!record.read_mode_byte && !pipe.byte_mode);
    let peer_failure = peer_read_failure(record.end, pipe);
    let ring = match record.end {
        PipeEnd::Server => &mut pipe.to_server,
        PipeEnd::Client => &mut pipe.to_client,
    };
    if ring.is_empty() {
        if let Some(error) = peer_failure {
            ctx.state.set_last_error(error);
            return ctx.finish(0);
        }
        return park_for_retry();
    }
    let requested = usize::try_from(out_size).unwrap_or(0);
    if requested == 0 || out_buffer == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let mut data = vec![0_u8; requested];
    let (read, truncated) = if message_mode {
        ring.read_message_into(&mut data)
    } else {
        let read = ring.read_bytes_into(&mut data);
        (read, false)
    };
    ctx.engine.mem_write(out_buffer, &data[..read])?;
    if read_out != 0 {
        write_u32(&mut *ctx.engine, read_out, u32::try_from(read).unwrap_or(0))?;
    }
    let _finished = ctx.state.os_floor().pending_transacts.remove(&tid);
    if truncated {
        ctx.state.set_last_error(ERROR_MORE_DATA);
        return ctx.finish(0);
    }
    ctx.state.process.last_error = 0;
    ctx.finish(1)
}

/// Park the calling guest thread for ~1 ms and re-dispatch the same fake API.
fn park_for_retry() -> Result<WinApiHandlerResult> {
    Err(crate::WinApiControlSignal::HostPark {
        reason: crate::HostParkReason::PthreadWait,
    }
    .into())
}

// ── Vista+ Threadpool ───────────────────────────────────────────────────────

/// Start any threadpool callbacks that are due, and reap finished ones.
///
/// Called from the session's spawn drain (once per primary quantum, and inside
/// every park) and from the posting handlers. Never call it while holding a
/// `TpRuntime` borrow.
pub fn poll_threadpool(engine: &mut dyn CpuEngine, state: &mut crate::WinApiState) {
    reap_finished_callback_threads(state);
    let runtime = Arc::clone(state.os_floor().threadpool());

    // Resolve the handles armed waits watch before touching the runtime: both
    // need the state, and `resolve_wait_target` only reads `kernel.sync`.
    let signaled: HashSet<u64> = {
        let targets = tp_lock(&runtime).wait_targets();
        let mut set = HashSet::new();
        for target in targets {
            if crate::kernel32::sync::resolve_wait_target(state, target)
                .is_some_and(|object| object.try_wait())
            {
                let _ = set.insert(target);
            }
        }
        set
    };

    let due = tp_lock(&runtime).take_due_dispatches(Instant::now(), &signaled);
    for dispatch in due {
        let outcome = crate::kernel32::process_thread::create_guest_callback_thread(
            engine,
            state,
            dispatch.callback,
            dispatch.entry_args(),
        );
        match outcome {
            Ok((handle, tid)) if handle != 0 => tp_lock(&runtime).note_started(tid, dispatch),
            _ => tp_lock(&runtime).requeue(dispatch),
        }
    }
}

/// Drop the per-thread bookkeeping of callback threads that have returned.
///
/// A threadpool callback thread is invisible to the guest, so its thread body,
/// saved context and (finished) thread object exist only while it runs. Without
/// this, a guest that posts work in a loop would grow the thread tables without
/// bound.
fn reap_finished_callback_threads(state: &mut crate::WinApiState) {
    let runtime = Arc::clone(state.os_floor().threadpool());
    let finished = tp_lock(&runtime).take_finished();
    for tid in finished {
        // `remove_tid`, not `by_tid.remove`: a thread harvested right after it
        // returned can still own the `active` slot, where a table-only removal
        // would leave its body (and its TLS) behind forever.
        let _dropped = state.kernel.threads.remove_tid(tid);
        let _context = state.kernel.sync.thread_cpu.remove(&tid);
        state.kernel.sync.objects.retain(
            |_, object| !matches!(object, crate::KernelObject::Thread(thread) if thread.tid == tid),
        );
    }
}

/// `PTP_WORK TpAllocWork(PTP_WORK *phWork, PTP_WORK_CALLBACK pfnwk, PVOID pv, PTP_CALLBACK_ENVIRON pcbe)`
pub(crate) fn handle_tp_alloc_work(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out_ptr = ctx.engine.read_rcx()?;
    let callback = ctx.engine.read_rdx()?;
    let parameter = ctx.engine.read_r8()?;
    if out_ptr == 0 || callback == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(u64::from(ERROR_INVALID_PARAMETER));
    }
    let runtime = Arc::clone(ctx.state.os_floor().threadpool());
    let handle = {
        let mut tp = tp_lock(&runtime);
        let handle = tp.alloc();
        tp.works.insert(
            handle,
            TpWork {
                callback,
                parameter,
                ..TpWork::default()
            },
        );
        handle
    };
    write_u64(&mut *ctx.engine, out_ptr, handle)?;
    ctx.state.process.last_error = 0;
    ctx.finish(0)
}

/// `PTP_WORK CreateThreadpoolWork(PTP_WORK_CALLBACK pfnwk, PVOID pv, PTP_CALLBACK_ENVIRON pcbe)`
pub(crate) fn handle_create_threadpool_work(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let callback = ctx.engine.read_rcx()?;
    let parameter = ctx.engine.read_rdx()?;
    if callback == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let runtime = Arc::clone(ctx.state.os_floor().threadpool());
    let handle = {
        let mut tp = tp_lock(&runtime);
        let handle = tp.alloc();
        tp.works.insert(
            handle,
            TpWork {
                callback,
                parameter,
                ..TpWork::default()
            },
        );
        handle
    };
    ctx.state.process.last_error = 0;
    ctx.finish(handle)
}

/// `void TpPostWork(PTP_WORK pwk)` / `void SubmitThreadpoolWork(PTP_WORK pwk)`
pub(crate) fn handle_tp_post_work(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let runtime = Arc::clone(ctx.state.os_floor().threadpool());
    let known = {
        let mut tp = tp_lock(&runtime);
        match tp.works.get_mut(&handle) {
            Some(work) => {
                work.queued = work.queued.saturating_add(1);
                true
            }
            None => false,
        }
    };
    if !known {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    }
    ctx.state.process.last_error = 0;
    // Start it now if a slot is free; otherwise the quantum drain picks it up.
    poll_threadpool(&mut *ctx.engine, &mut *ctx.state);
    ctx.finish(0)
}

/// `void TpReleaseWork(PTP_WORK pwk)` / `void CloseThreadpoolWork(PTP_WORK pwk)`
pub(crate) fn handle_tp_release_work(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let runtime = Arc::clone(ctx.state.os_floor().threadpool());
    let known = {
        let mut tp = tp_lock(&runtime);
        match tp.works.get_mut(&handle) {
            Some(work) => {
                work.queued = 0;
                true
            }
            None => false,
        }
    };
    if !known {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    }
    ctx.state.process.last_error = 0;
    ctx.finish(0)
}

/// `void TpWaitForWorkCallbacks(PTP_WORK pwk, BOOL fCancelPendingCallbacks)`
pub(crate) fn handle_tp_wait_for_work_callbacks(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let cancel = ctx.engine.read_rdx()? != 0;
    let runtime = Arc::clone(ctx.state.os_floor().threadpool());
    let idle = {
        let mut tp = tp_lock(&runtime);
        let Some(work) = tp.works.get_mut(&handle) else {
            ctx.state.set_last_error(ERROR_INVALID_HANDLE);
            return ctx.finish(0);
        };
        if cancel {
            work.queued = 0;
        }
        work.running == 0
    };
    if !idle {
        // Re-entered once the last callback thread exits.
        return park_for_retry();
    }
    ctx.state.process.last_error = 0;
    ctx.finish(0)
}

/// `PTP_TIMER TpAllocTimer(PTP_TIMER *phTimer, PTP_TIMER_CALLBACK pfnti, PVOID pv, PTP_CALLBACK_ENVIRON pcbe)`
pub(crate) fn handle_tp_alloc_timer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out_ptr = ctx.engine.read_rcx()?;
    let callback = ctx.engine.read_rdx()?;
    let parameter = ctx.engine.read_r8()?;
    if out_ptr == 0 || callback == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(u64::from(ERROR_INVALID_PARAMETER));
    }
    let runtime = Arc::clone(ctx.state.os_floor().threadpool());
    let handle = {
        let mut tp = tp_lock(&runtime);
        let handle = tp.alloc();
        tp.timers.insert(
            handle,
            TpTimer {
                callback,
                parameter,
                ..TpTimer::default()
            },
        );
        handle
    };
    write_u64(&mut *ctx.engine, out_ptr, handle)?;
    ctx.state.process.last_error = 0;
    ctx.finish(0)
}

/// `PTP_TIMER CreateThreadpoolTimer(PTP_TIMER_CALLBACK pfnti, PVOID pv, PTP_CALLBACK_ENVIRON pcbe)`
pub(crate) fn handle_create_threadpool_timer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let callback = ctx.engine.read_rcx()?;
    let parameter = ctx.engine.read_rdx()?;
    if callback == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let runtime = Arc::clone(ctx.state.os_floor().threadpool());
    let handle = {
        let mut tp = tp_lock(&runtime);
        let handle = tp.alloc();
        tp.timers.insert(
            handle,
            TpTimer {
                callback,
                parameter,
                ..TpTimer::default()
            },
        );
        handle
    };
    ctx.state.process.last_error = 0;
    ctx.finish(handle)
}

/// `void TpSetTimer(PTP_TIMER pti, LARGE_INTEGER *lpDueTime, LONG lPeriod, LONG lWindowLength)`
pub(crate) fn handle_tp_set_timer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let due_va = ctx.engine.read_rdx()?;
    let period_raw = ctx.engine.read_r8()?;
    let _window = ctx.engine.read_r9()?;
    let period_ms = low_u32(period_raw, "TpSetTimer period")?;
    let due = if due_va == 0 {
        // A NULL due time stops the timer.
        None
    } else {
        // Relative, in 100 ns units. A negative value is an absolute FILETIME,
        // which WIE fires immediately (every documented caller uses relative).
        let raw = read_u64(&mut *ctx.engine, due_va)?;
        let signed = i64::from_le_bytes(raw.to_le_bytes());
        let hundred_ns = u64::try_from(signed).unwrap_or(0);
        let now = Instant::now();
        Some(
            now.checked_add(Duration::from_nanos(hundred_ns.saturating_mul(100)))
                .unwrap_or(now),
        )
    };
    let runtime = Arc::clone(ctx.state.os_floor().threadpool());
    let known = {
        let mut tp = tp_lock(&runtime);
        match tp.timers.get_mut(&handle) {
            Some(timer) => {
                timer.due = due;
                timer.period_ms = period_ms;
                true
            }
            None => false,
        }
    };
    if !known {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    }
    ctx.state.process.last_error = 0;
    poll_threadpool(&mut *ctx.engine, &mut *ctx.state);
    ctx.finish(0)
}

/// `BOOL TpIsTimerSet(PTP_TIMER pti)` / `BOOL IsThreadpoolTimerSet(PTP_TIMER pti)`
pub(crate) fn handle_tp_is_timer_set(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let runtime = Arc::clone(ctx.state.os_floor().threadpool());
    let is_set = tp_lock(&runtime)
        .timers
        .get(&handle)
        .is_some_and(|timer| timer.due.is_some());
    ctx.state.process.last_error = 0;
    ctx.finish(u64::from(is_set))
}

/// `void TpReleaseTimer(PTP_TIMER pti)` / `void CloseThreadpoolTimer(PTP_TIMER pti)`
pub(crate) fn handle_tp_release_timer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let runtime = Arc::clone(ctx.state.os_floor().threadpool());
    let known = {
        let mut tp = tp_lock(&runtime);
        match tp.timers.get_mut(&handle) {
            Some(timer) => {
                timer.due = None;
                timer.period_ms = 0;
                true
            }
            None => false,
        }
    };
    if !known {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    }
    ctx.state.process.last_error = 0;
    ctx.finish(0)
}

/// `void TpWaitForTimerCallbacks(PTP_TIMER pti, BOOL fCancelPendingCallbacks)`
pub(crate) fn handle_tp_wait_for_timer_callbacks(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let cancel = ctx.engine.read_rdx()? != 0;
    let runtime = Arc::clone(ctx.state.os_floor().threadpool());
    let idle = {
        let mut tp = tp_lock(&runtime);
        let Some(timer) = tp.timers.get_mut(&handle) else {
            ctx.state.set_last_error(ERROR_INVALID_HANDLE);
            return ctx.finish(0);
        };
        if cancel {
            timer.due = None;
            timer.period_ms = 0;
        }
        timer.running == 0
    };
    if !idle {
        return park_for_retry();
    }
    ctx.state.process.last_error = 0;
    ctx.finish(0)
}

/// `PTP_WAIT TpAllocWait(PTP_WAIT *phWait, PTP_WAIT_CALLBACK pfnwa, PVOID pv, PTP_CALLBACK_ENVIRON pcbe)`
pub(crate) fn handle_tp_alloc_wait(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out_ptr = ctx.engine.read_rcx()?;
    let callback = ctx.engine.read_rdx()?;
    let parameter = ctx.engine.read_r8()?;
    if out_ptr == 0 || callback == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(u64::from(ERROR_INVALID_PARAMETER));
    }
    let runtime = Arc::clone(ctx.state.os_floor().threadpool());
    let handle = {
        let mut tp = tp_lock(&runtime);
        let handle = tp.alloc();
        tp.waits.insert(
            handle,
            TpWait {
                callback,
                parameter,
                ..TpWait::default()
            },
        );
        handle
    };
    write_u64(&mut *ctx.engine, out_ptr, handle)?;
    ctx.state.process.last_error = 0;
    ctx.finish(0)
}

/// `PTP_WAIT CreateThreadpoolWait(PTP_WAIT_CALLBACK pfnwa, PVOID pv, PTP_CALLBACK_ENVIRON pcbe)`
pub(crate) fn handle_create_threadpool_wait(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let callback = ctx.engine.read_rcx()?;
    let parameter = ctx.engine.read_rdx()?;
    if callback == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let runtime = Arc::clone(ctx.state.os_floor().threadpool());
    let handle = {
        let mut tp = tp_lock(&runtime);
        let handle = tp.alloc();
        tp.waits.insert(
            handle,
            TpWait {
                callback,
                parameter,
                ..TpWait::default()
            },
        );
        handle
    };
    ctx.state.process.last_error = 0;
    ctx.finish(handle)
}

/// `void TpSetWait(PTP_WAIT pwa, HANDLE handle, LARGE_INTEGER *timeout)`
pub(crate) fn handle_tp_set_wait(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let wait_handle = ctx.engine.read_rcx()?;
    let target = ctx.engine.read_rdx()?;
    let timeout_ptr = ctx.engine.read_r8()?;
    let timeout_ms = if timeout_ptr == 0 {
        crate::INFINITE
    } else {
        // Negative means relative (100 ns units); non-negative is an absolute
        // FILETIME, which WIE treats as INFINITE — no documented caller uses it.
        let raw = read_u64(&mut *ctx.engine, timeout_ptr)?;
        let signed = i64::from_le_bytes(raw.to_le_bytes());
        if signed < 0 {
            let nanos = signed.unsigned_abs();
            u32::try_from(nanos / 10_000).unwrap_or(crate::INFINITE)
        } else {
            crate::INFINITE
        }
    };
    let runtime = Arc::clone(ctx.state.os_floor().threadpool());
    let known = {
        let mut tp = tp_lock(&runtime);
        match tp.waits.get_mut(&wait_handle) {
            Some(wait) => {
                // A NULL handle disarms the wait.
                wait.armed = target != 0;
                wait.target = target;
                wait.timeout_ms = timeout_ms;
                wait.rearm = false;
                wait.register_wait = false;
                wait.deadline = arm_deadline(timeout_ms);
                true
            }
            None => false,
        }
    };
    if !known {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    }
    ctx.state.process.last_error = 0;
    poll_threadpool(&mut *ctx.engine, &mut *ctx.state);
    ctx.finish(0)
}

/// `void TpReleaseWait(PTP_WAIT pwa)` / `void CloseThreadpoolWait(PTP_WAIT pwa)`
pub(crate) fn handle_tp_release_wait(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let runtime = Arc::clone(ctx.state.os_floor().threadpool());
    let known = {
        let mut tp = tp_lock(&runtime);
        match tp.waits.get_mut(&handle) {
            Some(wait) => {
                wait.armed = false;
                wait.target = 0;
                true
            }
            None => false,
        }
    };
    if !known {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    }
    ctx.state.process.last_error = 0;
    ctx.finish(0)
}

/// `void TpWaitForWaitCallbacks(PTP_WAIT pwa, BOOL fCancelPendingCallbacks)`
pub(crate) fn handle_tp_wait_for_wait_callbacks(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let cancel = ctx.engine.read_rdx()? != 0;
    let runtime = Arc::clone(ctx.state.os_floor().threadpool());
    let idle = {
        let mut tp = tp_lock(&runtime);
        let Some(wait) = tp.waits.get_mut(&handle) else {
            ctx.state.set_last_error(ERROR_INVALID_HANDLE);
            return ctx.finish(0);
        };
        if cancel {
            wait.armed = false;
        }
        wait.running == 0
    };
    if !idle {
        return park_for_retry();
    }
    ctx.state.process.last_error = 0;
    ctx.finish(0)
}

/// `BOOL TpSimpleTryPost(PTP_SIMPLE_CALLBACK callback, PVOID context, PTP_CALLBACK_ENVIRON pcbe)`
/// and `BOOL TrySubmitThreadpoolCallback(PTP_SIMPLE_CALLBACK pfns, PVOID pv, PTP_CALLBACK_ENVIRON pcbe)`.
pub(crate) fn handle_tp_simple_try_post(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let callback = ctx.engine.read_rcx()?;
    let parameter = ctx.engine.read_rdx()?;
    if callback == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let runtime = Arc::clone(ctx.state.os_floor().threadpool());
    {
        let mut tp = tp_lock(&runtime);
        let handle = tp.alloc();
        tp.simples.insert(
            handle,
            TpSimple {
                callback,
                parameter,
                queued: 1,
                running: 0,
                queue_user_work: false,
            },
        );
    }
    poll_threadpool(&mut *ctx.engine, &mut *ctx.state);
    ctx.state.process.last_error = 0;
    ctx.finish(1)
}

/// `BOOL QueueUserWorkItem(LPTHREAD_START_ROUTINE Function, PVOID Context, ULONG Flags)`
pub(crate) fn handle_queue_user_work_item(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let callback = ctx.engine.read_rcx()?;
    let parameter = ctx.engine.read_rdx()?;
    if callback == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let runtime = Arc::clone(ctx.state.os_floor().threadpool());
    {
        let mut tp = tp_lock(&runtime);
        let handle = tp.alloc();
        tp.simples.insert(
            handle,
            TpSimple {
                callback,
                parameter,
                queued: 1,
                running: 0,
                // `DWORD CALLBACK(PVOID Function)`: the context arrives in RCX,
                // not a callback instance.
                queue_user_work: true,
            },
        );
    }
    poll_threadpool(&mut *ctx.engine, &mut *ctx.state);
    ctx.state.process.last_error = 0;
    ctx.finish(1)
}

/// `HANDLE RegisterWaitForSingleObject(PHANDLE phNewWaitObject, HANDLE hObject,
/// WAITORTIMERCALLBACK Callback, PVOID Context, ULONG dwMilliseconds, ULONG dwFlags)`
pub(crate) fn handle_register_wait_for_single_object(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let out_ptr = ctx.engine.read_rcx()?;
    let target = ctx.engine.read_rdx()?;
    let callback = ctx.engine.read_r8()?;
    let parameter = ctx.engine.read_r9()?;
    let timeout_raw = arg(&mut *ctx.engine, 4).unwrap_or(0);
    let flags_raw = arg(&mut *ctx.engine, 5).unwrap_or(0);
    let timeout_ms = low_u32(timeout_raw, "RegisterWait timeout")?;
    let flags = low_u32(flags_raw, "RegisterWait flags")?;
    if out_ptr == 0 || target == 0 || callback == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    // WT_EXECUTEONLYONCE: fire once; otherwise re-arm after every signal.
    let once = (flags & 0x0000_0008) != 0;
    let runtime = Arc::clone(ctx.state.os_floor().threadpool());
    let handle = {
        let mut tp = tp_lock(&runtime);
        let handle = tp.alloc();
        tp.waits.insert(
            handle,
            TpWait {
                callback,
                parameter,
                target,
                deadline: arm_deadline(timeout_ms),
                armed: true,
                rearm: !once,
                timeout_ms,
                register_wait: true,
                running: 0,
            },
        );
        handle
    };
    write_u64(&mut *ctx.engine, out_ptr, handle)?;
    ctx.state.process.last_error = 0;
    ctx.finish(1)
}

/// `BOOL UnregisterWait(HANDLE WaitHandle)` / `BOOL UnregisterWaitEx(HANDLE, HANDLE CompletionEvent)`
pub(crate) fn handle_unregister_wait(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let runtime = Arc::clone(ctx.state.os_floor().threadpool());
    // Windows invalidates the wait handle: a second unregister fails with
    // ERROR_INVALID_HANDLE, and any callback still running simply finds no
    // object to account itself against.
    let found = tp_lock(&runtime).waits.remove(&handle).is_some();
    if !found {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    }
    ctx.state.process.last_error = 0;
    ctx.finish(1)
}

/// `PTP_POOL CreateThreadpool(PVOID reserved)` and
/// `PTP_CLEANUP_GROUP CreateThreadpoolCleanupGroup(void)`.
///
/// Both hand back an opaque handle. WIE runs every callback on the one
/// process-wide pool, so the pool and cleanup-group record carries no state
/// beyond its own existence.
pub(crate) fn handle_tp_create_pool(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let os = ctx.state.os_floor();
    let handle = os.alloc_handle();
    let _inserted = os.pools.insert(handle);
    ctx.state.process.last_error = 0;
    ctx.finish(handle)
}

/// `void CloseThreadpool(PTP_POOL ptpp)` / `void CloseThreadpoolCleanupGroup(...)`.
pub(crate) fn handle_tp_close(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let _removed = ctx.state.os_floor().pools.remove(&handle);
    ctx.finish(0)
}

/// Threadpool entry points with no work to do in WIE: callback-set accessors,
/// pool bindings, and the "when this callback returns" actions.
pub(crate) fn handle_tp_noop_void(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}

/// Threadpool predicating calls that answer TRUE (`SetThreadpoolThreadMinimum`,
/// `CallbackMayRunLong`-family acceptance).
pub(crate) fn handle_tp_noop_true(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(1)
}

// ── Job Objects ─────────────────────────────────────────────────────────────

pub(crate) fn handle_open_job_object_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let name_va = ctx.engine.read_r8()?;
    if name_va == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let key = read_wide_string_from_cpu(&mut *ctx.engine, name_va, 256)?.to_ascii_lowercase();
    if let Some(&handle) = ctx.state.os_floor().jobs_by_name.get(&key) {
        ctx.finish(handle)
    } else {
        ctx.state.set_last_error(ERROR_FILE_NOT_FOUND);
        ctx.finish(0)
    }
}

pub(crate) fn handle_open_job_object_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let name_va = ctx.engine.read_r8()?;
    if name_va == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let key = read_ansi_string_from_cpu(&mut *ctx.engine, name_va, 256)?.to_ascii_lowercase();
    if let Some(&handle) = ctx.state.os_floor().jobs_by_name.get(&key) {
        ctx.finish(handle)
    } else {
        ctx.state.set_last_error(ERROR_FILE_NOT_FOUND);
        ctx.finish(0)
    }
}

pub(crate) fn handle_set_information_job_object(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let job_handle = ctx.engine.read_rcx()?;
    let _class = ctx.engine.read_rdx()?;
    let info_va = ctx.engine.read_r8()?;
    let info_len = usize::try_from(low_u32(
        ctx.engine.read_r9()?,
        "SetInformationJobObject len",
    )?)
    .unwrap_or(0);
    let mut data = vec![0u8; info_len.min(4096)];
    if !data.is_empty() && info_va != 0 {
        ctx.engine.mem_read(info_va, &mut data)?;
    }
    let Some(job) = ctx.state.os_floor().jobs.get_mut(&job_handle) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    job.limit_info = data;
    ctx.finish(1)
}

pub(crate) fn handle_query_information_job_object(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let job_handle = ctx.engine.read_rcx()?;
    let _class = ctx.engine.read_rdx()?;
    let info_va = ctx.engine.read_r8()?;
    let info_len = usize::try_from(low_u32(
        ctx.engine.read_r9()?,
        "QueryInformationJobObject len",
    )?)
    .unwrap_or(0);
    let ret_len_ptr = arg(&mut *ctx.engine, 4)?;
    let stored = {
        let Some(job) = ctx.state.os_floor().jobs.get(&job_handle) else {
            ctx.state.set_last_error(ERROR_INVALID_HANDLE);
            return ctx.finish(0);
        };
        job.limit_info.clone()
    };
    let copy_len = stored.len().min(info_len);
    if info_va != 0 && info_len > 0 {
        let mut buf = vec![0u8; info_len.min(4096)];
        buf[..copy_len].copy_from_slice(&stored[..copy_len]);
        ctx.engine.mem_write(info_va, &buf)?;
    }
    if ret_len_ptr != 0 {
        write_u32(
            &mut *ctx.engine,
            ret_len_ptr,
            u32::try_from(copy_len).unwrap_or(0),
        )?;
    }
    ctx.finish(1)
}

pub(crate) fn handle_terminate_job_object(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let job_handle = ctx.engine.read_rcx()?;
    let Some(job) = ctx.state.os_floor().jobs.get_mut(&job_handle) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    job.processes.clear();
    ctx.finish(1)
}

pub(crate) fn handle_is_process_in_job(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let proc_handle = ctx.engine.read_rcx()?;
    let job_handle = ctx.engine.read_rdx()?;
    let result_ptr = ctx.engine.read_r8()?;
    if result_ptr == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let in_job = if job_handle == 0 {
        ctx.state
            .os_floor()
            .jobs
            .values()
            .any(|j| j.processes.contains(&proc_handle))
    } else {
        ctx.state
            .os_floor()
            .jobs
            .get(&job_handle)
            .is_some_and(|j| j.processes.contains(&proc_handle))
    };
    write_u32(&mut *ctx.engine, result_ptr, u32::from(in_job))?;
    ctx.finish(1)
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::as_conversions,
    clippy::panic
)]
mod tests {
    use super::*;
    use crate::WinApiState;
    use crate::test_support::{test_engine, test_environment, test_state};
    use wie_cpu::IcedCpu;

    /// Where the tests stage a wide pipe name.
    const NAME_SCRATCH: u64 = 0x8000;
    /// Where the tests stage data buffers.
    const DATA_SCRATCH: u64 = 0x9000;
    const PIPE_NAME: &str = r"\\.\pipe\wie-test";
    /// `PIPE_ACCESS_DUPLEX`.
    const DUPLEX: u64 = 0x3;

    /// One guest CPU + state pair, with the stack pointer reset per dispatch so
    /// every handler sees a fresh Win64 call frame.
    struct Harness {
        engine: IcedCpu,
        state: WinApiState,
        rsp: u64,
        /// The state's threadpool runtime, held so a guard can outlive the
        /// state borrow the accessor needs.
        runtime: Arc<Mutex<TpRuntime>>,
    }

    impl Harness {
        fn new() -> Self {
            let mut engine = test_engine();
            let rsp = engine.read_rsp().expect("read the fixture stack pointer");
            let mut state = test_state();
            let runtime = Arc::clone(state.os_floor().threadpool());
            Self {
                engine,
                state,
                rsp,
                runtime,
            }
        }

        fn set_regs(&mut self, rcx: u64, rdx: u64, r8: u64, r9: u64) {
            self.engine.write_rcx(rcx).expect("rcx");
            self.engine.write_rdx(rdx).expect("rdx");
            self.engine.write_r8(r8).expect("r8");
            self.engine.write_r9(r9).expect("r9");
        }

        /// Win64 stack arguments `n >= 4`, at `[rsp+0x28]` and up.
        fn stack_args(&mut self, args: &[u64]) {
            for (index, value) in args.iter().enumerate() {
                let address = self.rsp + 0x28 + (index as u64) * 8;
                self.engine
                    .mem_write(address, &value.to_le_bytes())
                    .expect("write stack argument");
            }
        }

        fn write_wide(&mut self, va: u64, text: &str) {
            let mut bytes = Vec::new();
            for unit in text.encode_utf16() {
                bytes.extend_from_slice(&unit.to_le_bytes());
            }
            bytes.extend_from_slice(&[0, 0]);
            self.engine
                .mem_write(va, &bytes)
                .expect("write wide string");
        }

        fn write_bytes(&mut self, va: u64, data: &[u8]) {
            self.engine.mem_write(va, data).expect("write buffer");
        }

        fn read_bytes(&mut self, va: u64, len: usize) -> Vec<u8> {
            let mut out = vec![0_u8; len];
            self.engine.mem_read(va, &mut out).expect("read buffer");
            out
        }

        fn read_u32_at(&mut self, va: u64) -> u32 {
            read_u32(&mut self.engine, va).expect("read u32")
        }

        /// Run one handler and return its RAX, or the control signal it raised.
        fn call(
            &mut self,
            handler: impl FnOnce(&mut HandlerContext<'_>) -> Result<WinApiHandlerResult>,
        ) -> std::result::Result<u64, crate::WinApiControlSignal> {
            self.engine.write_rsp(self.rsp).expect("reset rsp");
            let mut ctx =
                HandlerContext::new(&mut self.engine, test_environment(), &mut self.state);
            match handler(&mut ctx) {
                Ok(result) => Ok(result.return_value),
                Err(error) => match error.downcast::<crate::WinApiControlSignal>() {
                    Ok(signal) => Err(signal),
                    Err(other) => panic!("handler failed: {other}"),
                },
            }
        }

        fn call_ok(
            &mut self,
            handler: impl FnOnce(&mut HandlerContext<'_>) -> Result<WinApiHandlerResult>,
        ) -> u64 {
            self.call(handler).expect("handler must complete")
        }

        /// Create a server end of [`PIPE_NAME`].
        fn create_server(&mut self, pipe_mode: u64) -> u64 {
            self.write_wide(NAME_SCRATCH, PIPE_NAME);
            self.set_regs(
                NAME_SCRATCH,
                DUPLEX,
                pipe_mode,
                u64::from(PIPE_UNLIMITED_INSTANCES),
            );
            self.stack_args(&[4096, 4096, 1000, 0]);
            self.call_ok(handle_create_named_pipe_w)
        }

        /// Open a client end through the `CreateFileW` route.
        fn open_client(&mut self) -> u64 {
            self.write_wide(NAME_SCRATCH, PIPE_NAME);
            self.set_regs(NAME_SCRATCH, 0, 0, 0);
            self.call_ok(|ctx| handle_create_pipe_client(ctx, PIPE_NAME))
        }

        fn pipe_write(&mut self, handle: u64, data: &[u8]) -> u64 {
            let len = u64::try_from(data.len()).expect("length");
            self.write_bytes(DATA_SCRATCH, data);
            self.set_regs(handle, DATA_SCRATCH, len, 0);
            self.call(|ctx| handle_pipe_write(ctx, handle, DATA_SCRATCH, len, 0))
                .expect("pipe write must not block when the ring has room")
        }

        fn pipe_read(
            &mut self,
            handle: u64,
            len: usize,
            count_out: u64,
        ) -> std::result::Result<u64, crate::WinApiControlSignal> {
            let want = u64::try_from(len).expect("length");
            self.set_regs(handle, DATA_SCRATCH, want, count_out);
            self.call(|ctx| handle_pipe_read(ctx, handle, DATA_SCRATCH, want, count_out))
        }

        /// The threadpool runtime, locked.
        fn threadpool(&self) -> MutexGuard<'_, TpRuntime> {
            self.runtime.lock().expect("threadpool lock")
        }
    }

    // ── Pipes: byte mode ────────────────────────────────────────────────────

    #[test]
    fn named_pipe_byte_mode_round_trips_through_read_and_write_file() {
        let mut h = Harness::new();
        let server = h.create_server(0);
        assert!(server >= FIRST_OS_FLOOR_HANDLE, "server handle {server:#x}");
        let client = h.open_client();
        assert!(client >= FIRST_OS_FLOOR_HANDLE, "client handle {client:#x}");
        assert_ne!(server, client);

        // client → server, through the real ReadFile/WriteFile handlers.
        h.write_bytes(DATA_SCRATCH, b"ping");
        h.set_regs(client, DATA_SCRATCH, 4, 0);
        assert_eq!(
            h.call_ok(crate::kernel32::file_io::handle_write_file),
            1,
            "WriteFile on a pipe end must succeed"
        );

        let count_va = 0xA000;
        h.set_regs(server, DATA_SCRATCH, 8, count_va);
        assert_eq!(
            h.call_ok(crate::kernel32::file_io::handle_read_file),
            1,
            "ReadFile must take the queued bytes"
        );
        assert_eq!(h.read_u32_at(count_va), 4, "one write, four bytes");
        assert_eq!(h.read_bytes(DATA_SCRATCH, 4), b"ping");

        // server → client.
        h.pipe_write(server, b"pong!!");
        let count_va = 0xA010;
        assert_eq!(
            h.pipe_read(client, 16, count_va)
                .expect("read must not block"),
            1
        );
        assert_eq!(h.read_u32_at(count_va), 6);
        assert_eq!(h.read_bytes(DATA_SCRATCH, 6), b"pong!!");
    }

    #[test]
    fn named_pipe_byte_mode_reads_concatenate_writes() {
        let mut h = Harness::new();
        let server = h.create_server(0);
        let client = h.open_client();
        h.pipe_write(client, b"abc");
        h.pipe_write(client, b"de");

        let count_va = 0xA020;
        assert_eq!(h.pipe_read(server, 2, count_va).expect("read"), 1);
        assert_eq!(h.read_bytes(DATA_SCRATCH, 2), b"ab");
        assert_eq!(h.pipe_read(server, 8, count_va).expect("read"), 1);
        assert_eq!(
            h.read_u32_at(count_va),
            3,
            "the remainder spans both writes"
        );
        assert_eq!(h.read_bytes(DATA_SCRATCH, 3), b"cde");
    }

    // ── Pipes: message mode ─────────────────────────────────────────────────

    #[test]
    fn named_pipe_message_mode_reports_more_data_and_keeps_the_remainder() {
        let mut h = Harness::new();
        // PIPE_TYPE_MESSAGE (0x4) with PIPE_READMODE_MESSAGE (0x2).
        let server = h.create_server(0x0000_0006);
        let client = h.open_client();
        h.pipe_write(client, b"0123456789");

        let count_va = 0xA030;
        // A short buffer takes what fits and reports ERROR_MORE_DATA.
        assert_eq!(h.pipe_read(server, 4, count_va).expect("read"), 0);
        assert_eq!(h.state.process.last_error, ERROR_MORE_DATA);
        assert_eq!(h.read_u32_at(count_va), 4);
        assert_eq!(h.read_bytes(DATA_SCRATCH, 4), b"0123");

        // The rest of the SAME message is still at the head of the ring.
        assert_eq!(h.pipe_read(server, 16, count_va).expect("read"), 1);
        assert_eq!(h.state.process.last_error, 0);
        assert_eq!(h.read_u32_at(count_va), 6);
        assert_eq!(h.read_bytes(DATA_SCRATCH, 6), b"456789");
    }

    #[test]
    fn named_pipe_message_mode_reads_one_message_at_a_time() {
        let mut h = Harness::new();
        let server = h.create_server(0x0000_0006);
        let client = h.open_client();
        h.pipe_write(client, b"first");
        h.pipe_write(client, b"second");

        let count_va = 0xA040;
        assert_eq!(h.pipe_read(server, 32, count_va).expect("read"), 1);
        assert_eq!(h.read_u32_at(count_va), 5, "one message per read");
        assert_eq!(h.read_bytes(DATA_SCRATCH, 5), b"first");
        assert_eq!(h.pipe_read(server, 32, count_va).expect("read"), 1);
        assert_eq!(h.read_bytes(DATA_SCRATCH, 6), b"second");
    }

    // ── Pipes: peek ─────────────────────────────────────────────────────────

    #[test]
    fn named_pipe_peek_reports_availability_without_consuming() {
        let mut h = Harness::new();
        let server = h.create_server(0);
        let client = h.open_client();
        h.pipe_write(client, b"peekaboo");

        let count_va = 0xA050;
        let total_va = 0xA054;
        let left_va = 0xA058;
        h.write_bytes(DATA_SCRATCH, &[0; 16]);
        h.set_regs(server, DATA_SCRATCH, 4, count_va);
        h.stack_args(&[total_va, left_va]);
        assert_eq!(h.call_ok(handle_peek_named_pipe), 1);
        assert_eq!(h.read_u32_at(count_va), 4, "peek copies into the buffer");
        assert_eq!(h.read_u32_at(total_va), 8, "everything is still available");
        assert_eq!(
            h.read_u32_at(left_va),
            0,
            "byte mode reports no message left"
        );
        assert_eq!(h.read_bytes(DATA_SCRATCH, 4), b"peek");

        // Peeking consumed nothing: the full 8 bytes are still readable.
        assert_eq!(h.pipe_read(server, 16, 0).expect("read"), 1);
        assert_eq!(h.read_bytes(DATA_SCRATCH, 8), b"peekaboo");
    }

    #[test]
    fn named_pipe_peek_reports_bytes_left_in_a_message() {
        let mut h = Harness::new();
        let server = h.create_server(0x0000_0006);
        let client = h.open_client();
        h.pipe_write(client, b"abcdef");
        h.pipe_write(client, b"gh");

        let count_va = 0xA060;
        let total_va = 0xA064;
        let left_va = 0xA068;
        h.set_regs(server, 0, 0, count_va);
        h.stack_args(&[total_va, left_va]);
        assert_eq!(h.call_ok(handle_peek_named_pipe), 1);
        assert_eq!(h.read_u32_at(count_va), 0, "a null buffer copies nothing");
        assert_eq!(h.read_u32_at(total_va), 8);
        assert_eq!(h.read_u32_at(left_va), 6, "the head message is six bytes");
    }

    // ── Pipes: transact ─────────────────────────────────────────────────────

    #[test]
    fn named_pipe_transact_writes_the_request_then_reads_one_reply() {
        let mut h = Harness::new();
        let server = h.create_server(0x0000_0006);
        let client = h.open_client();
        // The reply is already waiting on the server→client ring, so the client
        // transaction completes without a second guest thread.
        h.pipe_write(server, b"pong");

        let in_va = 0xB000;
        let out_va = 0xB100;
        let read_va = 0xB200;
        h.write_bytes(in_va, b"ping");
        h.set_regs(client, in_va, 4, out_va);
        h.stack_args(&[16, read_va, 0]);
        assert_eq!(
            h.call_ok(handle_transact_named_pipe),
            1,
            "TransactNamedPipe"
        );
        assert_eq!(h.read_u32_at(read_va), 4);
        assert_eq!(h.read_bytes(out_va, 4), b"pong");

        // The request landed on the server end's ring.
        let count_va = 0xB300;
        assert_eq!(h.pipe_read(server, 16, count_va).expect("read"), 1);
        assert_eq!(h.read_u32_at(count_va), 4);
        assert_eq!(h.read_bytes(DATA_SCRATCH, 4), b"ping");
    }

    #[test]
    fn named_pipe_transact_parks_until_the_reply_arrives() {
        let mut h = Harness::new();
        let server = h.create_server(0x0000_0006);
        let client = h.open_client();

        let in_va = 0xB000;
        let out_va = 0xB100;
        h.write_bytes(in_va, b"ping");
        h.set_regs(client, in_va, 4, out_va);
        h.stack_args(&[16, 0, 0]);
        let first = h.call(handle_transact_named_pipe);
        assert!(
            matches!(
                first,
                Err(crate::WinApiControlSignal::HostPark {
                    reason: crate::HostParkReason::PthreadWait
                })
            ),
            "a transaction with no reply must park and re-enter, got {first:?}"
        );
        // The write half already happened; the retry must not duplicate it.
        let count_va = 0xB300;
        assert_eq!(h.pipe_read(server, 16, count_va).expect("read"), 1);
        assert_eq!(h.read_u32_at(count_va), 4);

        // The server answers, and the re-entry completes with the reply.
        h.pipe_write(server, b"pong");
        h.set_regs(client, in_va, 4, out_va);
        h.stack_args(&[16, 0, 0]);
        assert_eq!(h.call_ok(handle_transact_named_pipe), 1);
        assert_eq!(h.read_bytes(out_va, 4), b"pong");
    }

    // ── Pipes: lifecycle ────────────────────────────────────────────────────

    #[test]
    fn named_pipe_connect_reports_an_attached_client_and_disconnect_breaks_both_ends() {
        let mut h = Harness::new();
        let server = h.create_server(0);
        // Before a client attaches, connecting blocks.
        h.set_regs(server, 0, 0, 0);
        assert!(
            h.call(handle_connect_named_pipe).is_err(),
            "ConnectNamedPipe must park while no client is attached"
        );

        let client = h.open_client();
        h.set_regs(server, 0, 0, 0);
        assert_eq!(h.call_ok(handle_connect_named_pipe), 0);
        assert_eq!(h.state.process.last_error, ERROR_PIPE_CONNECTED);

        h.pipe_write(client, b"pending");
        h.set_regs(server, 0, 0, 0);
        assert_eq!(h.call_ok(handle_disconnect_named_pipe), 1);
        // Undelivered bytes belonged to the dropped connection.
        let count_va = 0xA070;
        assert_eq!(
            h.pipe_read(server, 16, count_va)
                .expect("read must not park"),
            0
        );
        assert_eq!(h.state.process.last_error, ERROR_PIPE_NOT_CONNECTED);

        // Closing the server end breaks the client's side instead.
        h.set_regs(server, 0, 0, 0);
        assert_eq!(h.call_ok(crate::kernel32::file_io::handle_close_handle), 1);
        let count_va = 0xA074;
        assert_eq!(
            h.pipe_read(client, 16, count_va)
                .expect("read must not park"),
            0
        );
        assert_eq!(h.state.process.last_error, ERROR_BROKEN_PIPE);
    }

    #[test]
    fn named_pipe_wait_reports_missing_names_and_free_instances() {
        let mut h = Harness::new();
        h.write_wide(NAME_SCRATCH, r"\\.\pipe\nobody");
        h.set_regs(NAME_SCRATCH, 0, 0, 0);
        assert_eq!(h.call_ok(handle_wait_named_pipe_w), 0);
        assert_eq!(h.state.process.last_error, ERROR_FILE_NOT_FOUND);

        let _server = h.create_server(0);
        h.set_regs(NAME_SCRATCH, 0, 0, 0);
        assert_eq!(h.call_ok(handle_wait_named_pipe_w), 1);

        // With the one instance attached there is nothing free to wait for.
        let _client = h.open_client();
        h.set_regs(NAME_SCRATCH, 0, 0, 0);
        assert!(
            h.call(handle_wait_named_pipe_w).is_err(),
            "WaitNamedPipe must park once every instance is attached"
        );
    }

    #[test]
    fn named_pipe_info_and_handle_state_describe_the_end() {
        let mut h = Harness::new();
        let server = h.create_server(0x0000_0006);

        let flags_va = 0xA080;
        let out_va = 0xA084;
        let in_va = 0xA088;
        let max_va = 0xA08C;
        h.set_regs(server, flags_va, out_va, in_va);
        h.stack_args(&[max_va]);
        assert_eq!(h.call_ok(handle_get_named_pipe_info), 1);
        let flags = h.read_u32_at(flags_va);
        assert_ne!(flags & 0x0000_0001, 0, "PIPE_SERVER_END");
        assert_ne!(flags & 0x0000_0004, 0, "PIPE_TYPE_MESSAGE");
        assert_eq!(h.read_u32_at(out_va), 4096);
        assert_eq!(h.read_u32_at(in_va), 4096);
        assert_eq!(h.read_u32_at(max_va), 255);

        // Switch the handle to message reads and PIPE_NOWAIT.
        let mode_va = 0xA090;
        h.write_bytes(
            mode_va,
            &(PIPE_READMODE_MESSAGE | PIPE_NOWAIT).to_le_bytes(),
        );
        h.set_regs(server, mode_va, 0, 0);
        assert_eq!(h.call_ok(handle_set_named_pipe_handle_state), 1);

        let state_va = 0xA094;
        h.set_regs(server, state_va, 0, 0);
        assert_eq!(h.call_ok(handle_get_named_pipe_handle_state_w), 1);
        assert_eq!(h.read_u32_at(state_va), PIPE_READMODE_MESSAGE | PIPE_NOWAIT);
    }

    #[test]
    fn named_pipe_nowait_read_returns_zero_bytes_instead_of_blocking() {
        let mut h = Harness::new();
        // PIPE_NOWAIT (0x1) in the pipe mode.
        let server = h.create_server(0x0000_0001);
        let _client = h.open_client();
        let count_va = 0xA0A0;
        assert_eq!(h.pipe_read(server, 8, count_va).expect("nowait read"), 1);
        assert_eq!(h.read_u32_at(count_va), 0);
        assert_eq!(h.state.process.last_error, 0);
    }

    #[test]
    fn pipe_ring_blocking_write_waits_for_room() {
        let mut ring = PipeRing::new(8);
        assert!(ring.try_push(&[1, 2, 3, 4, 5, 6]));
        assert!(!ring.try_push(&[7, 8, 9]), "six of eight bytes are taken");
        assert_eq!(ring.space(), 2);
        let mut out = [0_u8; 2];
        assert_eq!(ring.read_bytes_into(&mut out), 2);
        assert_eq!(out, [1, 2]);
        assert!(ring.try_push(&[7, 8, 9]), "room appeared after the read");
    }

    // ── Threadpool ──────────────────────────────────────────────────────────

    const CALLBACK: u64 = 0x4000;
    const PARAMETER: u64 = 0x1234_5678;

    fn alloc_work(h: &mut Harness, out_va: u64) -> u64 {
        h.set_regs(out_va, CALLBACK, PARAMETER, 0);
        assert_eq!(h.call_ok(handle_tp_alloc_work), 0);
        read_u64(&mut h.engine, out_va).expect("work handle")
    }

    #[test]
    fn threadpool_posted_work_runs_on_a_guest_thread_with_the_work_abi() {
        let mut h = Harness::new();
        let out_va = 0xC000;
        let work = alloc_work(&mut h, out_va);
        assert!(work >= FIRST_OS_FLOOR_HANDLE, "work handle {work:#x}");

        h.set_regs(work, 0, 0, 0);
        assert_eq!(h.call_ok(handle_tp_post_work), 0);

        // The post manufactured exactly one guest thread start.
        assert_eq!(h.state.kernel.sync.pending_spawns.len(), 1);
        let spawn = h.state.kernel.sync.pending_spawns[0].clone();
        assert_eq!(spawn.start_address, CALLBACK, "RIP is the callback");
        let context = h
            .state
            .saved_thread_context(spawn.tid)
            .expect("a saved context for the callback thread");
        assert_eq!(context.rip, CALLBACK);
        assert_eq!(context.gpr[1], TP_CALLBACK_INSTANCE, "RCX = instance");
        assert_eq!(context.gpr[2], PARAMETER, "RDX = parameter");
        assert_eq!(context.gpr[8], work, "R8 = the work object");
    }

    #[test]
    fn threadpool_wait_for_work_callbacks_blocks_until_the_thread_exits() {
        let mut h = Harness::new();
        let out_va = 0xC008;
        let work = alloc_work(&mut h, out_va);
        h.set_regs(work, 0, 0, 0);
        h.call_ok(handle_tp_post_work);
        let tid = h.state.kernel.sync.pending_spawns[0].tid;

        // A running callback keeps the waiter parked.
        h.set_regs(work, 0, 0, 0);
        let parked = h.call(handle_tp_wait_for_work_callbacks);
        assert!(parked.is_err(), "a running callback must park the waiter");

        // The thread returning releases it.
        h.state.finish_thread_object(tid, 0);
        h.set_regs(work, 0, 0, 0);
        assert_eq!(h.call_ok(handle_tp_wait_for_work_callbacks), 0);
    }

    #[test]
    fn threadpool_wait_for_work_callbacks_with_cancel_drops_queued_posts() {
        let mut h = Harness::new();
        let out_va = 0xC010;
        let work = alloc_work(&mut h, out_va);
        // Fill the concurrency budget so a further post stays queued.
        for _ in 0..TP_MAX_CONCURRENT_CALLBACKS {
            let out = 0xC100;
            let other = alloc_work(&mut h, out);
            h.set_regs(other, 0, 0, 0);
            h.call_ok(handle_tp_post_work);
        }
        h.set_regs(work, 0, 0, 0);
        h.call_ok(handle_tp_post_work);
        let queued_before = {
            let tp = h.threadpool();
            tp.works.get(&work).map_or(0, |w| w.queued)
        };
        assert_eq!(queued_before, 1, "the sixth post waits for a slot");

        h.set_regs(work, 1, 0, 0);
        let _ignored = h.call(handle_tp_wait_for_work_callbacks);
        let queued_after = {
            let tp = h.threadpool();
            tp.works.get(&work).map_or(0, |w| w.queued)
        };
        assert_eq!(queued_after, 0, "cancel drops what has not started");
    }

    #[test]
    fn threadpool_timer_fires_once_and_reports_whether_it_is_set() {
        let mut h = Harness::new();
        let out_va = 0xC018;
        h.set_regs(out_va, CALLBACK, PARAMETER, 0);
        assert_eq!(h.call_ok(handle_tp_alloc_timer), 0);
        let timer = read_u64(&mut h.engine, out_va).expect("timer handle");

        let due_va = 0xC020;
        // A zero due time means "now", in 100 ns units.
        h.write_bytes(due_va, &0_u64.to_le_bytes());
        h.set_regs(timer, due_va, 0, 0);
        let _ = h.call_ok(handle_tp_set_timer);

        // The due timer became a callback thread start.
        assert_eq!(h.state.kernel.sync.pending_spawns.len(), 1);
        let spawn = h.state.kernel.sync.pending_spawns[0].clone();
        assert_eq!(spawn.start_address, CALLBACK);
        let context = h
            .state
            .saved_thread_context(spawn.tid)
            .expect("timer context");
        assert_eq!(context.gpr[2], PARAMETER, "RDX = parameter");
        assert_eq!(context.gpr[8], timer, "R8 = the timer object");

        // It is one-shot: the timer disarms itself when it fires.
        h.set_regs(timer, 0, 0, 0);
        assert_eq!(h.call_ok(handle_tp_is_timer_set), 0);
    }

    #[test]
    fn threadpool_is_timer_set_reports_an_armed_timer() {
        let mut h = Harness::new();
        let out_va = 0xC028;
        h.set_regs(out_va, CALLBACK, PARAMETER, 0);
        h.call_ok(handle_tp_alloc_timer);
        let timer = read_u64(&mut h.engine, out_va).expect("timer handle");

        let due_va = 0xC030;
        // One second in the future, in 100 ns units.
        h.write_bytes(due_va, &10_000_000_u64.to_le_bytes());
        h.set_regs(timer, due_va, 0, 0);
        let _ = h.call_ok(handle_tp_set_timer);

        h.set_regs(timer, 0, 0, 0);
        assert_eq!(h.call_ok(handle_tp_is_timer_set), 1);
        assert!(h.state.kernel.sync.pending_spawns.is_empty(), "not due yet");

        // A null due time stops it.
        h.set_regs(timer, 0, 0, 0);
        let _ = h.call_ok(handle_tp_set_timer);
        h.set_regs(timer, 0, 0, 0);
        assert_eq!(h.call_ok(handle_tp_is_timer_set), 0);
    }

    #[test]
    fn threadpool_periodic_timer_rearms_after_firing() {
        let mut h = Harness::new();
        let out_va = 0xC038;
        h.set_regs(out_va, CALLBACK, PARAMETER, 0);
        h.call_ok(handle_tp_alloc_timer);
        let timer = read_u64(&mut h.engine, out_va).expect("timer handle");

        let due_va = 0xC040;
        h.write_bytes(due_va, &0_u64.to_le_bytes());
        h.set_regs(timer, due_va, 25, 0);
        let _ = h.call_ok(handle_tp_set_timer);
        h.set_regs(timer, 0, 0, 0);
        assert_eq!(
            h.call_ok(handle_tp_is_timer_set),
            1,
            "a periodic timer stays armed"
        );
    }

    #[test]
    fn threadpool_register_wait_fires_on_a_signalled_handle() {
        let mut h = Harness::new();
        let (event, _object) = h.state.kernel.sync.register_event(true, true);
        let out_va = 0xC048;
        h.set_regs(out_va, event, CALLBACK, PARAMETER);
        h.stack_args(&[u64::from(crate::INFINITE), 0]);
        assert_eq!(h.call_ok(handle_register_wait_for_single_object), 1);
        let wait = read_u64(&mut h.engine, out_va).expect("wait handle");

        poll_threadpool(&mut h.engine, &mut h.state);
        assert_eq!(h.state.kernel.sync.pending_spawns.len(), 1);
        let spawn = h.state.kernel.sync.pending_spawns[0].clone();
        let context = h
            .state
            .saved_thread_context(spawn.tid)
            .expect("wait context");
        assert_eq!(context.gpr[1], PARAMETER, "RCX = lpParameter");
        assert_eq!(
            context.gpr[2], 0,
            "RDX = FALSE (the wait fired, not the timeout)"
        );
        assert_eq!(spawn.start_address, CALLBACK);

        // Without WT_EXECUTEONLYONCE the registration re-arms.
        let armed = {
            let tp = h.threadpool();
            tp.waits.get(&wait).is_some_and(|w| w.armed)
        };
        assert!(armed, "a register-wait re-arms after each signal");

        // UnregisterWait disarms it.
        h.set_regs(wait, 0, 0, 0);
        assert_eq!(h.call_ok(handle_unregister_wait), 1);
        h.set_regs(wait, 0, 0, 0);
        assert_eq!(h.call_ok(handle_unregister_wait), 0);
        assert_eq!(h.state.process.last_error, ERROR_INVALID_HANDLE);
    }

    #[test]
    fn threadpool_register_wait_times_out_into_the_callback() {
        let mut h = Harness::new();
        // A manual-reset event that never fires: only the timeout can.
        let (event, _object) = h.state.kernel.sync.register_event(true, false);
        let out_va = 0xC050;
        h.set_regs(out_va, event, CALLBACK, PARAMETER);
        h.stack_args(&[0, 0x0000_0008]); // 0 = INFINITE...
        h.call_ok(handle_register_wait_for_single_object);
        let wait = read_u64(&mut h.engine, out_va).expect("wait handle");

        // ...so re-arm it with a deadline that has already passed.
        {
            let mut tp = h.threadpool();
            let armed = tp.waits.get_mut(&wait).expect("wait object");
            armed.timeout_ms = 1;
            armed.deadline = Some(Instant::now());
        }
        poll_threadpool(&mut h.engine, &mut h.state);
        assert_eq!(h.state.kernel.sync.pending_spawns.len(), 1);
        let spawn = h.state.kernel.sync.pending_spawns[0].clone();
        let context = h
            .state
            .saved_thread_context(spawn.tid)
            .expect("wait context");
        assert_eq!(context.gpr[2], 1, "RDX = TRUE: the timeout fired");
    }

    #[test]
    fn threadpool_simple_post_and_queue_user_work_item_use_their_own_argument_layouts() {
        let mut h = Harness::new();

        // TpSimpleTryPost: (instance, context) — no object argument.
        h.set_regs(CALLBACK, PARAMETER, 0, 0);
        assert_eq!(h.call_ok(handle_tp_simple_try_post), 1);
        assert_eq!(h.state.kernel.sync.pending_spawns.len(), 1);
        let spawn = h.state.kernel.sync.pending_spawns[0].clone();
        let context = h
            .state
            .saved_thread_context(spawn.tid)
            .expect("simple context");
        assert_eq!(context.gpr[1], TP_CALLBACK_INSTANCE);
        assert_eq!(context.gpr[2], PARAMETER);
        assert_eq!(context.gpr[8], 0);

        // QueueUserWorkItem: the context arrives in RCX (it is a thread proc).
        h.state.kernel.sync.pending_spawns.clear();
        h.set_regs(CALLBACK, PARAMETER, 0, 0);
        assert_eq!(h.call_ok(handle_queue_user_work_item), 1);
        assert_eq!(h.state.kernel.sync.pending_spawns.len(), 1);
        let spawn = h.state.kernel.sync.pending_spawns[0].clone();
        let context = h
            .state
            .saved_thread_context(spawn.tid)
            .expect("work item context");
        assert_eq!(
            context.gpr[1], PARAMETER,
            "RCX = the queue-user-work-item context"
        );
        assert_eq!(context.gpr[2], 0);
    }

    #[test]
    fn threadpool_concurrency_is_capped_and_queued_work_still_runs_later() {
        let mut h = Harness::new();
        let mut works = Vec::new();
        for index in 0..(TP_MAX_CONCURRENT_CALLBACKS + 1) {
            let out_va = 0xC060 + u64::from(index) * 8;
            works.push(alloc_work(&mut h, out_va));
        }
        for work in &works {
            h.set_regs(*work, 0, 0, 0);
            h.call_ok(handle_tp_post_work);
        }
        assert_eq!(
            h.state.kernel.sync.pending_spawns.len(),
            usize::try_from(TP_MAX_CONCURRENT_CALLBACKS).expect("cap"),
            "only the cap's worth of callbacks start"
        );

        // One of them finishing makes room for the queued post on the next poll.
        let first_tid = h.state.kernel.sync.pending_spawns[0].tid;
        h.state.finish_thread_object(first_tid, 0);
        poll_threadpool(&mut h.engine, &mut h.state);
        assert_eq!(
            h.state.kernel.sync.pending_spawns.len(),
            usize::try_from(TP_MAX_CONCURRENT_CALLBACKS).expect("cap") + 1,
            "the queued post starts once a slot frees up"
        );
    }

    #[test]
    fn threadpool_finished_callback_threads_are_reaped() {
        let mut h = Harness::new();
        let out_va = 0xC0A0;
        let work = alloc_work(&mut h, out_va);
        h.set_regs(work, 0, 0, 0);
        h.call_ok(handle_tp_post_work);
        let tid = h.state.kernel.sync.pending_spawns[0].tid;
        assert!(h.state.kernel.threads.contains_tid(tid));

        h.state.finish_thread_object(tid, 0);
        poll_threadpool(&mut h.engine, &mut h.state);
        assert!(
            !h.state.kernel.threads.contains_tid(tid),
            "a returned callback thread leaves no per-thread state behind"
        );
        assert!(
            h.state.kernel.sync.saved_thread_context(tid).is_none(),
            "nor a saved CPU context"
        );
    }

    #[test]
    fn threadpool_rejects_unknown_objects() {
        let mut h = Harness::new();
        h.set_regs(0xDEAD_BEEF, 0, 0, 0);
        assert_eq!(h.call_ok(handle_tp_post_work), 0);
        assert_eq!(h.state.process.last_error, ERROR_INVALID_HANDLE);
        h.set_regs(0xDEAD_BEEF, 0, 0, 0);
        assert_eq!(h.call_ok(handle_tp_release_work), 0);
        assert_eq!(h.state.process.last_error, ERROR_INVALID_HANDLE);
        h.set_regs(0xDEAD_BEEF, 0, 0, 0);
        assert_eq!(h.call_ok(handle_tp_is_timer_set), 0);
    }

    // ── I/O completion ports ────────────────────────────────────────────────
    //
    // These pin the blocking shape of `GetQueuedCompletionStatus(Ex)`: an empty
    // port with a live timeout parks (`HostParkReason::IocpWait`), a post wakes
    // the parked wait and the re-entry dequeues the packet, a spent park answers
    // `WAIT_TIMEOUT`, and a zero timeout never parks at all.

    const PORT_BYTES: u64 = 0xC100;
    const PORT_KEY: u64 = 0xC108;
    const PORT_OVL: u64 = 0xC110;
    const PORT_ENTRIES: u64 = 0xC200;
    const PORT_REMOVED: u64 = 0xC300;

    fn create_port(h: &mut Harness) -> u64 {
        h.set_regs(0, 0, 0, 0);
        let port = h.call_ok(handle_create_io_completion_port);
        assert!(port >= FIRST_OS_FLOOR_HANDLE, "port handle {port:#x}");
        port
    }

    /// Dispatch `GetQueuedCompletionStatus(port, …, timeout_ms)` and return the
    /// park it raised.
    fn park_get_queued_completion_status(
        h: &mut Harness,
        port: u64,
        timeout_ms: u32,
    ) -> crate::WinApiControlSignal {
        h.set_regs(port, PORT_BYTES, PORT_KEY, PORT_OVL);
        h.stack_args(&[u64::from(timeout_ms)]);
        match h.call(handle_get_queued_completion_status) {
            Ok(value) => panic!("an empty port must park, returned {value}"),
            Err(signal) => signal,
        }
    }

    /// Dispatch `GetQueuedCompletionStatusEx(port, entries, 2, &removed, timeout)`.
    fn call_get_queued_completion_status_ex(
        h: &mut Harness,
        port: u64,
        timeout_ms: u32,
    ) -> std::result::Result<u64, crate::WinApiControlSignal> {
        h.set_regs(port, PORT_ENTRIES, 2, PORT_REMOVED);
        h.stack_args(&[u64::from(timeout_ms), 0]);
        h.call(handle_get_queued_completion_status_ex)
    }

    /// An empty port with a live timeout parks instead of answering.
    #[test]
    fn iocp_get_queued_completion_status_parks_on_an_empty_port() {
        let mut h = Harness::new();
        let port = create_port(&mut h);
        let tid = h.state.kernel.threads.current_tid();
        let generation = h
            .state
            .os_floor()
            .iocp_wake(port)
            .expect("the port has a wake")
            .generation();

        match park_get_queued_completion_status(&mut h, port, crate::INFINITE) {
            crate::WinApiControlSignal::HostPark {
                reason:
                    crate::HostParkReason::IocpWait {
                        port: parked,
                        observed_gen,
                        timeout_ms,
                    },
            } => {
                assert_eq!(parked, port, "the park names the port to wake on");
                assert_eq!(
                    timeout_ms,
                    crate::INFINITE,
                    "the guest's timeout rides along"
                );
                assert_eq!(
                    observed_gen, generation,
                    "the handler samples the generation before dropping the WinAPI lock"
                );
            }
            other => panic!("expected HostParkReason::IocpWait, got {other:?}"),
        }
        assert!(
            h.state.os_floor().pending_iocp_park.contains_key(&tid),
            "the park is recorded for the re-entry that resumes this call"
        );
    }

    /// The `Ex` form parks the same way, once it has validated its buffers.
    #[test]
    fn iocp_get_queued_completion_status_ex_parks_on_an_empty_port() {
        let mut h = Harness::new();
        let port = create_port(&mut h);
        let tid = h.state.kernel.threads.current_tid();

        match call_get_queued_completion_status_ex(&mut h, port, crate::INFINITE) {
            Ok(value) => panic!("an empty port must park, returned {value}"),
            Err(crate::WinApiControlSignal::HostPark {
                reason:
                    crate::HostParkReason::IocpWait {
                        port: parked,
                        timeout_ms,
                        ..
                    },
            }) => {
                assert_eq!(parked, port);
                assert_eq!(timeout_ms, crate::INFINITE);
            }
            Err(other) => panic!("expected HostParkReason::IocpWait, got {other:?}"),
        }

        let park = h
            .state
            .os_floor()
            .pending_iocp_park
            .get(&tid)
            .copied()
            .expect("the Ex park is recorded");
        assert_eq!(
            park.max_entries, 2,
            "the re-entry keeps the caller's ulCount, not the singular form's 1"
        );
    }

    /// A post wakes the parked wait, and the re-entry takes the packet.
    ///
    /// This is the whole runtime sequence: handler parks, runtime waits on the
    /// port's `IocpWake` and records `woken`, handler re-enters and dequeues.
    #[test]
    fn iocp_post_wakes_the_parked_wait_and_the_reentry_dequeues() {
        let mut h = Harness::new();
        let port = create_port(&mut h);
        let tid = h.state.kernel.threads.current_tid();
        let observed_gen = match park_get_queued_completion_status(&mut h, port, crate::INFINITE) {
            crate::WinApiControlSignal::HostPark {
                reason: crate::HostParkReason::IocpWait { observed_gen, .. },
            } => observed_gen,
            other => panic!("expected an IocpWait park, got {other:?}"),
        };

        let wake = h.state.os_floor().iocp_wake(port).expect("the port wake");
        let parked = std::thread::spawn(move || {
            let started = Instant::now();
            let woken = wake.wait(observed_gen, crate::INFINITE, || false);
            (woken, started.elapsed())
        });
        // Let the peer reach the condvar: this is a real park, so a post that
        // lands too early would be the lost wakeup the generation guards.
        std::thread::sleep(Duration::from_millis(50));

        h.set_regs(port, 3, 0x0C0D_E000, 0x0000_BEEF);
        assert_eq!(
            h.call_ok(handle_post_queued_completion_status),
            1,
            "PostQueuedCompletionStatus"
        );

        let (woken, waited) = parked.join().expect("parked host thread");
        assert!(woken, "the post must wake the parked wait");
        assert!(
            waited < Duration::from_secs(2),
            "the post must wake it promptly, but it waited {waited:?}"
        );

        // The runtime records what the park learned, then re-enters the handler.
        crate::kernel32::os_floor::finish_iocp_park(&mut h.state, tid, true);
        h.set_regs(port, PORT_BYTES, PORT_KEY, PORT_OVL);
        h.stack_args(&[u64::from(crate::INFINITE)]);
        assert_eq!(
            h.call_ok(handle_get_queued_completion_status),
            1,
            "the re-entry dequeues the posted packet"
        );
        assert_eq!(h.read_u32_at(PORT_BYTES), 3, "bytes transferred");
        assert_eq!(
            read_u64(&mut h.engine, PORT_KEY).expect("completion key"),
            0x0C0D_E000
        );
        assert_eq!(
            read_u64(&mut h.engine, PORT_OVL).expect("overlapped"),
            0x0000_BEEF
        );
        assert!(
            !h.state.os_floor().pending_iocp_park.contains_key(&tid),
            "the answered call leaves no pending park behind"
        );
    }

    /// A park that ended on its deadline answers `WAIT_TIMEOUT`, in both forms.
    #[test]
    fn iocp_park_that_timed_out_answers_wait_timeout() {
        let mut h = Harness::new();
        let port = create_port(&mut h);
        let tid = h.state.kernel.threads.current_tid();

        // Singular form: park, time out, re-enter.
        let _park = park_get_queued_completion_status(&mut h, port, crate::INFINITE);
        crate::kernel32::os_floor::finish_iocp_park(&mut h.state, tid, false);
        h.set_regs(port, PORT_BYTES, PORT_KEY, PORT_OVL);
        h.stack_args(&[u64::from(crate::INFINITE)]);
        assert_eq!(
            h.call_ok(handle_get_queued_completion_status),
            0,
            "a spent park with nothing posted is FALSE"
        );
        assert_eq!(h.state.process.last_error, WAIT_TIMEOUT);
        assert_eq!(
            read_u64(&mut h.engine, PORT_OVL).expect("overlapped"),
            0,
            "lpOverlapped is cleared on timeout"
        );
        assert!(
            !h.state.os_floor().pending_iocp_park.contains_key(&tid),
            "the timeout consumes the park"
        );

        // Ex form: same sequence, with `ulNumEntriesRemoved = 0`.
        match call_get_queued_completion_status_ex(&mut h, port, crate::INFINITE) {
            Err(crate::WinApiControlSignal::HostPark { .. }) => {}
            other => panic!("expected the Ex form to park, got {other:?}"),
        }
        crate::kernel32::os_floor::finish_iocp_park(&mut h.state, tid, false);
        assert_eq!(
            call_get_queued_completion_status_ex(&mut h, port, crate::INFINITE)
                .expect("a spent park completes"),
            0
        );
        assert_eq!(h.state.process.last_error, WAIT_TIMEOUT);
        assert_eq!(h.read_u32_at(PORT_REMOVED), 0, "nothing was removed");
    }

    /// A zero timeout is the documented poll: `WAIT_TIMEOUT`, never a park.
    #[test]
    fn iocp_zero_timeout_never_parks() {
        let mut h = Harness::new();
        let port = create_port(&mut h);
        let tid = h.state.kernel.threads.current_tid();

        h.set_regs(port, PORT_BYTES, PORT_KEY, PORT_OVL);
        h.stack_args(&[0]);
        assert_eq!(
            h.call_ok(handle_get_queued_completion_status),
            0,
            "GetQueuedCompletionStatus(…, 0) polls"
        );
        assert_eq!(h.state.process.last_error, WAIT_TIMEOUT);
        assert!(
            !h.state.os_floor().pending_iocp_park.contains_key(&tid),
            "a zero timeout must not leave a park behind"
        );

        assert_eq!(
            call_get_queued_completion_status_ex(&mut h, port, 0).expect("the poll completes"),
            0
        );
        assert_eq!(h.state.process.last_error, WAIT_TIMEOUT);
        assert_eq!(h.read_u32_at(PORT_REMOVED), 0);
        assert!(
            !h.state.os_floor().pending_iocp_park.contains_key(&tid),
            "nor for the Ex form"
        );
    }

    /// A queued packet is returned without parking, and both forms report the
    /// fields the guest reads.
    #[test]
    fn iocp_queued_packet_is_returned_without_parking() {
        let mut h = Harness::new();
        let port = create_port(&mut h);

        h.set_regs(port, 5, 0xC0DE, 0xBEEF);
        assert_eq!(h.call_ok(handle_post_queued_completion_status), 1);
        h.set_regs(port, PORT_BYTES, PORT_KEY, PORT_OVL);
        h.stack_args(&[u64::from(crate::INFINITE)]);
        assert_eq!(h.call_ok(handle_get_queued_completion_status), 1);
        assert_eq!(h.read_u32_at(PORT_BYTES), 5);
        assert_eq!(read_u64(&mut h.engine, PORT_KEY).expect("key"), 0xC0DE);

        h.set_regs(port, 7, 0xFEED, 0xF00D);
        assert_eq!(h.call_ok(handle_post_queued_completion_status), 1);
        assert_eq!(
            call_get_queued_completion_status_ex(&mut h, port, crate::INFINITE)
                .expect("a queued packet completes"),
            1
        );
        assert_eq!(h.read_u32_at(PORT_REMOVED), 1);
        // OVERLAPPED_ENTRY: key at +0x00, overlapped at +0x08,
        // Internal at +0x10, dwNumberOfBytesTransferred at +0x18.
        assert_eq!(
            read_u64(&mut h.engine, PORT_ENTRIES).expect("entry key"),
            0xFEED
        );
        assert_eq!(
            read_u64(&mut h.engine, PORT_ENTRIES + 8).expect("entry overlapped"),
            0xF00D
        );
        assert_eq!(
            read_u32(&mut h.engine, PORT_ENTRIES + 24).expect("entry bytes"),
            7
        );
    }

    /// An unknown port is an invalid handle, not a park.
    #[test]
    fn iocp_unknown_port_reports_an_invalid_handle() {
        let mut h = Harness::new();
        h.set_regs(0xDEAD_BEEF, PORT_BYTES, PORT_KEY, PORT_OVL);
        h.stack_args(&[u64::from(crate::INFINITE)]);
        assert_eq!(h.call_ok(handle_get_queued_completion_status), 0);
        assert_eq!(h.state.process.last_error, ERROR_INVALID_HANDLE);

        h.set_regs(0xDEAD_BEEF, 1, 0, 0);
        assert_eq!(h.call_ok(handle_post_queued_completion_status), 0);
        assert_eq!(h.state.process.last_error, ERROR_INVALID_HANDLE);
    }
}
