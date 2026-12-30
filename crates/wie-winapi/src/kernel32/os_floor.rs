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

pub(crate) mod timer_queue;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant};

use anyhow::Result;
use foldhash::{HashMap, HashMapExt, HashSet, HashSetExt};

use crate::guest_memory::{read_u32, read_u64, write_u32, write_u64};
use crate::kernel32::{low_u32, read_ansi_string_from_cpu, read_wide_string_from_cpu};
use crate::pthread::{PtPark, WakeQueue};
use crate::sync_obj::{DirectoryWatchObject, WaitTarget};
use crate::wake::{Interest, ThreadInbox};
use crate::win64_args::arg;
use crate::{HandlerContext, KernelObject, WinApiHandlerResult, WinApiState};
use wie_cpu::CpuEngine;

const INVALID_HANDLE_VALUE: u64 = u64::MAX;
const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_PATH_NOT_FOUND: u32 = 3;
const ERROR_ACCESS_DENIED: u32 = 5;
const ERROR_INVALID_HANDLE: u32 = 6;
const ERROR_SHARING_VIOLATION: u32 = 32;
const ERROR_FILE_EXISTS: u32 = 80;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_DIR_NOT_EMPTY: u32 = 145;
const ERROR_ALREADY_EXISTS: u32 = 183;
const ERROR_ABANDONED_WAIT_0: u32 = 735;
const ERROR_BROKEN_PIPE: u32 = 109;
const ERROR_PIPE_BUSY: u32 = 231;
const ERROR_NO_DATA: u32 = 232;
const ERROR_PIPE_NOT_CONNECTED: u32 = 233;
const ERROR_PIPE_LISTENING: u32 = 536;
const ERROR_MORE_DATA: u32 = 234;
const ERROR_PIPE_CONNECTED: u32 = 535;
const WAIT_TIMEOUT: u32 = 258;
/// `ERROR_OPERATION_ABORTED` — an overlapped operation was cancelled.
const ERROR_OPERATION_ABORTED: u32 = 995;
/// `ERROR_IO_INCOMPLETE` — `GetOverlappedResult(bWait = FALSE)` on an operation
/// that has not completed.
const ERROR_IO_INCOMPLETE: u32 = 996;
/// `ERROR_IO_PENDING` — the operation was queued; its packet follows on the
/// associated completion port.
const ERROR_IO_PENDING: u32 = 997;
/// `ERROR_NOTIFY_ENUM_DIR` — `ReadDirectoryChangesW` records do not fit the
/// guest buffer (winerror.h).
const ERROR_NOTIFY_ENUM_DIR: u32 = 1022;

/// `STATUS_PENDING` — `OVERLAPPED.Internal` while an operation is in flight.
const STATUS_PENDING: u64 = 0x0000_0103;
/// `STATUS_CANCELLED` — `OVERLAPPED.Internal` of a cancelled operation.
const STATUS_CANCELLED: u64 = 0xC000_0120;

/// `OVERLAPPED.Internal` (8 bytes) then `InternalHigh` (8 bytes) on x64.
const OVERLAPPED_INTERNAL: u64 = 0;
const OVERLAPPED_INTERNAL_HIGH: u64 = 8;
/// `OVERLAPPED.hEvent`.
const OVERLAPPED_EVENT: u64 = 0x18;

const FIRST_OS_FLOOR_HANDLE: u64 = 0x5700_0001;

// Named-pipe request bits (winbase.h).
/// `FILE_FLAG_OVERLAPPED`, in `CreateNamedPipe`'s open mode and `CreateFile`'s
/// flags alike.
const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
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
/// and leaves room under `MAX_WORKER_THREADS`.
const TP_MAX_CONCURRENT_CALLBACKS: u32 = 4;
/// The same for work queued with [`WT_EXECUTELONGFUNCTION`], which blocks for as
/// long as it likes: counted with the rest, four pipe readers of a Node guest
/// kept every registered wait of the process from firing.
const TP_MAX_LONG_CALLBACKS: u32 = 32;
/// `QueueUserWorkItem`: the callback may wait for long, so it needs a thread
/// besides the ones the pool counts on.
const WT_EXECUTELONGFUNCTION: u32 = 0x10;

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
    /// Win32 error this operation completed with; `0` = success.
    ///
    /// A failed packet makes `GetQueuedCompletionStatus` return `FALSE` with
    /// this as its last error and its outputs filled in — the shape a cancelled
    /// or failed overlapped operation takes on real Windows.
    status: u32,
}

/// One I/O completion port: the packet queue and the wake queue its blocked
/// getters park on.
#[derive(Debug, Default)]
pub struct IocpPort {
    packets: Mutex<VecDeque<CompletionPacket>>,
    /// Park/wake queue shared with `GetQueuedCompletionStatus`. Wakes are hints
    /// only: every woken getter re-checks `packets`.
    wake: Arc<WakeQueue>,
}

impl IocpPort {
    /// Queue a packet and wake a blocked getter.
    fn push(&self, packet: CompletionPacket) {
        if let Ok(mut packets) = self.packets.lock() {
            packets.push_back(packet);
        }
        self.wake.wake();
    }

    /// What a blocked getter waits on.
    pub(crate) fn wake_queue(&self) -> &Arc<WakeQueue> {
        &self.wake
    }

    /// Its last handle closed: blocked getters look again, and find no port.
    pub(crate) fn wake_getters(&self) {
        self.wake.wake();
    }

    fn pop(&self) -> Option<CompletionPacket> {
        let mut packets = self.packets.lock().ok()?;
        packets.pop_front()
    }
}

/// One overlapped `ReadDirectoryChangesW` in flight.
///
/// Only reads on a handle associated with a completion port, or with a
/// completion routine, are kept here: they cannot finish inside the
/// `ReadDirectoryChangesW` call. The guest engine lives in the handler, so the
/// read is completed from `GetQueuedCompletionStatus` (which may be blocked on
/// the port on another thread) or from the issuing thread's alertable
/// `SleepEx` — the notify thread only queues records and wakes that wait.
#[derive(Debug)]
struct PendingDirRead {
    /// Completion port the read completes on; [`NO_PORT`] with a routine.
    port: u64,
    /// Completion key from the handle's `CreateIoCompletionPort` association.
    key: u64,
    /// Guest `OVERLAPPED*`.
    overlapped: u64,
    /// Guest `FILE_NOTIFY_INFORMATION` buffer.
    buffer_va: u64,
    buffer_len: u64,
    /// The watch to drain; held so completion need not re-resolve the handle.
    object: Arc<DirectoryWatchObject>,
    /// `lpCompletionRoutine` and the thread whose APC runs it.
    routine: Option<(u32, u64)>,
    /// `CancelIo` / `CancelIoEx` / `CloseHandle` asked for it: finish with
    /// `ERROR_OPERATION_ABORTED` even when records are pending.
    cancelled: bool,
}

/// The `port` of an overlapped pipe operation on a handle with no completion
/// port: it completes through its `OVERLAPPED` event only.
const NO_PORT: u64 = 0;

/// One overlapped `ConnectNamedPipe` in flight on a server end.
///
/// libuv's pipe server (node's `net.Server` on `\\.\pipe\…`, which is how
/// VS Code's main process takes its single-instance socket) arms the accept
/// this way and returns to its loop; the client attaches from another session,
/// so the connect is polled from the port getter like [`PendingPipeRead`].
#[derive(Debug)]
struct PendingPipeConnect {
    /// Completion port the connect completes on.
    port: u64,
    /// Completion key from the handle's `CreateIoCompletionPort` association.
    key: u64,
    /// Guest `OVERLAPPED*`.
    overlapped: u64,
    /// Which shared instance the handle names (namespace-wide id).
    instance: u64,
    /// `CancelIo` / `CloseHandle` asked for it.
    cancelled: bool,
}

/// One overlapped `ReadFile` in flight on a named-pipe end.
///
/// A pipe read with no bytes queued cannot finish inside `ReadFile`: the bytes
/// come from the peer, which for a multi-process guest is another *session* on
/// another host thread. So the read is parked here and completed from the port
/// getter — the shape [`PendingDirRead`] already uses, and for the same reason:
/// the guest engine, and therefore guest memory, only exists in the handler.
#[derive(Debug)]
struct PendingPipeRead {
    /// Completion port the read completes on.
    port: u64,
    /// Completion key from the handle's `CreateIoCompletionPort` association.
    key: u64,
    /// Guest `OVERLAPPED*`.
    overlapped: u64,
    /// Guest destination buffer.
    buffer_va: u64,
    /// Bytes the guest asked for.
    to_read: usize,
    /// Which shared instance the handle names (namespace-wide id).
    instance: u64,
    /// Which end of it this handle is.
    end: PipeEnd,
    /// `SetNamedPipeHandleState`'s read mode for this handle.
    read_mode_byte: bool,
    /// `CancelIo` asked for it: finish with `ERROR_OPERATION_ABORTED` even when
    /// bytes are available.
    cancelled: bool,
    /// `ReadFileEx` completion routine: `(caller_tid, lpCompletionRoutine)`.
    routine: Option<(u32, u64)>,
}

/// One overlapped `WriteFile` whose bytes do not fit the pipe's buffer yet.
///
/// The bytes are already in the ring, past its capacity; only the completion
/// waits, until the peer has read the ring back down to its capacity. That is
/// the back-pressure a stream writer (Node's `stdout.write`) relies on.
#[derive(Debug, Clone, Copy)]
struct PendingPipeWrite {
    /// The writing handle.
    handle: u64,
    /// Completion port the write completes on, or [`NO_PORT`].
    port: u64,
    /// Completion key from the handle's `CreateIoCompletionPort` association.
    key: u64,
    /// Guest `OVERLAPPED*`.
    overlapped: u64,
    /// Which shared instance the handle names (namespace-wide id).
    instance: u64,
    /// Which end of it this handle is.
    end: PipeEnd,
    /// Bytes the guest wrote.
    bytes: u32,
}

/// A job. WIE enforces no limits; the guest reads back what it set.
#[derive(Debug, Default)]
pub struct JobObject {
    limit_info: Mutex<Vec<u8>>,
    members: Mutex<JobMembers>,
}

/// The running processes of a job, and who is told about them.
#[derive(Debug, Default)]
struct JobMembers {
    running: u32,
    /// The port of `JOBOBJECT_ASSOCIATE_COMPLETION_PORT`, and its key.
    port: Option<(Arc<IocpPort>, u64)>,
}

impl JobMembers {
    /// Post `JOB_OBJECT_MSG_*` about the process `pid`.
    fn post(&self, message: u32, pid: u32) {
        if let Some((port, key)) = &self.port {
            port.push(CompletionPacket {
                bytes: message,
                key: *key,
                overlapped: u64::from(pid),
                status: 0,
            });
        }
    }
}

impl JobObject {
    fn members(&self) -> MutexGuard<'_, JobMembers> {
        self.members
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The process `pid` is in the job from here on.
    pub(crate) fn process_joined(&self, pid: u32) {
        const JOB_OBJECT_MSG_NEW_PROCESS: u32 = 6;
        let mut members = self.members();
        members.running += 1;
        members.post(JOB_OBJECT_MSG_NEW_PROCESS, pid);
    }

    /// The process `pid`, which was in the job, has ended.
    pub(crate) fn process_ended(&self, pid: u32) {
        const JOB_OBJECT_MSG_ACTIVE_PROCESS_ZERO: u32 = 4;
        const JOB_OBJECT_MSG_EXIT_PROCESS: u32 = 7;
        let mut members = self.members();
        members.running = members.running.saturating_sub(1);
        members.post(JOB_OBJECT_MSG_EXIT_PROCESS, pid);
        if members.running == 0 {
            members.post(JOB_OBJECT_MSG_ACTIVE_PROCESS_ZERO, 0);
        }
    }

    fn limits(&self) -> MutexGuard<'_, Vec<u8>> {
        self.limit_info
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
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
    ///
    /// An *empty* ring accepts any size: the capacity is how much Windows'
    /// internal buffer holds before a writer blocks, not a cap on one write —
    /// the kernel streams a write larger than the buffer as the reader drains.
    /// WIE's chunk queue holds the whole write instead, and the reader side
    /// (`read_message_into` / `read_bytes_into`) already drains a chunk in
    /// pieces, so honouring the nominal capacity against an empty ring would
    /// park a oversized write that can never fit — a livelock, which is what
    /// Chromium's >4 KB Mojo writes over a default-buffer pipe hit.
    fn try_push(&mut self, data: &[u8]) -> bool {
        if !self.is_empty() && data.len() > self.space() {
            return false;
        }
        self.push(data);
        true
    }

    /// Append one chunk whatever the capacity.
    fn push(&mut self, data: &[u8]) {
        if !data.is_empty() {
            self.chunks.push_back(data.to_vec());
            self.len = self.len.saturating_add(data.len());
        }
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

/// Where an instance sits in the server's connect lifecycle.
///
/// Windows keeps three states and the difference is observable: `DisconnectNamedPipe`
/// on a *listening* instance succeeds (there is no client to drop, and the
/// instance stops accepting new ones), while a second `DisconnectNamedPipe` on
/// the *disconnected* instance it left behind fails with
/// `ERROR_PIPE_NOT_CONNECTED`, and no client can attach until the server calls
/// `ConnectNamedPipe` again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PipeState {
    /// Created, no client has ever attached.
    Listening,
    /// A client end is attached.
    Connected,
    /// The client closed its end. The server still reads what the client wrote,
    /// then `ERROR_BROKEN_PIPE`, until it calls `DisconnectNamedPipe`.
    Closing,
    /// A client was detached and `ConnectNamedPipe` has not re-listened yet.
    Disconnected,
}

/// Something a pipe end wakes when its state moves.
///
/// Both forms are detached from the session that registered them: the peer that
/// writes usually lives in another session, whose handler must not need this
/// one's `WinApiState`.
#[derive(Debug, Clone)]
enum PipeWaker {
    /// A completion port with an operation armed on the end, or the end's own
    /// queue of blocked synchronous callers.
    Queue(Arc<WakeQueue>),
    /// The primary thread of a session whose operation on the end has no port:
    /// only a thread of that session can fill the guest buffer and set the
    /// event, and [`poll_threadpool`] does.
    Portless(ThreadInbox),
}

impl PipeWaker {
    fn same_target(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Queue(a), Self::Queue(b)) => Arc::ptr_eq(a, b),
            (Self::Portless(a), Self::Portless(b)) => a.is(b),
            _ => false,
        }
    }

    fn wake(&self) {
        match self {
            Self::Queue(queue) => queue.wake(),
            Self::Portless(primary) => primary.send(),
        }
    }
}

/// The wakers to run for one change of a pipe, collected under its lock and
/// sent after it is released.
#[must_use]
#[derive(Debug, Default)]
struct PipeWake(Vec<PipeWaker>);

impl PipeWake {
    fn send(self) {
        for waker in self.0 {
            waker.wake();
        }
    }
}

/// Who is waiting for one end of an instance to move.
#[derive(Debug, Default)]
struct EndWaiters {
    /// Threads blocked in a synchronous read, write or connect on this end.
    blocked: Arc<WakeQueue>,
    /// Targets of the overlapped reads and connects armed on this end. An entry
    /// stays until the end closes: one per port or session, whatever the number
    /// of operations.
    armed: Vec<PipeWaker>,
    /// An overlapped write on this end waits for the peer to make room, so
    /// making room must wake `armed` too.
    write_deferred: bool,
}

/// Why a synchronous pipe call could not finish.
enum PipeStall {
    /// The peer is gone or not there yet: the Win32 error to report.
    Failed(u32),
    /// Nothing to do until the peer moves.
    Wait(PtPark),
}

/// One pipe instance: a server end and (once connected) one client end.
#[derive(Debug)]
struct PipeInstance {
    name: String,
    /// Client → server bytes.
    to_server: PipeRing,
    /// Server → client bytes.
    to_client: PipeRing,
    /// Connect state; see [`PipeState`].
    state: PipeState,
    /// The server end was closed; clients see `ERROR_BROKEN_PIPE`.
    server_closed: bool,
    /// Message mode, from `PIPE_TYPE_MESSAGE`.
    byte_mode: bool,
    max_instances: u32,
    /// Open handles on each end, across every session.
    ///
    /// Windows keeps an end alive until its LAST handle closes, which is what
    /// lets a guest duplicate a channel handle, hand one copy on and close the
    /// other (`DuplicateHandle` + `DUPLICATE_CLOSE_SOURCE`, and Chromium's Mojo
    /// channel). Counting handles rather than sessions is what makes the two
    /// copies independent, and an inherited handle in a child counts too — it
    /// is a handle to the same end.
    server_handles: u32,
    client_handles: u32,
    /// The id the attached client knows this instance by.
    client_id: u64,
    server_waiters: EndWaiters,
    client_waiters: EndWaiters,
}

impl PipeInstance {
    fn waiters(&self, end: PipeEnd) -> &EndWaiters {
        match end {
            PipeEnd::Server => &self.server_waiters,
            PipeEnd::Client => &self.client_waiters,
        }
    }

    /// Have every change `end` can observe wake `waker` (idempotent).
    fn waiters_mut(&mut self, end: PipeEnd) -> &mut EndWaiters {
        match end {
            PipeEnd::Server => &mut self.server_waiters,
            PipeEnd::Client => &mut self.client_waiters,
        }
    }

    fn arm_waker(&mut self, end: PipeEnd, waker: PipeWaker) {
        let armed = &mut self.waiters_mut(end).armed;
        if !armed.iter().any(|known| known.same_target(&waker)) {
            armed.push(waker);
        }
    }

    /// Everyone waiting on `end`: it has bytes to read, or its connection
    /// changed.
    fn wake_end(&self, end: PipeEnd) -> PipeWake {
        let waiters = self.waiters(end);
        let mut wakers = waiters.armed.clone();
        wakers.push(PipeWaker::Queue(Arc::clone(&waiters.blocked)));
        PipeWake(wakers)
    }

    /// The writers waiting on `end`: the peer made room in the ring. The armed
    /// operations are left alone unless one of them is a deferred write.
    fn wake_writers(&self, end: PipeEnd) -> PipeWake {
        if self.waiters(end).write_deferred {
            return self.wake_end(end);
        }
        PipeWake(vec![PipeWaker::Queue(Arc::clone(
            &self.waiters(end).blocked,
        ))])
    }

    fn wake_both_ends(&self) -> PipeWake {
        let mut wake = self.wake_end(PipeEnd::Server);
        wake.0.extend(self.wake_end(PipeEnd::Client).0);
        wake
    }

    /// The park of a synchronous call that found nothing to do on `end`.
    ///
    /// Sampled under the pipe lock, with the state the caller just looked at:
    /// any later change moves the queue past `observed`.
    fn blocked_park(&self, end: PipeEnd) -> PtPark {
        let queue = Arc::clone(&self.waiters(end).blocked);
        PtPark {
            observed: queue.observe(),
            queue,
            deadline: None,
        }
    }

    /// One more handle on `end`.
    fn acquire_end(&mut self, end: PipeEnd) {
        match end {
            PipeEnd::Server => {
                self.server_handles = self.server_handles.saturating_add(1);
            }
            PipeEnd::Client => {
                self.client_handles = self.client_handles.saturating_add(1);
            }
        }
    }

    /// One fewer handle on `end`: `true` when that was the last one, so the
    /// caller tears the connection down.
    fn release_end(&mut self, end: PipeEnd) -> bool {
        let slot = match end {
            PipeEnd::Server => &mut self.server_handles,
            PipeEnd::Client => &mut self.client_handles,
        };
        *slot = slot.saturating_sub(1);
        *slot == 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PipeEnd {
    Server,
    Client,
}

impl PipeEnd {
    fn peer(self) -> Self {
        match self {
            Self::Server => Self::Client,
            Self::Client => Self::Server,
        }
    }
}

/// What a pipe handle is: which instance, which end, and the per-handle state
/// `SetNamedPipeHandleState` writes.
#[derive(Debug, Clone, Copy)]
pub struct NamedPipeEnd {
    instance: u64,
    end: PipeEnd,
    nowait: bool,
    read_mode_byte: bool,
    /// Opened `FILE_FLAG_OVERLAPPED`: only then does an `OVERLAPPED` argument
    /// make a connect or read asynchronous; on a synchronous handle it blocks.
    overlapped: bool,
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
/// `RegisterWaitForSingleObject`'s `(lpParameter, TimerOrWaitFired)` ABI, which a
/// `CreateTimerQueueTimer` callback has too ([`TpTimer::queue`]).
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
    /// The timer queue of a `CreateTimerQueueTimer` timer (`0` = the default
    /// one). Its callback takes `(lpParameter, TimerOrWaitFired)`.
    queue: Option<u64>,
    /// [`WT_EXECUTELONGFUNCTION`].
    long: bool,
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
    /// `WT_EXECUTEINWAITTHREAD`: the thread that waits runs the callback itself,
    /// so it does not look at `target` again until the callback returned.
    in_wait_thread: bool,
    running: u32,
}

impl TpWait {
    fn is_waiting(&self) -> bool {
        self.armed && self.target != 0 && !(self.in_wait_thread && self.running > 0)
    }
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
    /// [`WT_EXECUTELONGFUNCTION`].
    long: bool,
}

/// One callback ready to start on a guest thread.
#[derive(Debug, Clone, Copy)]
struct TpDispatch {
    kind: TpKind,
    /// The object handle.
    object: u64,
    callback: u64,
    /// For a wait, the kernel handle it watches; `0` for every other kind. The
    /// signal is taken from it once the callback thread exists — a fire is the
    /// acquisition, so a poll that produced no dispatch must not take it.
    target: u64,
    /// Counted by [`TpRuntime::live_long`] and not by `live`.
    long: bool,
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
    long: bool,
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
    /// The same for [`WT_EXECUTELONGFUNCTION`] work.
    live_long: u32,
    /// Handle source for guest-visible threadpool objects.
    next_handle: u64,
    /// Moves whenever a callback thread returns.
    returned: Arc<WakeQueue>,
    /// The thread that polls. Set by the first poll, so before any callback.
    primary: Option<ThreadInbox>,
    /// The objects armed waits watch, with `primary` registered on each.
    watched: HashMap<u64, WaitTarget>,
    /// When `primary` polls next without being told to.
    next_poll: Option<Instant>,
    /// A callback thread could not be started: when to try again.
    retry: Option<Instant>,
    /// Handles of `CreateTimerQueue`.
    timer_queues: HashSet<u64>,
    /// Queue timers deleted while a callback of theirs still ran.
    deleted_timers: Vec<timer_queue::Deleted>,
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
            live_long: 0,
            next_handle: FIRST_OS_FLOOR_HANDLE,
            returned: WakeQueue::new(),
            primary: None,
            watched: HashMap::new(),
            next_poll: None,
            retry: None,
            timer_queues: HashSet::new(),
            deleted_timers: Vec::new(),
        }
    }
}

impl TpRuntime {
    fn alloc(&mut self) -> u64 {
        let handle = self.next_handle;
        self.next_handle = handle.saturating_add(1);
        handle
    }

    /// Whether `handle` names one of the threadpool objects handed out here.
    fn owns_handle(&self, handle: u64) -> bool {
        self.works.contains_key(&handle)
            || self.timers.contains_key(&handle)
            || self.waits.contains_key(&handle)
            || self.simples.contains_key(&handle)
    }

    /// Record that `tid` started `dispatch`.
    fn note_started(&mut self, tid: u32, dispatch: TpDispatch) {
        let _previous = self.running.insert(
            tid,
            RunningCallback {
                kind: dispatch.kind,
                object: dispatch.object,
                long: dispatch.long,
            },
        );
    }

    /// Undo a dispatch that could not be started (no free slot, or the session
    /// refused the thread): the work goes back to its queue.
    fn requeue(&mut self, dispatch: TpDispatch) {
        self.retry = Some(Instant::now() + TP_START_RETRY);
        self.release_slot(dispatch.long);
        match dispatch.kind {
            TpKind::Work => {
                if let Some(work) = self.works.get_mut(&dispatch.object) {
                    work.queued = work.queued.saturating_add(1);
                    work.running = work.running.saturating_sub(1);
                }
            }
            TpKind::Simple => {
                if let Some(simple) = self.simples.get_mut(&dispatch.object) {
                    simple.queued = simple.queued.saturating_add(1);
                    simple.running = simple.running.saturating_sub(1);
                }
            }
            // A timer re-arms for "now": the callback the guest asked for runs on
            // the next poll instead of being lost.
            TpKind::Timer => {
                if let Some(timer) = self.timers.get_mut(&dispatch.object) {
                    timer.due = Some(Instant::now());
                    timer.running = timer.running.saturating_sub(1);
                }
            }
            TpKind::Wait | TpKind::RegisterWait => {
                if let Some(wait) = self.waits.get_mut(&dispatch.object) {
                    wait.armed = true;
                    wait.running = wait.running.saturating_sub(1);
                }
            }
        }
    }

    fn release_slot(&mut self, long: bool) {
        let live = if long {
            &mut self.live_long
        } else {
            &mut self.live
        };
        *live = live.saturating_sub(1);
    }

    /// A callback thread returned.
    fn complete(&mut self, tid: u32) {
        let Some(running) = self.running.remove(&tid) else {
            return;
        };
        self.release_slot(running.long);
        self.finished.push(tid);
        self.returned.wake();
        // The slot may be what queued work waits for, and the thread has to be
        // reaped.
        if let Some(primary) = &self.primary {
            primary.send();
        }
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

    /// When something is due next. Nothing while every slot is taken: the
    /// callback that returns first wakes the primary.
    fn next_due(&self) -> Option<Instant> {
        if self.retry.is_some() {
            return self.retry;
        }
        if self.live >= TP_MAX_CONCURRENT_CALLBACKS {
            return None;
        }
        let timers = self.timers.values().filter_map(|timer| timer.due);
        let waits = self
            .waits
            .values()
            .filter(|wait| wait.is_waiting())
            .filter_map(|wait| wait.deadline);
        timers.chain(waits).min()
    }

    /// Handles armed waits are watching, so the caller can resolve them against
    /// the kernel-object table without this struct seeing it.
    fn wait_targets(&self) -> Vec<u64> {
        self.waits
            .values()
            .filter(|wait| wait.is_waiting())
            .map(|wait| wait.target)
            .collect()
    }

    /// Whether any armed wait is watching `target`.
    ///
    /// The signal path calls this before polling: most signals satisfy no
    /// threadpool wait, and a full poll is a kernel-handle resolve plus a spawn
    /// attempt per armed wait.
    fn waits_armed_on(&self, target: u64) -> bool {
        self.waits
            .values()
            .any(|wait| wait.is_waiting() && wait.target == target)
    }

    /// Callbacks that are due now, up to the concurrency cap.
    ///
    /// `signaled` holds the wait targets the caller already observed as
    /// signalled — resolving a kernel handle needs the object table, which this
    /// struct cannot see.
    fn take_due_dispatches(&mut self, now: Instant, signaled: &HashSet<u64>) -> Vec<TpDispatch> {
        let mut out = Vec::new();
        let mut budget = TP_MAX_CONCURRENT_CALLBACKS.saturating_sub(self.live);
        let mut long_budget = TP_MAX_LONG_CALLBACKS.saturating_sub(self.live_long);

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
                target: 0,
                long: false,
                args: [TP_CALLBACK_INSTANCE, work.parameter, handle, 0],
            });
            budget = budget.saturating_sub(1);
        }

        for (&handle, simple) in self.simples.iter_mut() {
            let budget = if simple.long {
                &mut long_budget
            } else {
                &mut budget
            };
            if simple.queued == 0 || *budget == 0 {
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
                target: 0,
                long: simple.long,
                args,
            });
            *budget = budget.saturating_sub(1);
        }

        for (&handle, timer) in self.timers.iter_mut() {
            let budget = if timer.long {
                &mut long_budget
            } else {
                &mut budget
            };
            if *budget == 0 {
                continue;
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
            let args = if timer.queue.is_some() {
                // `TimerOrWaitFired` is always TRUE for a timer.
                [timer.parameter, 1, 0, 0]
            } else {
                [TP_CALLBACK_INSTANCE, timer.parameter, handle, 0]
            };
            out.push(TpDispatch {
                kind: TpKind::Timer,
                object: handle,
                callback: timer.callback,
                target: 0,
                long: timer.long,
                args,
            });
            *budget = budget.saturating_sub(1);
        }

        for (&handle, wait) in self.waits.iter_mut() {
            if budget == 0 {
                break;
            }
            if !wait.is_waiting() {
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
                target: wait.target,
                long: false,
                args,
            });
            budget = budget.saturating_sub(1);
        }

        let long = out.iter().filter(|dispatch| dispatch.long).count();
        let started = |count: usize| u32::try_from(count).unwrap_or(0);
        self.live_long = self.live_long.saturating_add(started(long));
        self.live = self.live.saturating_add(started(out.len() - long));
        out
    }
}

/// How long to wait before trying again to start a callback thread.
const TP_START_RETRY: Duration = Duration::from_millis(50);

/// Absolute deadline for a relative timeout (`INFINITE` → none).
pub(super) fn arm_deadline(timeout_ms: u32) -> Option<Instant> {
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

/// The process-wide named-pipe namespace: instance ids, the instances, and the
/// name → instance index.
///
/// A named pipe is the one object guests hand across a process boundary twice
/// over — by *name* (the child opens `\\.\pipe\…` itself) and by *handle* (the
/// parent marks the client end inheritable and passes its value on the command
/// line, `--mojo-platform-channel-handle`). The two handles therefore live in
/// two sessions while the two rings are one pipe, so the instance has to sit
/// outside both: it lives here rather than in [`OsFloorState`], which is per
/// session. Handle values stay per session, because a handle
/// belongs to one process.
#[derive(Debug, Default)]
struct NamedPipeRegistry {
    /// Instance id → the instance both ends share. A client end knows it by an id
    /// of its own, so that a disconnect can part the two.
    pipes: HashMap<u64, Arc<Mutex<PipeInstance>>>,
    /// Normalized name → instance ids, in creation order.
    by_name: HashMap<String, Vec<u64>>,
    /// Moves when an instance starts to listen and when a name goes away: what
    /// `WaitNamedPipe` waits for.
    offers: Arc<WakeQueue>,
    next_id: u64,
}

/// Lock the process-wide named-pipe registry, recovering a poisoned guard.
///
/// A panic under this lock can only come from guest-driven handler code that
/// already failed; recovering keeps the emulator running instead of turning one
/// fault into a session-wide abort (same rule as [`crate::ipc::lock_registry`]).
fn lock_pipes() -> MutexGuard<'static, NamedPipeRegistry> {
    static REGISTRY: OnceLock<Mutex<NamedPipeRegistry>> = OnceLock::new();
    REGISTRY
        .get_or_init(|| Mutex::new(NamedPipeRegistry::default()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Process-wide host state for IOCPs, threadpool objects, and job objects.
///
/// Named pipes are the exception and live in [`lock_pipes`]: their two ends can
/// sit in two sessions. Every handle *value* this struct holds is still per
/// session — a handle belongs to one process.
#[derive(Debug)]
pub struct OsFloorState {
    /// File/directory handle → `(port, completion key)` from
    /// `CreateIoCompletionPort`.
    iocp_associations: HashMap<u64, (u64, u64)>,
    /// Watch handle → its in-flight overlapped `ReadDirectoryChangesW`.
    pending_dir_reads: HashMap<u64, PendingDirRead>,
    /// Pipe handle → its in-flight overlapped `ReadFile`.
    pending_pipe_reads: HashMap<u64, PendingPipeRead>,
    /// Overlapped pipe writes waiting for the peer to make room, oldest first.
    pending_pipe_writes: Vec<PendingPipeWrite>,
    /// Server pipe handle → its in-flight overlapped `ConnectNamedPipe`.
    pending_pipe_connects: HashMap<u64, PendingPipeConnect>,
    /// Guest TID → `(port, deadline)` of a parked `GetQueuedCompletionStatus`.
    ///
    /// A park re-enters the handler with its original arguments, so only state
    /// remembers how much of the guest's timeout is left.
    gqcs_waits: HashMap<u32, (u64, Option<Instant>)>,
    /// User APCs waiting for an alertable wait of their thread.
    pub(super) apcs: super::apc::ApcQueues,
    /// Per-thread progress for the write-then-read pipe calls.
    pending_transacts: HashMap<u32, PendingTransact>,
    /// Threadpool objects, callbacks and counters.
    threadpool: Arc<Mutex<TpRuntime>>,
    /// `CreateThreadpool` / `CreateThreadpoolCleanupGroup` handles. WIE keeps no
    /// per-pool state: every callback runs on the one process-wide pool.
    pools: HashSet<u64>,
    jobs_by_name: HashMap<String, Weak<JobObject>>,
    next_handle: u64,
}

impl Default for OsFloorState {
    fn default() -> Self {
        Self {
            iocp_associations: HashMap::new(),
            pending_dir_reads: HashMap::new(),
            pending_pipe_reads: HashMap::new(),
            pending_pipe_writes: Vec::new(),
            pending_pipe_connects: HashMap::new(),
            gqcs_waits: HashMap::new(),
            apcs: super::apc::ApcQueues::default(),
            pending_transacts: HashMap::new(),
            threadpool: Arc::new(Mutex::new(TpRuntime::default())),
            pools: HashSet::new(),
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

    /// First instance of `name` still listening for a client.
    fn free_instance(&self, name: &str) -> Option<u64> {
        let candidates: Vec<u64> = lock_pipes().by_name.get(name).cloned().unwrap_or_default();
        candidates.into_iter().find(|id| {
            lock_pipes().pipes.get(id).cloned().is_some_and(|pipe| {
                pipe.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .state
                    == PipeState::Listening
            })
        })
    }

    fn name_exists(&self, name: &str) -> bool {
        lock_pipes()
            .by_name
            .get(name)
            .is_some_and(|ids| !ids.is_empty())
    }

    /// Whether `handle` still has an overlapped `ReadDirectoryChangesW` in
    /// flight (used by the read itself to report `ERROR_IO_PENDING`).
    pub(crate) fn has_pending_dir_read(&self, handle: u64) -> bool {
        self.pending_dir_reads.contains_key(&handle)
    }
}

impl NamedPipeEnd {
    /// Run `f` against the shared instance. `None` once it is gone.
    ///
    /// The registry lock is released before the instance lock is taken, so the
    /// two never nest.
    fn with<R>(self, f: impl FnOnce(Self, &mut PipeInstance) -> R) -> Option<R> {
        let shared = lock_pipes().pipes.get(&self.instance).cloned()?;
        let mut pipe = shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Some(f(self, &mut pipe))
    }

    /// Moves when the peer did something this end can see.
    pub(crate) fn wake_queue(self) -> Arc<WakeQueue> {
        self.with(|end, pipe| Arc::clone(&pipe.waiters(end.end).blocked))
            .unwrap_or_default()
    }

    /// Read for a host thread. An end nobody has connected to yet is empty.
    pub(crate) fn host_read(self, bytes: &mut [u8]) -> crate::ipc::PipeRead {
        use crate::ipc::PipeRead;
        let read = self.with(|end, pipe| {
            let failure = peer_read_failure(end.end, pipe);
            let ring = match end.end {
                PipeEnd::Server => &mut pipe.to_server,
                PipeEnd::Client => &mut pipe.to_client,
            };
            if ring.is_empty() {
                let wait = matches!(failure, None | Some(ERROR_PIPE_LISTENING));
                return Err(if wait {
                    PipeRead::Empty
                } else {
                    PipeRead::Closed
                });
            }
            let count = ring.read_bytes_into(bytes);
            Ok((count, pipe.wake_writers(end.end.peer())))
        });
        match read {
            None => PipeRead::Closed,
            Some(Err(nothing)) => nothing,
            Some(Ok((count, drained))) => {
                drained.send();
                PipeRead::Data(count)
            }
        }
    }

    /// Write for a host thread, which never waits: see [`Self::host_backlog`].
    pub(crate) fn host_write(self, bytes: &[u8]) {
        let written = self.with(|end, pipe| {
            match end.end {
                PipeEnd::Server => pipe.to_client.push(bytes),
                PipeEnd::Client => pipe.to_server.push(bytes),
            }
            pipe.wake_end(end.end.peer())
        });
        written.unwrap_or_default().send();
    }

    /// Bytes this end has written that the peer has not read.
    pub(crate) fn host_backlog(self) -> usize {
        self.with(|end, pipe| match end.end {
            PipeEnd::Server => pipe.to_client.len,
            PipeEnd::Client => pipe.to_server.len,
        })
        .unwrap_or(0)
    }

    /// One more handle on this end.
    pub(crate) fn acquire(self) {
        self.with(|end, pipe| pipe.acquire_end(end.end));
    }

    /// One handle fewer on this end. The last one tells the instance which side
    /// went away, and frees the name when that is the server.
    pub(crate) fn release(self) {
        detach_pipe_end(self);
    }
}

/// Run `f` against the shared instance `handle` names, or `None` when it is no
/// named-pipe end of this session.
fn with_pipe<R>(
    state: &WinApiState,
    handle: u64,
    f: impl FnOnce(NamedPipeEnd, &mut PipeInstance) -> R,
) -> Option<R> {
    state.kernel.sync.named_pipe(handle)?.with(f)
}

// ── IOCP & Overlapped I/O ───────────────────────────────────────────────────

/// `HANDLE CreateIoCompletionPort(HANDLE FileHandle, HANDLE ExistingCompletionPort,
/// ULONG_PTR CompletionKey, DWORD NumberOfConcurrentThreads)`
///
/// Both documented forms are supported: a new port (`ExistingCompletionPort`
/// is `NULL`) and an association (`FileHandle` is a real handle, which binds it
/// — and its completion key — to the port). Returns the port handle.
pub(crate) fn handle_create_io_completion_port(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let file_handle = ctx.engine.read_rcx()?;
    let existing = ctx.engine.read_rdx()?;
    let key = ctx.engine.read_r8()?;
    let _threads = ctx.engine.read_r9()?;
    let port = match existing {
        0 => ctx
            .state
            .kernel
            .sync
            .insert(KernelObject::Port(Arc::default())),
        port if ctx.state.kernel.sync.port(port).is_some() => port,
        _ => {
            ctx.state.set_last_error(ERROR_INVALID_HANDLE);
            return ctx.finish(0);
        }
    };
    // `INVALID_HANDLE_VALUE` is the pure-port form: there is no file to bind.
    if file_handle != INVALID_HANDLE_VALUE {
        ctx.state
            .os_floor()
            .iocp_associations
            .insert(file_handle, (port, key));
    }
    ctx.state.set_last_error(0);
    ctx.finish(port)
}

/// `BOOL PostQueuedCompletionStatus(HANDLE CompletionPort, DWORD dwNumberOfBytesTransferred,
/// ULONG_PTR dwCompletionKey, LPOVERLAPPED lpOverlapped)`
///
/// Queues an application packet (status 0) and wakes a blocked getter.
pub(crate) fn handle_post_queued_completion_status(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let port = ctx.engine.read_rcx()?;
    let bytes = low_u32(ctx.engine.read_rdx()?, "PostQueuedCompletionStatus bytes")?;
    let key = ctx.engine.read_r8()?;
    let overlapped = ctx.engine.read_r9()?;
    let Some(port) = ctx.state.kernel.sync.port(port).cloned() else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    port.push(CompletionPacket {
        bytes,
        key,
        overlapped,
        status: 0,
    });
    ctx.state.set_last_error(0);
    ctx.finish(1)
}

/// A `GetQueuedCompletionStatus(Ex)` that ran out of packets to hand over.
enum PacketWait {
    Packet(CompletionPacket),
    TimedOut,
}

/// The port a getter names. `None`, with the last error set, when there is none:
/// it was closed under a getter that was already waiting, or never existed.
fn port_to_wait_on(state: &mut WinApiState, handle: u64) -> Option<Arc<IocpPort>> {
    let port = state.kernel.sync.port(handle).cloned();
    if port.is_none() {
        let tid = state.kernel.threads.current_tid();
        let waited = state.os_floor().gqcs_waits.remove(&tid);
        state.set_last_error(if waited.is_some_and(|(port, _)| port == handle) {
            ERROR_ABANDONED_WAIT_0
        } else {
            ERROR_INVALID_HANDLE
        });
    }
    port
}

/// Pop the next packet on `port`, parking the host thread (with the WinAPI
/// state lock released, like every other park) until one arrives or the
/// guest's timeout expires.
///
/// `Ok(PacketWait::TimedOut)` and `Ok(PacketWait::Packet(_))` both mean the
/// call can finish; the `Err` is the runtime's park signal, and the handler
/// re-enters with its original arguments once it is woken.
///
/// `observed` is the port's wake sequence from before the caller serviced the
/// port's pending reads: a peer that wrote after that look must end the park at
/// once, not at the end of its slice.
fn wait_for_packet(
    state: &mut WinApiState,
    port_handle: u64,
    port: &Arc<IocpPort>,
    timeout_ms: u32,
    observed: u64,
) -> Result<PacketWait> {
    let tid = state.kernel.threads.current_tid();
    if let Some(packet) = port.pop() {
        state.os_floor().gqcs_waits.remove(&tid);
        return Ok(PacketWait::Packet(packet));
    }
    if timeout_ms == 0 {
        state.os_floor().gqcs_waits.remove(&tid);
        return Ok(PacketWait::TimedOut);
    }
    let now = Instant::now();
    // The deadline is stashed across the park/re-entry cycle: a re-entered
    // handler sees its original registers, so state is what remembers how much
    // of the guest's timeout is left.
    let deadline = match state.os_floor().gqcs_waits.get(&tid) {
        Some((parked_port, deadline)) if *parked_port == port_handle => *deadline,
        _ => {
            let deadline = arm_deadline(timeout_ms);
            state
                .os_floor()
                .gqcs_waits
                .insert(tid, (port_handle, deadline));
            deadline
        }
    };
    if deadline.is_some_and(|deadline| now >= deadline) {
        state.os_floor().gqcs_waits.remove(&tid);
        return Ok(PacketWait::TimedOut);
    }
    Err(park_until(state, &port.wake, observed, deadline))
}

/// Park the current thread until `queue` moves past `observed`, but not past
/// `deadline`. The runtime then re-enters the handler with its original
/// arguments.
pub(crate) fn park_until(
    state: &mut WinApiState,
    queue: &Arc<WakeQueue>,
    observed: u64,
    deadline: Option<Instant>,
) -> anyhow::Error {
    let tid = state.kernel.threads.current_tid();
    state.pthread().parks.insert(
        tid,
        PtPark {
            queue: Arc::clone(queue),
            observed,
            deadline,
        },
    );
    crate::WinApiControlSignal::HostPark {
        reason: crate::HostParkReason::PthreadWait,
    }
    .into()
}

/// `BOOL GetQueuedCompletionStatus(HANDLE CompletionPort, LPDWORD lpNumberOfBytesTransferred,
/// PULONG_PTR lpCompletionKey, LPOVERLAPPED *lpOverlapped, DWORD dwMilliseconds)`
pub(crate) fn handle_get_queued_completion_status(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let port_handle = ctx.engine.read_rcx()?;
    let bytes_out = ctx.engine.read_rdx()?;
    let key_out = ctx.engine.read_r8()?;
    let ovl_out = ctx.engine.read_r9()?;
    let timeout_ms = low_u32(
        arg(&mut *ctx.engine, 4)?,
        "GetQueuedCompletionStatus timeout",
    )?;
    let Some(port) = port_to_wait_on(ctx.state, port_handle) else {
        return ctx.finish(0);
    };
    // Overlapped directory reads on this port's handles complete here: this is
    // where the guest engine is, and the guest may have been blocked right
    // here the whole time.
    let observed = port.wake.observe();
    service_port_reads(&mut *ctx.engine, ctx.state, port_handle);
    let packet = match wait_for_packet(ctx.state, port_handle, &port, timeout_ms, observed)? {
        PacketWait::TimedOut => {
            if ovl_out != 0 {
                write_u64(&mut *ctx.engine, ovl_out, 0)?;
            }
            ctx.state.set_last_error(WAIT_TIMEOUT);
            return ctx.finish(0);
        }
        PacketWait::Packet(packet) => packet,
    };
    if bytes_out != 0 {
        write_u32(&mut *ctx.engine, bytes_out, packet.bytes)?;
    }
    if key_out != 0 {
        write_u64(&mut *ctx.engine, key_out, packet.key)?;
    }
    if ovl_out != 0 {
        write_u64(&mut *ctx.engine, ovl_out, packet.overlapped)?;
    }
    ctx.state.set_last_error(packet.status);
    ctx.finish(u64::from(packet.status == 0))
}

/// `BOOL GetQueuedCompletionStatusEx(HANDLE CompletionPort, LPOVERLAPPED_ENTRY lpCompletionPortEntries,
/// ULONG ulCount, PULONG ulNumEntriesRemoved, DWORD dwMilliseconds, BOOL fAlertable)`
pub(crate) fn handle_get_queued_completion_status_ex(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let port_handle = ctx.engine.read_rcx()?;
    let entries_va = ctx.engine.read_rdx()?;
    let max_count = usize::try_from(low_u32(ctx.engine.read_r8()?, "GQCSEx count")?).unwrap_or(0);
    let removed_out = ctx.engine.read_r9()?;
    let timeout_ms = low_u32(
        arg(&mut *ctx.engine, 4)?,
        "GetQueuedCompletionStatusEx timeout",
    )?;
    if entries_va == 0 || removed_out == 0 || max_count == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let Some(port) = port_to_wait_on(ctx.state, port_handle) else {
        return ctx.finish(0);
    };
    let observed = port.wake.observe();
    service_port_reads(&mut *ctx.engine, ctx.state, port_handle);
    let mut popped = Vec::new();
    match wait_for_packet(ctx.state, port_handle, &port, timeout_ms, observed)? {
        PacketWait::TimedOut => {
            write_u32(&mut *ctx.engine, removed_out, 0)?;
            ctx.state.set_last_error(WAIT_TIMEOUT);
            return ctx.finish(0);
        }
        // Unlike the single form, the Ex form succeeds whenever it removes
        // entries, failed operations included: each entry carries its own
        // status, and libuv's poll loop aborts the process on a `FALSE` here.
        PacketWait::Packet(packet) => popped.push(packet),
    }
    while popped.len() < max_count {
        let Some(next) = port.pop() else {
            break;
        };
        popped.push(next);
    }
    let engine = &mut *ctx.engine;
    for (idx, pkt) in popped.iter().enumerate() {
        // OVERLAPPED_ENTRY on x64 (32 bytes):
        // +0x00 lpCompletionKey (8), +0x08 lpOverlapped (8), +0x10 Internal (8), +0x18 dwNumberOfBytesTransferred (4)
        let entry = entries_va + (idx as u64) * 32;
        write_u64(engine, entry, pkt.key)?;
        write_u64(engine, entry + 8, pkt.overlapped)?;
        write_u64(engine, entry + 16, packet_ntstatus(pkt.status))?;
        write_u32(engine, entry + 24, pkt.bytes)?;
        write_u32(engine, entry + 28, 0)?;
    }
    write_u32(
        engine,
        removed_out,
        u32::try_from(popped.len()).unwrap_or(0),
    )?;
    ctx.state.set_last_error(0);
    ctx.finish(1)
}

/// The NTSTATUS an `OVERLAPPED.Internal` or `OVERLAPPED_ENTRY.Internal` carries
/// for an operation that completed with Win32 error `status`.
pub(crate) fn packet_ntstatus(status: u32) -> u64 {
    match status {
        0 => 0,
        ERROR_OPERATION_ABORTED => STATUS_CANCELLED,
        ERROR_BROKEN_PIPE => 0xC000_014B, // STATUS_PIPE_BROKEN
        ERROR_MORE_DATA => 0x8000_0005,   // STATUS_BUFFER_OVERFLOW
        ERROR_PIPE_NOT_CONNECTED => 0xC000_00B0, // STATUS_PIPE_DISCONNECTED
        ERROR_PIPE_LISTENING => 0xC000_00B3, // STATUS_PIPE_LISTENING
        ERROR_FILE_NOT_FOUND => 0xC000_0034, // STATUS_OBJECT_NAME_NOT_FOUND
        ERROR_PATH_NOT_FOUND => 0xC000_003A, // STATUS_OBJECT_PATH_NOT_FOUND
        ERROR_ACCESS_DENIED => 0xC000_0022, // STATUS_ACCESS_DENIED
        ERROR_INVALID_HANDLE => 0xC000_0008, // STATUS_INVALID_HANDLE
        ERROR_SHARING_VIOLATION => 0xC000_0043, // STATUS_SHARING_VIOLATION
        ERROR_INVALID_PARAMETER => 0xC000_000D, // STATUS_INVALID_PARAMETER
        ERROR_DIR_NOT_EMPTY => 0xC000_0101, // STATUS_DIRECTORY_NOT_EMPTY
        // STATUS_OBJECT_NAME_COLLISION
        ERROR_ALREADY_EXISTS | ERROR_FILE_EXISTS => 0xC000_0035,
        ERROR_PIPE_BUSY => 0xC000_00AC, // STATUS_PIPE_NOT_AVAILABLE
        10051 => 0xC000_023C,           // WSAENETUNREACH: STATUS_NETWORK_UNREACHABLE
        10053 => 0xC000_0241,           // WSAECONNABORTED: STATUS_CONNECTION_ABORTED
        10054 => 0xC000_020D,           // WSAECONNRESET: STATUS_CONNECTION_RESET
        10060 => 0xC000_00B5,           // WSAETIMEDOUT: STATUS_IO_TIMEOUT
        10061 => 0xC000_0236,           // WSAECONNREFUSED: STATUS_CONNECTION_REFUSED
        10065 => 0xC000_023D,           // WSAEHOSTUNREACH: STATUS_HOST_UNREACHABLE
        _ => 0xC000_0001,               // STATUS_UNSUCCESSFUL
    }
}

/// `BOOL CancelIoEx(HANDLE hFile, LPOVERLAPPED)`: only a socket has more than
/// one operation in flight to choose from.
pub(crate) fn handle_cancel_io_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let overlapped = ctx.engine.read_rdx()?;
    cancel_io(ctx, (overlapped != 0).then_some(overlapped))
}

/// `BOOL CancelIo(HANDLE hFile)`
///
/// WIE tracks one overlapped operation per file or pipe handle, so both forms
/// abort that operation: it completes with `ERROR_OPERATION_ABORTED` and an
/// `STATUS_CANCELLED` `OVERLAPPED`.
pub(crate) fn handle_cancel_io(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    cancel_io(ctx, None)
}

fn cancel_io(ctx: &mut HandlerContext<'_>, one: Option<u64>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    cancel_pending(&mut *ctx.engine, ctx.state, handle, one);
    ctx.state.set_last_error(0);
    ctx.finish(1)
}

/// Abort what is in flight on `handle`: the operation of the `OVERLAPPED` or
/// `IO_STATUS_BLOCK` `one`, or everything.
pub(crate) fn cancel_pending(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    handle: u64,
    one: Option<u64>,
) {
    crate::ws2_32::overlapped::cancel(engine, state, handle, one);
    crate::httpapi::cancel(engine, state, handle, one);
    abort_pending_read(engine, state, handle);
    abort_pending_pipe_read(engine, state, handle);
}

/// `BOOL GetOverlappedResult(HANDLE hFile, LPOVERLAPPED lpOverlapped,
/// LPDWORD lpNumberOfBytesTransferred, BOOL bWait)`
///
/// Reads back what the completing side stored: `Internal` (NTSTATUS) and
/// `InternalHigh` (bytes). `bWait` is honoured for the already-completed case
/// only — an in-flight operation reports `ERROR_IO_INCOMPLETE` instead of
/// blocking, because its completion belongs to the port that will post it.
pub(crate) fn handle_get_overlapped_result(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let file = ctx.engine.read_rcx()?;
    let ovl = ctx.engine.read_rdx()?;
    let bytes_out = ctx.engine.read_r8()?;
    if ovl == 0 || bytes_out == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let wait = ctx.engine.read_r9()? & 0xffff_ffff != 0;
    // Sampled before the look at the pipe, so a change after it ends the park.
    let park = with_pipe(ctx.state, file, |record, pipe| {
        pipe.blocked_park(record.end)
    });
    let tid = ctx.state.kernel.threads.current_tid();
    let apcs = ctx.state.os_floor().apcs.wake_queue(tid);
    let apcs_observed = apcs.observe();
    service_port_reads(&mut *ctx.engine, ctx.state, NO_PORT);
    let status = read_u64(&mut *ctx.engine, ovl + OVERLAPPED_INTERNAL).unwrap_or(0);
    let transferred = read_u64(&mut *ctx.engine, ovl + OVERLAPPED_INTERNAL_HIGH).unwrap_or(0);
    let write_port = ctx
        .state
        .os_floor()
        .pending_pipe_writes
        .iter()
        .find(|write| write.handle == file && write.overlapped == ovl)
        .map(|write| write.port);
    let in_flight = write_port.is_some()
        || ctx.state.os_floor().pending_dir_reads.contains_key(&file)
        || ctx.state.os_floor().pending_pipe_reads.contains_key(&file)
        || ctx
            .state
            .os_floor()
            .pending_pipe_connects
            .contains_key(&file);
    // A port-less operation has nobody else to finish it, so `bWait` blocks
    // here until the poll above does.
    let port_less = write_port
        .or_else(|| {
            ctx.state
                .os_floor()
                .pending_pipe_reads
                .get(&file)
                .map(|read| read.port)
        })
        .or_else(|| {
            ctx.state
                .os_floor()
                .pending_pipe_connects
                .get(&file)
                .map(|c| c.port)
        })
        == Some(NO_PORT);
    if status == STATUS_PENDING && in_flight && wait && port_less {
        return match park {
            Some(park) => park_on_pipe(ctx.state, park),
            // A directory read, which finishes in this thread's alertable waits.
            None => Err(park_until(ctx.state, &apcs, apcs_observed, None)),
        };
    }
    if status == STATUS_PENDING && in_flight {
        ctx.state.set_last_error(ERROR_IO_INCOMPLETE);
        return ctx.finish(0);
    }
    write_u32(
        &mut *ctx.engine,
        bytes_out,
        u32::try_from(transferred).unwrap_or(0),
    )?;
    if status == 0 {
        ctx.state.set_last_error(0);
        return ctx.finish(1);
    }
    let error = crate::ntdll::rtl::nt_status_to_dos_error(status);
    tracing::debug!(file, status, error, "GetOverlappedResult: failed");
    ctx.state
        .set_last_error(u32::try_from(error).unwrap_or(ERROR_IO_INCOMPLETE));
    ctx.finish(0)
}

// ── Overlapped directory reads ──────────────────────────────────────────────

/// Arm an overlapped `ReadDirectoryChangesW` that completes on the handle's
/// port, or by an APC to this thread when `routine` is not 0.
///
/// Records the read, marks `OVERLAPPED.Internal` as `STATUS_PENDING` and
/// registers the wake queue of the port or thread on the watch. Returns `false`
/// when there is neither a routine nor a live completion port.
///
/// The read finishes in [`service_port_reads`] — inside a port getter or an
/// alertable wait, i.e. where guest memory is writable.
pub(crate) fn arm_pending_dir_read(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    handle: u64,
    object: &Arc<DirectoryWatchObject>,
    overlapped: u64,
    buffer_va: u64,
    buffer_len: u64,
    routine: u64,
) -> bool {
    let tid = state.kernel.threads.current_tid();
    let (port, key, routine, wake) = if routine != 0 {
        let wake = state.os_floor().apcs.wake_queue(tid);
        (NO_PORT, 0, Some((tid, routine)), wake)
    } else {
        let Some((port, key)) = state.os_floor().iocp_associations.get(&handle).copied() else {
            return false;
        };
        let Some(port_object) = state.kernel.sync.port(port) else {
            return false;
        };
        (port, key, None, Arc::clone(&port_object.wake))
    };
    // One outstanding read per handle, like Windows: a second replaces the
    // first (the replaced operation is dropped, not completed).
    if let Some(previous) = state.os_floor().pending_dir_reads.remove(&handle) {
        previous.object.unregister_io_wake(&wake);
    }
    object.register_io_wake(&wake);
    write_overlapped(engine, overlapped, STATUS_PENDING, 0);
    state.os_floor().pending_dir_reads.insert(
        handle,
        PendingDirRead {
            port,
            key,
            overlapped,
            buffer_va,
            buffer_len,
            object: Arc::clone(object),
            routine,
            cancelled: false,
        },
    );
    // A watch that already has records completes now rather than on the next
    // wake.
    service_port_reads(engine, state, port);
    true
}

/// [`service_port_reads`] for the operations that report to no port, which
/// include the directory reads with a completion routine.
pub(super) fn service_portless(engine: &mut dyn CpuEngine, state: &mut WinApiState) {
    service_port_reads(engine, state, NO_PORT);
}

/// Finish every pending overlapped `ReadDirectoryChangesW` on `port_handle`
/// that has something to report, and every pending overlapped pipe read on it
/// that has bytes (or a failure) waiting.
fn service_port_reads(engine: &mut dyn CpuEngine, state: &mut WinApiState, port_handle: u64) {
    let ready: Vec<u64> = state
        .os_floor()
        .pending_dir_reads
        .iter()
        .filter(|(_, read)| read.port == port_handle)
        .filter(|(_, read)| read.cancelled || !read.object.is_active() || read.object.has_records())
        .map(|(handle, _)| *handle)
        .collect();
    for handle in ready {
        complete_pending_read(engine, state, handle);
    }
    let ready_pipes: Vec<u64> = state
        .os_floor()
        .pending_pipe_reads
        .iter()
        .filter(|(_, read)| read.port == port_handle)
        .filter(|(_, read)| pending_pipe_read_is_ready(read))
        .map(|(handle, _)| *handle)
        .collect();
    for handle in ready_pipes {
        complete_pending_pipe_read(engine, state, handle);
    }
    complete_drained_pipe_writes(engine, state, |write| write.port == port_handle, false);
    let ready_connects: Vec<u64> = state
        .os_floor()
        .pending_pipe_connects
        .iter()
        .filter(|(_, connect)| connect.port == port_handle)
        .filter(|(_, connect)| {
            connect.cancelled || pending_connect_state(connect.instance).is_some()
        })
        .map(|(handle, _)| *handle)
        .collect();
    for handle in ready_connects {
        complete_pending_pipe_connect(engine, state, handle);
    }
    crate::ws2_32::overlapped::service_port(engine, state, port_handle);
    crate::httpapi::service_port(engine, state, port_handle);
}

/// Complete the pending overlapped pipe writes `selected` picks whose bytes the
/// peer has made room for, or all of them with `force` (the handle is closing
/// or the guest cancels: the bytes are in the ring and cannot be taken back).
fn complete_drained_pipe_writes(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    selected: impl Fn(&PendingPipeWrite) -> bool,
    force: bool,
) {
    if state.os_floor().pending_pipe_writes.is_empty() {
        return;
    }
    let mut done = Vec::new();
    state.os_floor().pending_pipe_writes.retain(|write| {
        let finished = selected(write) && (force || pipe_write_drained(write));
        if finished {
            done.push(*write);
        }
        !finished
    });
    for write in done {
        write_overlapped(engine, write.overlapped, 0, write.bytes);
        signal_overlapped_event(engine, state, write.overlapped);
        if let Some(port) = state.kernel.sync.port(write.port).cloned() {
            port.push(CompletionPacket {
                bytes: write.bytes,
                key: write.key,
                overlapped: write.overlapped,
                status: 0,
            });
        }
    }
}

/// Whether the ring `write` went into is back within its capacity. A pipe that
/// is gone counts: nobody will read the rest.
fn pipe_write_drained(write: &PendingPipeWrite) -> bool {
    let Some(shared) = lock_pipes().pipes.get(&write.instance).cloned() else {
        return true;
    };
    let mut pipe = shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let ring = match write.end {
        PipeEnd::Server => &pipe.to_client,
        PipeEnd::Client => &pipe.to_server,
    };
    let drained = ring.len <= ring.capacity || peer_write_failure(write.end, &pipe).is_some();
    if drained {
        pipe.waiters_mut(write.end).write_deferred = false;
    }
    drained
}

/// The inbox of the thread that runs [`poll_threadpool`] for this session.
fn primary_inbox(state: &WinApiState) -> ThreadInbox {
    let primary_tid = state.lock_message_queue().primary_tid;
    state.wake_hub().inbox_for(primary_tid)
}

/// Have the peer of `end` wake `port_handle` — or, without a port, the thread
/// that finishes this session's port-less operations — when the pipe moves.
///
/// Call before the readiness check that decides whether the operation stays in
/// flight: the pipe may move between the two.
fn arm_pipe_waker(state: &mut WinApiState, instance: u64, end: PipeEnd, port_handle: u64) {
    let waker = if port_handle == NO_PORT {
        PipeWaker::Portless(primary_inbox(state))
    } else {
        let Some(port) = state.kernel.sync.port(port_handle) else {
            return;
        };
        PipeWaker::Queue(Arc::clone(&port.wake))
    };
    if let Some(shared) = lock_pipes().pipes.get(&instance).cloned() {
        shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .arm_waker(end, waker);
    }
}

/// How an armed connect on `instance` finishes, once it can: `0` when a client
/// has attached, `ERROR_BROKEN_PIPE` when the instance is gone. `None` while it
/// is still listening.
fn pending_connect_state(instance: u64) -> Option<u32> {
    let Some(shared) = lock_pipes().pipes.get(&instance).cloned() else {
        return Some(ERROR_BROKEN_PIPE);
    };
    let pipe = shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    (pipe.state == PipeState::Connected).then_some(0)
}

/// Complete one armed overlapped connect: record the outcome in the
/// `OVERLAPPED`, signal its event, and post the packet to its port.
fn complete_pending_pipe_connect(engine: &mut dyn CpuEngine, state: &mut WinApiState, handle: u64) {
    let Some(connect) = state.os_floor().pending_pipe_connects.remove(&handle) else {
        return;
    };
    let (status, internal) = if connect.cancelled {
        (ERROR_OPERATION_ABORTED, STATUS_CANCELLED)
    } else {
        match pending_connect_state(connect.instance) {
            Some(status) => (status, 0),
            None => {
                state
                    .os_floor()
                    .pending_pipe_connects
                    .insert(handle, connect);
                return;
            }
        }
    };
    tracing::debug!(
        handle,
        instance = connect.instance,
        status,
        "overlapped pipe connect completed"
    );
    write_overlapped(engine, connect.overlapped, internal, 0);
    signal_overlapped_event(engine, state, connect.overlapped);
    if let Some(port) = state.kernel.sync.port(connect.port).cloned() {
        port.push(CompletionPacket {
            bytes: 0,
            key: connect.key,
            overlapped: connect.overlapped,
            status,
        });
    }
}

/// Whether an armed pipe read can finish: cancelled, peer gone, or bytes
/// queued.
///
/// The bytes are the peer's write, which for a multi-process guest happens in
/// another session — so this looks at the shared instance; the peer's write
/// only wakes this session ([`arm_pipe_waker`]).
fn pending_pipe_read_is_ready(read: &PendingPipeRead) -> bool {
    if read.cancelled {
        return true;
    }
    let Some(shared) = lock_pipes().pipes.get(&read.instance).cloned() else {
        // The instance is gone, which is indistinguishable from the peer
        // closing: the read must fail rather than hang.
        return true;
    };
    let pipe = shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let ring = match read.end {
        PipeEnd::Server => &pipe.to_server,
        PipeEnd::Client => &pipe.to_client,
    };
    !ring.is_empty() || peer_read_failure(read.end, &pipe).is_some()
}

/// Complete one armed overlapped pipe read: move the bytes into the guest
/// buffer, record the outcome in the `OVERLAPPED`, and post the packet to its
/// port.
fn complete_pending_pipe_read(engine: &mut dyn CpuEngine, state: &mut WinApiState, handle: u64) {
    let Some(read) = state.os_floor().pending_pipe_reads.remove(&handle) else {
        return;
    };
    let shared = lock_pipes().pipes.get(&read.instance).cloned();
    let mut drained = PipeWake::default();
    let (data, status) = match shared {
        // The instance is gone once the peer closed and the registry dropped it:
        // a broken pipe for the reader.
        None => (Vec::new(), ERROR_BROKEN_PIPE),
        Some(shared) => {
            let mut pipe = shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if read.cancelled {
                (Vec::new(), ERROR_OPERATION_ABORTED)
            } else {
                let message_mode = !read.read_mode_byte && !pipe.byte_mode;
                let peer_failure = peer_read_failure(read.end, &pipe);
                let ring = match read.end {
                    PipeEnd::Server => &mut pipe.to_server,
                    PipeEnd::Client => &mut pipe.to_client,
                };
                if ring.is_empty() {
                    match peer_failure {
                        Some(error) => (Vec::new(), error),
                        // Nothing queued after all (the peer's session drained
                        // it first): put the read back rather than completing it
                        // empty, which the guest would read as end-of-file.
                        None => {
                            drop(pipe);
                            state.os_floor().pending_pipe_reads.insert(handle, read);
                            return;
                        }
                    }
                } else {
                    let mut data = vec![0_u8; read.to_read];
                    let (bytes, truncated) = if message_mode {
                        ring.read_message_into(&mut data)
                    } else {
                        let bytes = ring.read_bytes_into(&mut data);
                        (bytes, false)
                    };
                    data.truncate(bytes);
                    drained = pipe.wake_writers(read.end.peer());
                    if truncated {
                        (data, ERROR_MORE_DATA)
                    } else {
                        (data, 0)
                    }
                }
            }
        }
    };
    drained.send();
    let bytes = u32::try_from(data.len()).unwrap_or(0);
    tracing::debug!(
        handle,
        instance = read.instance,
        end = ?read.end,
        bytes,
        status,
        armed_port = read.port,
        "overlapped pipe read completed"
    );
    if !data.is_empty() {
        if let Err(error) = engine.mem_write(read.buffer_va, &data) {
            tracing::warn!(handle, %error, "overlapped pipe read buffer write failed");
            write_overlapped(engine, read.overlapped, STATUS_CANCELLED, 0);
            push_pipe_packet(
                state,
                &read,
                CompletionPacket {
                    bytes: 0,
                    key: read.key,
                    overlapped: read.overlapped,
                    status: ERROR_OPERATION_ABORTED,
                },
            );
            return;
        }
    }
    write_overlapped(engine, read.overlapped, packet_ntstatus(status), bytes);
    if let Some((tid, routine)) = read.routine {
        state.os_floor().apcs.push(
            tid,
            super::apc::Apc {
                routine,
                args: [u64::from(status), u64::from(bytes), read.overlapped],
            },
        );
        return;
    }
    signal_overlapped_event(engine, state, read.overlapped);
    push_pipe_packet(
        state,
        &read,
        CompletionPacket {
            bytes,
            key: read.key,
            overlapped: read.overlapped,
            status,
        },
    );
}

/// Queue a pipe read's completion packet on its port, if the port still exists.
fn push_pipe_packet(state: &mut WinApiState, read: &PendingPipeRead, packet: CompletionPacket) {
    if let Some(port) = state.kernel.sync.port(read.port).cloned() {
        port.push(packet);
    }
}

/// `CancelIo` / `CloseHandle` on a pipe end: abort its in-flight overlapped
/// read, and its in-flight overlapped connect, with `ERROR_OPERATION_ABORTED`,
/// and finish its deferred writes.
pub(crate) fn abort_pending_pipe_read(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    handle: u64,
) {
    complete_drained_pipe_writes(engine, state, |write| write.handle == handle, true);
    if let Some(connect) = state.os_floor().pending_pipe_connects.get_mut(&handle) {
        connect.cancelled = true;
        complete_pending_pipe_connect(engine, state, handle);
    }
    {
        let Some(read) = state.os_floor().pending_pipe_reads.get_mut(&handle) else {
            return;
        };
        read.cancelled = true;
    }
    complete_pending_pipe_read(engine, state, handle);
}

/// Complete one pending read: drain the watch into the guest buffer, record the
/// outcome in the `OVERLAPPED`, and post the packet to its port.
///
/// A read with nothing to report is put back untouched (the wake that brought
/// us here may have been for the other watch on the same port).
fn complete_pending_read(engine: &mut dyn CpuEngine, state: &mut WinApiState, handle: u64) {
    let Some(read) = state.os_floor().pending_dir_reads.remove(&handle) else {
        return;
    };
    let (bytes, status, internal) = if read.cancelled || !read.object.is_active() {
        (0, ERROR_OPERATION_ABORTED, STATUS_CANCELLED)
    } else {
        match crate::kernel32::file_io::drain_into_guest(
            engine,
            &read.object,
            read.buffer_va,
            read.buffer_len,
        ) {
            // Nothing to report after all: the wake was a hint (a record can be
            // consumed by another sink between the check and the drain). Put
            // the read back rather than completing it empty.
            Ok(Some(0)) => {
                state.os_floor().pending_dir_reads.insert(handle, read);
                return;
            }
            Ok(Some(written)) => (written, 0, 0),
            // Real Windows fails the operation rather than truncating when the
            // records do not fit the guest buffer.
            Ok(None) => (0, ERROR_NOTIFY_ENUM_DIR, 0),
            Err(error) => {
                tracing::warn!(handle, %error, "ReadDirectoryChangesW buffer fill failed");
                (0, ERROR_OPERATION_ABORTED, STATUS_CANCELLED)
            }
        }
    };
    write_overlapped(engine, read.overlapped, internal, bytes);
    if let Some((tid, routine)) = read.routine {
        // `hEvent` belongs to the guest here: Windows ignores it when there is
        // a completion routine.
        let apcs = &mut state.os_floor().apcs;
        read.object.unregister_io_wake(&apcs.wake_queue(tid));
        apcs.push(
            tid,
            super::apc::Apc {
                routine,
                args: [u64::from(status), u64::from(bytes), read.overlapped],
            },
        );
        return;
    }
    if let Some(port) = state.kernel.sync.port(read.port) {
        read.object.unregister_io_wake(&port.wake);
    }
    signal_overlapped_event(engine, state, read.overlapped);
    if let Some(port) = state.kernel.sync.port(read.port).cloned() {
        port.push(CompletionPacket {
            bytes,
            key: read.key,
            overlapped: read.overlapped,
            status,
        });
    }
}

/// `CancelIo` / `CancelIoEx` / `CloseHandle` on a watch handle: abort its
/// in-flight overlapped read with `ERROR_OPERATION_ABORTED`.
pub(crate) fn abort_pending_read(engine: &mut dyn CpuEngine, state: &mut WinApiState, handle: u64) {
    {
        let Some(read) = state.os_floor().pending_dir_reads.get_mut(&handle) else {
            return;
        };
        read.cancelled = true;
    }
    complete_pending_read(engine, state, handle);
}

/// Record a completed (or started) operation in the guest `OVERLAPPED`:
/// `Internal` is the NTSTATUS, `InternalHigh` the bytes transferred.
///
/// The one place the guest `OVERLAPPED` layout lives, shared with the
/// completions outside this lane that also finish an `OVERLAPPED` the guest
/// supplied (`iphlpapi`'s pending `NotifyAddrChange`, `ws2_32`'s NLA
/// notifications).
pub(crate) fn write_overlapped(
    engine: &mut dyn CpuEngine,
    overlapped: u64,
    status: u64,
    bytes: u32,
) {
    if overlapped == 0 {
        return;
    }
    if let Err(error) = write_u64(engine, overlapped + OVERLAPPED_INTERNAL, status) {
        tracing::warn!(%error, "OVERLAPPED.Internal write failed");
        return;
    }
    if let Err(error) = write_u64(
        engine,
        overlapped + OVERLAPPED_INTERNAL_HIGH,
        u64::from(bytes),
    ) {
        tracing::warn!(%error, "OVERLAPPED.InternalHigh write failed");
    }
}

/// The event object behind `OVERLAPPED.hEvent`, and whether the guest set its
/// low bit, which asks for no completion packet.
///
/// WIE's kernel handles are multiples of four, but other handle tables are not,
/// so a value that names an event as it stands carries no marker.
fn overlapped_event(
    engine: &mut dyn CpuEngine,
    state: &WinApiState,
    overlapped: u64,
) -> (Option<Arc<crate::sync_obj::EventObject>>, bool) {
    let raw = read_u64(engine, overlapped + OVERLAPPED_EVENT).unwrap_or(0);
    let find = |handle| match state.kernel.sync.object(handle) {
        Some(crate::KernelObject::Event(event)) => Some(Arc::clone(event)),
        _ => None,
    };
    match find(raw) {
        Some(event) => (Some(event), false),
        None => (find(raw & !1), raw & 1 != 0),
    }
}

/// The completion port `(handle, key)` that an overlapped operation on `handle`
/// reports to.
///
/// `None` without an association, and for an operation whose `hEvent` has its
/// low bit set. libuv reads pipes that way and collects the result itself; a
/// packet on top would make it process the same request twice.
pub(crate) fn completion_port_for(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    handle: u64,
    overlapped: u64,
) -> Option<(u64, u64)> {
    if overlapped == 0 {
        return None;
    }
    let association = state.os_floor().iocp_associations.get(&handle).copied()?;
    (!overlapped_event(engine, state, overlapped).1).then_some(association)
}

/// Report a file read or write that finished inside the call to its
/// `OVERLAPPED`: result fields, event, and the packet an associated handle
/// posts even when the operation does not go asynchronous.
pub(crate) fn finish_file_overlapped(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    handle: u64,
    overlapped: u64,
    bytes: u32,
) {
    if overlapped == 0 {
        return;
    }
    write_overlapped(engine, overlapped, 0, bytes);
    signal_overlapped_event(engine, state, overlapped);
    if let Some((port, key)) = completion_port_for(engine, state, handle, overlapped)
        && let Some(port) = state.kernel.sync.port(port).cloned()
    {
        port.push(CompletionPacket {
            bytes,
            key,
            overlapped,
            status: 0,
        });
    }
}

/// Report the end of an overlapped operation whose handle is bound to a port:
/// `status` is its Win32 or Winsock error, 0 for success.
pub(crate) fn finish_on_port(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    association: (u64, u64),
    overlapped: u64,
    status: u32,
    bytes: u32,
) {
    write_overlapped(engine, overlapped, packet_ntstatus(status), bytes);
    signal_overlapped_event(engine, state, overlapped);
    post_packet(state, association, overlapped, status, bytes);
}

/// The completion port `(handle, key)` that `handle` is bound to.
pub(crate) fn completion_port_of(state: &mut WinApiState, handle: u64) -> Option<(u64, u64)> {
    state.os_floor().iocp_associations.get(&handle).copied()
}

/// Queue a packet for `overlapped` on a port, if that is still open.
pub(crate) fn post_packet(
    state: &mut WinApiState,
    (port, key): (u64, u64),
    overlapped: u64,
    status: u32,
    bytes: u32,
) {
    if let Some(port) = state.kernel.sync.port(port).cloned() {
        port.push(CompletionPacket {
            bytes,
            key,
            overlapped,
            status,
        });
    }
}

/// Set the `OVERLAPPED.hEvent` event, if there is one.
pub(crate) fn signal_overlapped_event(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    overlapped: u64,
) {
    if overlapped == 0 {
        return;
    }
    if let (Some(event), _) = overlapped_event(engine, state, overlapped) {
        event.set();
    }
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

/// Whether a `SECURITY_ATTRIBUTES*` asks for an inheritable handle.
///
/// `bInheritHandle` is the third member on x64 — `nLength` (4 bytes plus
/// padding), `lpSecurityDescriptor` at `+8`, `bInheritHandle` at `+16` — and it
/// is how a guest marks the end it is about to hand a child before it ever
/// calls `SetHandleInformation`. Chromium's Mojo channel sets it on the client
/// end it passes as `--mojo-platform-channel-handle`.
fn security_attributes_inherit(engine: &mut dyn CpuEngine, attributes: u64) -> bool {
    if attributes == 0 {
        return false;
    }
    read_u32(engine, attributes + 16).is_ok_and(|inherit| inherit != 0)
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

/// What a new pipe instance is asked to be.
pub(crate) struct NewPipe {
    pub(crate) byte_mode: bool,
    pub(crate) read_mode_byte: bool,
    pub(crate) nowait: bool,
    pub(crate) overlapped: bool,
    pub(crate) inherit: bool,
    pub(crate) max_instances: u32,
    /// The requested buffer sizes, out of and into the server; 0 is the default.
    pub(crate) buffers: (u64, u64),
}

fn create_named_pipe(ctx: &mut HandlerContext<'_>, raw_name: &str) -> Result<WinApiHandlerResult> {
    // PIPE_ACCESS_* asks for a direction. WIE models every instance as duplex:
    // the guest-visible difference is which calls fail, and a half-duplex pipe
    // still rejects the unrequested direction by having no peer for it.
    let open_mode = low_u32(ctx.engine.read_rdx()?, "CreateNamedPipe open mode")?;
    let pipe_mode = low_u32(ctx.engine.read_r8()?, "CreateNamedPipe pipe mode")?;
    let max_instances = low_u32(ctx.engine.read_r9()?, "CreateNamedPipe max instances")?;
    let out_buffer = arg(&mut *ctx.engine, 4).unwrap_or(0);
    let in_buffer = arg(&mut *ctx.engine, 5).unwrap_or(0);
    let security_attributes = arg(&mut *ctx.engine, 7).unwrap_or(0);
    let pipe = NewPipe {
        byte_mode: (pipe_mode & PIPE_TYPE_MESSAGE) == 0,
        read_mode_byte: (pipe_mode & PIPE_READMODE_MESSAGE) == 0,
        nowait: (pipe_mode & PIPE_NOWAIT) != 0,
        overlapped: open_mode & FILE_FLAG_OVERLAPPED != 0,
        inherit: security_attributes_inherit(&mut *ctx.engine, security_attributes),
        max_instances,
        buffers: (out_buffer, in_buffer),
    };
    let made = make_named_pipe(ctx.state, raw_name, &pipe);
    ctx.state.process.last_error = made.err().unwrap_or(0);
    ctx.finish(made.unwrap_or(INVALID_HANDLE_VALUE))
}

/// Make an instance of the pipe `raw_name` and the handle of its server end, or
/// answer why not.
pub(crate) fn make_named_pipe(
    state: &mut WinApiState,
    raw_name: &str,
    new: &NewPipe,
) -> std::result::Result<u64, u32> {
    let &NewPipe {
        byte_mode,
        read_mode_byte,
        nowait,
        overlapped,
        inherit,
        max_instances,
        buffers: (out_buffer, in_buffer),
    } = new;
    let name = normalize_pipe_name(raw_name).ok_or(ERROR_INVALID_PARAMETER)?;
    let name_disp = name.clone();
    let max_instances = if max_instances == 0 {
        PIPE_UNLIMITED_INSTANCES
    } else {
        max_instances.min(PIPE_UNLIMITED_INSTANCES)
    };

    let capacity = |requested: u64| -> usize {
        let requested = usize::try_from(requested).unwrap_or(0);
        if requested == 0 {
            DEFAULT_PIPE_BUFFER
        } else {
            requested.clamp(DEFAULT_PIPE_BUFFER, MAX_PIPE_BUFFER)
        }
    };
    // The name index and the instance count are namespace-wide: an instance a
    // *child* created counts against this name's cap exactly as it would on one
    // machine.
    let instance_id = {
        let mut registry = lock_pipes();
        if let Some(instances) = registry.by_name.get(&name) {
            // Every instance of a name must agree on the pipe type, and the
            // count is capped by what the first instance asked for.
            if let Some(first) =
                instances
                    .first()
                    .and_then(|id| registry.pipes.get(id))
                    .map(|pipe| {
                        pipe.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                    })
            {
                if first.byte_mode != byte_mode {
                    return Err(ERROR_ACCESS_DENIED);
                }
                if u32::try_from(instances.len()).unwrap_or(u32::MAX) >= first.max_instances {
                    return Err(ERROR_PIPE_BUSY);
                }
            }
        }
        // Ids are namespace-wide: two sessions counting from 1 would name each
        // other's instances. The guard is already held, so the increment is
        // taken from it rather than through a second lock.
        registry.next_id = registry.next_id.saturating_add(1);
        let instance_id = registry.next_id;
        registry.pipes.insert(
            instance_id,
            Arc::new(Mutex::new(PipeInstance {
                name: name.clone(),
                to_server: PipeRing::new(capacity(in_buffer)),
                to_client: PipeRing::new(capacity(out_buffer)),
                state: PipeState::Listening,
                server_closed: false,
                byte_mode,
                max_instances,
                server_handles: 0,
                client_handles: 0,
                client_id: 0,
                server_waiters: EndWaiters::default(),
                client_waiters: EndWaiters::default(),
            })),
        );
        registry.by_name.entry(name).or_default().push(instance_id);
        registry.offers.wake();
        instance_id
    };
    let handle = state
        .kernel
        .sync
        .insert(KernelObject::NamedPipe(NamedPipeEnd {
            instance: instance_id,
            end: PipeEnd::Server,
            nowait,
            read_mode_byte,
            overlapped,
        }));
    if inherit {
        state.kernel.sync.set_inheritable(handle, true);
    }
    tracing::debug!(
        name = %name_disp,
        instance = instance_id,
        handle,
        inherit,
        "named pipe created"
    );
    Ok(handle)
}

pub(crate) fn handle_connect_named_pipe(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let overlapped = ctx.engine.read_rdx()?;
    let state = with_pipe(ctx.state, handle, |record, pipe| {
        if record.end != PipeEnd::Server {
            return None;
        }
        // A disconnected instance accepts no client; the connect is what
        // puts it back into the listening state it left after
        // `DisconnectNamedPipe`.
        if pipe.state == PipeState::Disconnected {
            pipe.state = PipeState::Listening;
        }
        Some((pipe.state, pipe.blocked_park(PipeEnd::Server)))
    })
    .flatten();
    let Some((state, park)) = state else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    tracing::debug!(handle, ?state, "ConnectNamedPipe");
    if state == PipeState::Listening {
        lock_pipes().offers.wake();
    }
    if state == PipeState::Connected {
        // Already attached: Windows reports failure with ERROR_PIPE_CONNECTED,
        // which callers treat as success.
        ctx.state.set_last_error(ERROR_PIPE_CONNECTED);
        return ctx.finish(0);
    }
    if state == PipeState::Closing {
        // The previous client is gone but not yet disconnected.
        ctx.state.set_last_error(ERROR_NO_DATA);
        return ctx.finish(0);
    }
    // An overlapped connect returns at once and completes when a client
    // attaches: through the port on an associated handle, else through the
    // OVERLAPPED's event alone (port 0), which Qt's QLocalServer waits on.
    if overlapped != 0
        && let Some(instance) = ctx
            .state
            .kernel
            .sync
            .named_pipe(handle)
            .copied()
            .filter(|record| record.overlapped)
            .map(|record| record.instance)
    {
        let (port, key) = completion_port_for(&mut *ctx.engine, ctx.state, handle, overlapped)
            .unwrap_or((NO_PORT, 0));
        write_overlapped(&mut *ctx.engine, overlapped, STATUS_PENDING, 0);
        let _replaced = ctx.state.os_floor().pending_pipe_connects.insert(
            handle,
            PendingPipeConnect {
                port,
                key,
                overlapped,
                instance,
                cancelled: false,
            },
        );
        arm_pipe_waker(ctx.state, instance, PipeEnd::Server, port);
        // A client may have attached before the waker was in place.
        service_port_reads(&mut *ctx.engine, ctx.state, port);
        ctx.state.set_last_error(ERROR_IO_PENDING);
        return ctx.finish(0);
    }
    // Block until a client opens the name, then re-enter and observe it.
    park_on_pipe(ctx.state, park)
}

pub(crate) fn handle_disconnect_named_pipe(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let record = ctx.state.kernel.sync.named_pipe(handle).copied();
    match record.map_or(Err(ERROR_INVALID_HANDLE), disconnect_client) {
        Ok(wake) => {
            wake.send();
            ctx.state.process.last_error = 0;
            ctx.finish(1)
        }
        Err(error) => {
            ctx.state.set_last_error(error);
            ctx.finish(0)
        }
    }
}

/// Part the server end `record` from its client.
///
/// The client keeps an instance of its own, so nothing it still does (its close
/// above all) reaches the next client of the server. What the server wrote stays
/// in there: on Windows a write goes straight into the read that waits for it, so
/// a server may write its answer and disconnect at once, as Crashpad does.
/// shortcut: a client that was not reading yet gets the bytes too, where Windows
/// drops them; tell the two apart if a program turns out to mind.
fn disconnect_client(record: NamedPipeEnd) -> Result<PipeWake, u32> {
    let mut registry = lock_pipes();
    let shared = registry
        .pipes
        .get(&record.instance)
        .cloned()
        .filter(|_| record.end == PipeEnd::Server)
        .ok_or(ERROR_INVALID_HANDLE)?;
    let mut pipe = shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if pipe.state == PipeState::Disconnected {
        // Nothing left to disconnect: Windows fails the second call.
        return Err(ERROR_PIPE_NOT_CONNECTED);
    }
    let wake = pipe.wake_both_ends();
    // A listening instance succeeds too: it has no client to drop, and the call
    // still takes it out of the listening state, so a client cannot attach until
    // ConnectNamedPipe re-listens.
    pipe.state = PipeState::Disconnected;
    pipe.to_server = PipeRing::new(pipe.to_server.capacity);
    let unread = PipeRing::new(pipe.to_client.capacity);
    let to_client = std::mem::replace(&mut pipe.to_client, unread);
    let client_id = std::mem::take(&mut pipe.client_id);
    let parted = PipeInstance {
        name: pipe.name.clone(),
        to_server: PipeRing::new(pipe.to_server.capacity),
        to_client,
        state: PipeState::Disconnected,
        server_closed: false,
        byte_mode: pipe.byte_mode,
        max_instances: pipe.max_instances,
        server_handles: 0,
        client_handles: std::mem::take(&mut pipe.client_handles),
        client_id,
        server_waiters: EndWaiters::default(),
        client_waiters: std::mem::take(&mut pipe.client_waiters),
    };
    // Gone if the client has closed its end already.
    if let Some(place) = registry.pipes.get_mut(&client_id) {
        *place = Arc::new(Mutex::new(parted));
    }
    Ok(wake)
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
    let offers = Arc::clone(&lock_pipes().offers);
    let observed = offers.observe();
    let os = ctx.state.os_floor();
    if !os.name_exists(&name) {
        ctx.state.set_last_error(ERROR_FILE_NOT_FOUND);
        return ctx.finish(0);
    }
    if os.free_instance(&name).is_some() {
        ctx.state.process.last_error = 0;
        return ctx.finish(1);
    }
    // Every instance is attached: wait for one to free up.
    Err(park_until(ctx.state, &offers, observed, None))
}

pub(crate) fn handle_get_named_pipe_info(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let flags_out = ctx.engine.read_rdx()?;
    let out_buf = ctx.engine.read_r8()?;
    let in_buf = ctx.engine.read_r9()?;
    let max_inst = arg(&mut *ctx.engine, 4)?;
    if let Some(end) = ctx.state.kernel.sync.pipe_end(handle).cloned() {
        // An anonymous pipe is a byte-type named pipe with one instance, whose
        // read end is the server end.
        let server = u32::from(end.direction == crate::ipc::PipeDirection::Read);
        let capacity = u32::try_from(end.pipe.capacity()).unwrap_or(u32::MAX);
        let engine = &mut *ctx.engine;
        for (out, value) in [
            (flags_out, server),
            (out_buf, capacity),
            (in_buf, capacity),
            (max_inst, 1),
        ] {
            if out != 0 {
                write_u32(engine, out, value)?;
            }
        }
        ctx.state.process.last_error = 0;
        return ctx.finish(1);
    }
    let Some(record) = ctx.state.kernel.sync.named_pipe(handle).copied() else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    let Some((byte_mode, out_capacity, in_capacity, max_instances)) =
        with_pipe(ctx.state, handle, |_, pipe| {
            (
                pipe.byte_mode,
                pipe.to_client.capacity,
                pipe.to_server.capacity,
                pipe.max_instances,
            )
        })
    else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    let mut flags = 0_u32;
    if record.end == PipeEnd::Server {
        flags |= 0x0000_0001; // PIPE_SERVER_END
    }
    if !byte_mode {
        flags |= 0x0000_0004; // PIPE_TYPE_MESSAGE
    }
    let out_capacity = u32::try_from(out_capacity).unwrap_or(0);
    let in_capacity = u32::try_from(in_capacity).unwrap_or(0);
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
    if ctx.state.kernel.sync.pipe_end(handle).is_some() {
        // Always PIPE_READMODE_BYTE | PIPE_WAIT (see the setter).
        let engine = &mut *ctx.engine;
        if state_out != 0 {
            write_u32(engine, state_out, 0)?;
        }
        if instances_out != 0 {
            write_u32(engine, instances_out, 1)?;
        }
        ctx.state.process.last_error = 0;
        return ctx.finish(1);
    }
    let Some(record) = ctx.state.kernel.sync.named_pipe(handle).copied() else {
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
    if ctx.state.kernel.sync.pipe_end(handle).is_some() {
        // Anonymous pipes are byte-type and always block: the mode they have is
        // the only one they accept.
        let accepted = mode & (PIPE_READMODE_MESSAGE | PIPE_NOWAIT) == 0;
        ctx.state.process.last_error = if accepted { 0 } else { ERROR_INVALID_PARAMETER };
        return ctx.finish(u64::from(accepted));
    }
    let Some(record) = ctx.state.kernel.sync.named_pipe(handle).copied() else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    let Some(byte_mode) = with_pipe(ctx.state, handle, |_, pipe| pipe.byte_mode) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    // A byte-mode pipe cannot be switched to message reads (Windows rejects the
    // request with ERROR_INVALID_PARAMETER).
    if !record.read_mode_byte && byte_mode {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    if let Some(record) = ctx.state.kernel.sync.named_pipe_mut(handle) {
        record.read_mode_byte = (mode & PIPE_READMODE_MESSAGE) == 0;
        record.nowait = (mode & PIPE_NOWAIT) != 0;
    }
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

    let requested = usize::try_from(buffer_len).unwrap_or(0);
    if let Some(end) = ctx.state.kernel.sync.pipe_end(handle).cloned() {
        if end.direction != crate::ipc::PipeDirection::Read {
            ctx.state.set_last_error(ERROR_ACCESS_DENIED);
            return ctx.finish(0);
        }
        let limit = if buffer_va == 0 { 0 } else { requested };
        let Some((bytes, available)) = end.pipe.peek(limit) else {
            ctx.state.set_last_error(ERROR_BROKEN_PIPE);
            return ctx.finish(0);
        };
        let engine = &mut *ctx.engine;
        if !bytes.is_empty() {
            engine.mem_write(buffer_va, &bytes)?;
        }
        for (out, value) in [
            (bytes_read_out, bytes.len()),
            (total_out, available),
            (left_out, 0),
        ] {
            if out != 0 {
                write_u32(engine, out, u32::try_from(value).unwrap_or(u32::MAX))?;
            }
        }
        ctx.state.process.last_error = 0;
        return ctx.finish(1);
    }
    let Some(peeked) = with_pipe(ctx.state, handle, |record, pipe| {
        let message_mode = !record.read_mode_byte && !pipe.byte_mode;
        let ring = match record.end {
            PipeEnd::Server => &pipe.to_server,
            PipeEnd::Client => &pipe.to_client,
        };
        let available = ring.len;
        if available == 0 && peer_read_failure(record.end, pipe) == Some(ERROR_BROKEN_PIPE) {
            return Err(ERROR_BROKEN_PIPE);
        }
        let head = ring.head_len();
        let take = if buffer_va == 0 {
            0
        } else if message_mode {
            requested.min(head)
        } else {
            requested.min(available)
        };
        Ok((ring.peek_prefix(take), available, message_mode, head))
    }) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    let (bytes, available, message_mode, head) = match peeked {
        Ok(peeked) => peeked,
        Err(error) => {
            ctx.state.set_last_error(error);
            return ctx.finish(0);
        }
    };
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
    if pipe.state == PipeState::Listening {
        // STATUS_PIPE_LISTENING: the server end is waiting for a client.
        return Some(ERROR_PIPE_LISTENING);
    }
    if pipe.state == PipeState::Closing {
        return Some(ERROR_BROKEN_PIPE);
    }
    if pipe.state != PipeState::Connected {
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
    if pipe.state == PipeState::Listening {
        // STATUS_PIPE_LISTENING: the server end is waiting for a client.
        return Some(ERROR_PIPE_LISTENING);
    }
    if pipe.state == PipeState::Closing {
        return Some(ERROR_NO_DATA);
    }
    if pipe.state != PipeState::Connected {
        return Some(ERROR_PIPE_NOT_CONNECTED);
    }
    None
}

// ── Named pipes: client side and data transfer ──────────────────────────────

/// `CreateFileW` on `\\.\pipe\…`: attach a client end to a free instance.
pub(crate) fn handle_create_pipe_client(
    ctx: &mut HandlerContext<'_>,
    raw_name: &str,
    inherit: bool,
    flags: u32,
) -> Result<WinApiHandlerResult> {
    match open_pipe_client(ctx.state, raw_name, flags & FILE_FLAG_OVERLAPPED != 0) {
        Some(handle) => {
            tracing::debug!(name = %raw_name, handle, "pipe client opened");
            if inherit {
                ctx.state.kernel.sync.set_inheritable(handle, true);
            }
            ctx.state.process.last_error = 0;
            ctx.finish(handle)
        }
        None => {
            // A client that cannot see an instance is the first line of any
            // cross-process IPC bug: the name may be registered in a *different*
            // session, and the guest only sees `ERROR_FILE_NOT_FOUND`.
            tracing::debug!(
                name = %raw_name,
                error = ctx.state.process.last_error,
                "pipe client found no instance"
            );
            ctx.finish(INVALID_HANDLE_VALUE)
        }
    }
}

/// The name of the pipe `handle` is an end of.
pub(crate) fn pipe_name(state: &WinApiState, handle: u64) -> Option<String> {
    with_pipe(state, handle, |_end, pipe| pipe.name.clone())
}

/// Attach a client end to a free instance of `raw_name`, or fail with the
/// documented last-error (`ERROR_FILE_NOT_FOUND` / `ERROR_PIPE_BUSY`).
pub(crate) fn open_pipe_client(
    state: &mut crate::WinApiState,
    raw_name: &str,
    overlapped: bool,
) -> Option<u64> {
    let Some(name) = normalize_pipe_name(raw_name) else {
        state.process.last_error = ERROR_FILE_NOT_FOUND;
        return None;
    };
    let Some(instance_id) = state.os_floor().free_instance(&name) else {
        state.process.last_error = if state.os_floor().name_exists(&name) {
            ERROR_PIPE_BUSY
        } else {
            ERROR_FILE_NOT_FOUND
        };
        return None;
    };
    let (client_id, read_mode_byte, connected) = {
        let mut registry = lock_pipes();
        let shared = registry.pipes.get(&instance_id).cloned()?;
        let mut pipe = shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if pipe.state != PipeState::Listening {
            // Another session's client was faster.
            state.process.last_error = ERROR_PIPE_BUSY;
            return None;
        }
        registry.next_id = registry.next_id.saturating_add(1);
        let client_id = registry.next_id;
        let _new = registry.pipes.insert(client_id, Arc::clone(&shared));
        pipe.client_id = client_id;
        pipe.state = PipeState::Connected;
        (client_id, pipe.byte_mode, pipe.wake_end(PipeEnd::Server))
    };
    let handle = state
        .kernel
        .sync
        .insert(KernelObject::NamedPipe(NamedPipeEnd {
            instance: client_id,
            end: PipeEnd::Client,
            nowait: false,
            read_mode_byte,
            overlapped,
        }));
    connected.send();
    Some(handle)
}

/// Whether `handle` is a named-pipe end opened `FILE_FLAG_OVERLAPPED`; `None`
/// when it is no named-pipe end.
pub(crate) fn pipe_is_overlapped(state: &crate::WinApiState, handle: u64) -> Option<bool> {
    let record = state.kernel.sync.named_pipe(handle).copied()?;
    Some(record.overlapped)
}

/// `FILE_PIPE_LOCAL_INFORMATION` of a named-pipe end, field by field; `None`
/// when `handle` is no named-pipe end. libuv compares the outbound quota with
/// what is free of it to know whether the peer has read everything.
pub(crate) fn pipe_local_info(state: &crate::WinApiState, handle: u64) -> Option<[u32; 10]> {
    with_pipe(state, handle, |record, pipe| {
        let quota = |size: usize| u32::try_from(size).unwrap_or(u32::MAX);
        let (inbound, outbound, server) = match record.end {
            PipeEnd::Server => (&pipe.to_server, &pipe.to_client, 1),
            PipeEnd::Client => (&pipe.to_client, &pipe.to_server, 0),
        };
        [
            u32::from(!pipe.byte_mode),
            2, // FILE_PIPE_FULL_DUPLEX
            pipe.max_instances,
            1,
            quota(inbound.capacity),
            quota(inbound.len),
            quota(outbound.capacity),
            quota(outbound.space()),
            match pipe.state {
                PipeState::Disconnected => 1,
                PipeState::Listening => 2,
                PipeState::Connected => 3,
                PipeState::Closing => 4,
            },
            server,
        ]
    })
}

/// The name a named-pipe handle's instance was created under, as the pipe
/// file system reports it (`FileNameInformation`): `\name`, relative to the
/// `\\.\pipe` device. `None` when `handle` is no named-pipe end.
pub(crate) fn pipe_file_name(state: &mut crate::WinApiState, handle: u64) -> Option<String> {
    let name = with_pipe(state, handle, |_, pipe| pipe.name.clone())?;
    // Instance names are normalized to `\\.\pipe\name`.
    Some(
        name.strip_prefix(r"\\.\pipe")
            .map_or_else(|| name.clone(), str::to_owned),
    )
}

/// Whether `handle` names a threadpool object or pool, which are no handles of
/// the handle table.
///
/// `SetHandleInformation` / `GetHandleInformation` validate their handle
/// against the process handle table, and these objects live here rather than in
/// the kernel object table — so the answer has to come from here. Chromium's
/// sandbox broker marks its IPC pipe inheritable with `SetHandleInformation`
/// and treats a refusal as fatal (`Check failed: ... Error (0x6)`).
pub(crate) fn is_guest_handle(state: &mut crate::WinApiState, handle: u64) -> bool {
    let floor = state.os_floor();
    floor.pools.contains(&handle) || tp_lock(&floor.threadpool).owns_handle(handle)
}

/// `ReadFile` on a pipe end.
///
/// `overlapped` is the guest `LPOVERLAPPED`. When the handle is associated with
/// a completion port — the only way Chromium's Mojo channel reads a pipe — the
/// read is armed on the port instead of being satisfied in place: the packet
/// arrives through `GetQueuedCompletionStatus`, which is the same route real
/// Windows uses, and the bytes come from the peer session's write.
pub(crate) fn handle_pipe_read(
    ctx: &mut HandlerContext<'_>,
    handle: u64,
    buffer_va: u64,
    to_read: u64,
    read_out: u64,
    overlapped: u64,
) -> Result<WinApiHandlerResult> {
    let requested = usize::try_from(to_read).unwrap_or(0);
    tracing::debug!(
        handle,
        requested,
        overlapped,
        end = ?ctx
            .state.kernel.sync.named_pipe(handle).copied()
            .map(|record| (record.instance, record.end)),
        "pipe read"
    );
    // A zero-byte read is valid: it waits for data and takes none, which is how
    // libuv watches a pipe.
    if requested != 0 && buffer_va == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    if let Some(association) = completion_port_for(&mut *ctx.engine, ctx.state, handle, overlapped)
    {
        return arm_pipe_read(ctx, handle, buffer_va, requested, overlapped, association);
    }
    let Some(outcome) = with_pipe(ctx.state, handle, |record, pipe| {
        let message_mode = !record.read_mode_byte && !pipe.byte_mode;
        let peer_failure = peer_read_failure(record.end, pipe);
        let ring = match record.end {
            PipeEnd::Server => &mut pipe.to_server,
            PipeEnd::Client => &mut pipe.to_client,
        };
        if ring.is_empty() {
            return Err(peer_failure.map_or_else(
                || PipeStall::Wait(pipe.blocked_park(record.end)),
                PipeStall::Failed,
            ));
        }
        let mut data = vec![0_u8; requested];
        let (read, truncated) = if message_mode {
            ring.read_message_into(&mut data)
        } else {
            let read = ring.read_bytes_into(&mut data);
            (read, false)
        };
        data.truncate(read);
        Ok((data, truncated, pipe.wake_writers(record.end.peer())))
    }) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    let (data, truncated, drained) = match outcome {
        Err(stall) => {
            match stall {
                PipeStall::Failed(error) => {
                    tracing::debug!(handle, error, "pipe read: peer failure");
                    ctx.state.set_last_error(error);
                }
                // Nothing queued and no failure: `PIPE_NOWAIT` reports zero
                // bytes as success, a blocking read parks and re-enters.
                PipeStall::Wait(_) if record_nowait(ctx.state, handle) => {
                    ctx.state.process.last_error = 0;
                    return ctx.finish(1);
                }
                // An overlapped read cannot block: it stays in flight and
                // completes through its event (no port to post to).
                PipeStall::Wait(_) if overlapped != 0 && record_overlapped(ctx.state, handle) => {
                    return arm_pipe_read(
                        ctx,
                        handle,
                        buffer_va,
                        requested,
                        overlapped,
                        (NO_PORT, 0),
                    );
                }
                PipeStall::Wait(park) => {
                    tracing::debug!(handle, "pipe read: empty, parking");
                    return park_on_pipe(ctx.state, park);
                }
            }
            return ctx.finish(0);
        }
        Ok(taken) => taken,
    };
    drained.send();
    tracing::debug!(handle, bytes = data.len(), "pipe read: satisfied");
    ctx.engine.mem_write(buffer_va, &data)?;
    if read_out != 0 {
        write_u32(
            &mut *ctx.engine,
            read_out,
            u32::try_from(data.len()).unwrap_or(0),
        )?;
    }
    if overlapped != 0 {
        // An overlapped read on a handle with no port still reports its byte
        // count through the OVERLAPPED, as Windows does.
        write_overlapped(
            &mut *ctx.engine,
            overlapped,
            0,
            u32::try_from(data.len()).unwrap_or(0),
        );
        signal_overlapped_event(&mut *ctx.engine, ctx.state, overlapped);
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

/// Whether `handle` was opened `FILE_FLAG_OVERLAPPED`.
fn record_overlapped(state: &mut crate::WinApiState, handle: u64) -> bool {
    state
        .kernel
        .sync
        .named_pipe(handle)
        .copied()
        .is_some_and(|record| record.overlapped)
}

/// Whether `handle` was opened `PIPE_NOWAIT` (reads never block).
fn record_nowait(state: &mut crate::WinApiState, handle: u64) -> bool {
    state
        .kernel
        .sync
        .named_pipe(handle)
        .copied()
        .is_some_and(|record| record.nowait)
}

/// Arm an overlapped read on a port-associated pipe handle.
///
/// Returns `FALSE` with `ERROR_IO_PENDING` — including when the bytes are
/// already queued, because Windows queues a completion packet for every
/// operation on an associated handle whether it completed inline or not. The
/// packet is pushed by [`complete_pending_pipe_read`], which
/// [`service_port_reads`] drives from the port getter.
fn arm_pipe_read(
    ctx: &mut HandlerContext<'_>,
    handle: u64,
    buffer_va: u64,
    requested: usize,
    overlapped: u64,
    association: (u64, u64),
) -> Result<WinApiHandlerResult> {
    let (port, key) = association;
    let Some(record) = ctx.state.kernel.sync.named_pipe(handle).copied() else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    write_overlapped(&mut *ctx.engine, overlapped, STATUS_PENDING, 0);
    // One outstanding read per handle, like Windows: a second replaces the
    // first (the replaced operation is dropped, not completed).
    let _replaced = ctx.state.os_floor().pending_pipe_reads.insert(
        handle,
        PendingPipeRead {
            port,
            key,
            overlapped,
            buffer_va,
            to_read: requested,
            instance: record.instance,
            end: record.end,
            read_mode_byte: record.read_mode_byte,
            cancelled: false,
            routine: None,
        },
    );
    arm_pipe_waker(ctx.state, record.instance, record.end, port);
    service_port_reads(&mut *ctx.engine, ctx.state, port);
    ctx.state.set_last_error(ERROR_IO_PENDING);
    ctx.finish(0)
}

/// Handles `KERNEL32.dll!ReadFileEx(hFile, lpBuffer, nNumberOfBytesToRead,
/// lpOverlapped, lpCompletionRoutine)` for named pipes.
///
/// Arms an overlapped read whose completion queues `lpCompletionRoutine` as a
/// user APC on the calling thread (`SleepEx` / alertable wait), and returns
/// `TRUE` on async launch as Windows specifies.
pub(crate) fn handle_read_file_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let buffer_va = ctx.engine.read_rdx()?;
    let to_read = ctx.engine.read_r8()? & 0xffff_ffff;
    let overlapped = ctx.engine.read_r9()?;
    let routine = arg(&mut *ctx.engine, 4)?;
    let requested = usize::try_from(to_read).unwrap_or(0);
    if (requested != 0 && buffer_va == 0) || overlapped == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let Some(record) = ctx.state.kernel.sync.named_pipe(handle).copied() else {
        ctx.state.set_last_error(120); // ERROR_CALL_NOT_IMPLEMENTED
        return ctx.finish(0);
    };
    let tid = ctx.state.current_tid();
    write_overlapped(&mut *ctx.engine, overlapped, STATUS_PENDING, 0);
    let _replaced = ctx.state.os_floor().pending_pipe_reads.insert(
        handle,
        PendingPipeRead {
            port: NO_PORT,
            key: 0,
            overlapped,
            buffer_va,
            to_read: requested,
            instance: record.instance,
            end: record.end,
            read_mode_byte: record.read_mode_byte,
            cancelled: false,
            routine: (routine != 0).then_some((tid, routine)),
        },
    );
    arm_pipe_waker(ctx.state, record.instance, record.end, NO_PORT);
    service_port_reads(&mut *ctx.engine, ctx.state, NO_PORT);
    ctx.state.set_last_error(0);
    ctx.finish(1)
}

/// Handles `KERNEL32.dll!WriteFileEx(hFile, lpBuffer, nNumberOfBytesToWrite,
/// lpOverlapped, lpCompletionRoutine)` for named pipes.
///
/// Writes bytes into the pipe ring, wakes any blocked readers, updates
/// `lpOverlapped`, and queues `lpCompletionRoutine` as a user APC on the
/// calling thread.
pub(crate) fn handle_write_file_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let buffer_va = ctx.engine.read_rdx()?;
    let to_write = ctx.engine.read_r8()? & 0xffff_ffff;
    let overlapped = ctx.engine.read_r9()?;
    let routine = arg(&mut *ctx.engine, 4)?;
    let requested = usize::try_from(to_write).unwrap_or(0);
    if (requested != 0 && buffer_va == 0) || overlapped == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    if ctx.state.kernel.sync.named_pipe(handle).is_none() {
        ctx.state.set_last_error(120); // ERROR_CALL_NOT_IMPLEMENTED
        return ctx.finish(0);
    }
    let mut bytes = vec![0_u8; requested];
    if requested > 0 {
        ctx.engine.mem_read(buffer_va, &mut bytes)?;
    }
    let Some(outcome) = with_pipe(ctx.state, handle, |record, pipe| {
        if let Some(error) = peer_write_failure(record.end, pipe) {
            return Err(error);
        }
        let ring = match record.end {
            PipeEnd::Server => &mut pipe.to_client,
            PipeEnd::Client => &mut pipe.to_server,
        };
        ring.push(&bytes);
        Ok((bytes.len(), pipe.wake_end(record.end.peer())))
    }) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    let (written, wake) = match outcome {
        Ok(res) => res,
        Err(error) => {
            ctx.state.set_last_error(error);
            return ctx.finish(0);
        }
    };
    wake.send();
    let written_u32 = u32::try_from(written).unwrap_or(u32::MAX);
    write_overlapped(&mut *ctx.engine, overlapped, 0, written_u32);
    if routine != 0 {
        let tid = ctx.state.current_tid();
        ctx.state.os_floor().apcs.push(
            tid,
            super::apc::Apc {
                routine,
                args: [0, u64::from(written_u32), overlapped],
            },
        );
    }
    ctx.state.set_last_error(0);
    ctx.finish(1)
}

/// `WriteFile` on a pipe end.
///
/// `overlapped` is the guest `LPOVERLAPPED`; on a port-associated handle the
/// write queues its completion packet instead of reporting through
/// `lpNumberOfBytesWritten`, as Windows does.
pub(crate) fn handle_pipe_write(
    ctx: &mut HandlerContext<'_>,
    handle: u64,
    buffer_va: u64,
    to_write: u64,
    written_out: u64,
    overlapped: u64,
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

    let association = completion_port_for(&mut *ctx.engine, ctx.state, handle, overlapped);
    let Some(written) = with_pipe(ctx.state, handle, |record, pipe| {
        let peer_failure = peer_write_failure(record.end, pipe);
        let ring = match record.end {
            PipeEnd::Server => &mut pipe.to_client,
            PipeEnd::Client => &mut pipe.to_server,
        };
        if let Some(error) = peer_failure {
            return Err(PipeStall::Failed(error));
        }
        if !ring.try_push(&data) {
            if record.overlapped && overlapped != 0 {
                ring.push(&data);
                pipe.waiters_mut(record.end).write_deferred = true;
                let place = (record.instance, record.end);
                return Ok((length, pipe.wake_end(record.end.peer()), Some(place)));
            }
            if !record.nowait {
                // A blocking pipe write is all-or-nothing: wait for the reader
                // to drain the ring, then re-enter and write everything.
                return Err(PipeStall::Wait(pipe.blocked_park(record.end)));
            }
            // PIPE_NOWAIT writes report what fits.
            let fits = ring.space().min(data.len());
            let head = data.get(..fits).unwrap_or_default().to_vec();
            if !ring.try_push(&head) {
                return Err(PipeStall::Failed(ERROR_NO_DATA));
            }
            return Ok((fits, pipe.wake_end(record.end.peer()), None));
        }
        Ok((length, pipe.wake_end(record.end.peer()), None))
    }) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    let (written, deferred) = match written {
        Ok((written, wake, deferred)) => {
            // Logged before the reader can run, so its completion comes after.
            tracing::debug!(
                handle,
                length,
                written,
                deferred = deferred.is_some(),
                "pipe write: queued"
            );
            wake.send();
            (written, deferred)
        }
        Err(PipeStall::Failed(error)) => {
            tracing::debug!(handle, error, "pipe write: peer failure");
            ctx.state.set_last_error(error);
            return ctx.finish(0);
        }
        Err(PipeStall::Wait(park)) => {
            tracing::debug!(handle, length, "pipe write: ring full, parking");
            return park_on_pipe(ctx.state, park);
        }
    };
    let written = u32::try_from(written).unwrap_or(0);
    if let Some((instance, end)) = deferred {
        let (port, key) = association.unwrap_or((NO_PORT, 0));
        write_overlapped(&mut *ctx.engine, overlapped, STATUS_PENDING, 0);
        ctx.state
            .os_floor()
            .pending_pipe_writes
            .push(PendingPipeWrite {
                handle,
                port,
                key,
                overlapped,
                instance,
                end,
                bytes: written,
            });
        arm_pipe_waker(ctx.state, instance, end, port);
        // The peer may have read between the push and the arming.
        service_port_reads(&mut *ctx.engine, ctx.state, port);
        ctx.state.set_last_error(ERROR_IO_PENDING);
        return ctx.finish(0);
    }
    if written_out != 0 {
        write_u32(&mut *ctx.engine, written_out, written)?;
    }
    if let Some((port, key)) = association {
        // The bytes are in the ring, so the peer can read them now; the
        // completion packet is what tells this guest the write finished.
        write_overlapped(&mut *ctx.engine, overlapped, 0, written);
        signal_overlapped_event(&mut *ctx.engine, ctx.state, overlapped);
        if let Some(port) = ctx.state.kernel.sync.port(port).cloned() {
            port.push(CompletionPacket {
                bytes: written,
                key,
                overlapped,
                status: 0,
            });
        }
        ctx.state.set_last_error(ERROR_IO_PENDING);
        return ctx.finish(0);
    }
    if overlapped != 0 {
        write_overlapped(&mut *ctx.engine, overlapped, 0, written);
        signal_overlapped_event(&mut *ctx.engine, ctx.state, overlapped);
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

/// A process ended: close the pipe ends it still holds. A guest that calls
/// `TerminateProcess` on itself (every Chromium process does) closes nothing,
/// and its peers learn that it is gone from the broken pipe alone.
pub fn close_process_pipes(state: &mut crate::WinApiState) {
    let sync = &mut state.kernel.sync;
    let ends: Vec<u64> = sync
        .objects
        .iter()
        .filter(|(_, object)| {
            matches!(
                object,
                KernelObject::PipeEnd(_) | KernelObject::NamedPipe(_)
            )
        })
        .map(|(handle, _)| handle.as_u64())
        .collect();
    for handle in ends {
        sync.release(handle);
    }
}

/// `handle` closed: nothing it does completes on a port any more.
pub(crate) fn forget_port_of(state: &mut crate::WinApiState, handle: u64) {
    state.os_floor().iocp_associations.remove(&handle);
    state.ws2().forget_polls(handle);
    state.httpapi().forget(handle);
}

/// Drop one end of an instance: tell the shared instance which side went away,
/// and free the name when the server end closes.
fn detach_pipe_end(record: NamedPipeEnd) {
    let Some(shared) = lock_pipes().pipes.get(&record.instance).cloned() else {
        return;
    };
    let (freed_name, wake) = {
        let mut pipe = shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A duplicate of the same end still holds the pipe open, so only the
        // last handle of an end disconnects it.
        if !pipe.release_end(record.end) {
            return;
        }
        let wake = pipe.wake_both_ends();
        match record.end {
            PipeEnd::Client => {
                // What the client wrote stays readable: a child's last output is
                // written just before it exits.
                pipe.state = PipeState::Closing;
                pipe.to_client = PipeRing::new(pipe.to_client.capacity);
                pipe.client_waiters.armed.clear();
                (None, wake)
            }
            PipeEnd::Server => {
                pipe.server_closed = true;
                pipe.state = PipeState::Disconnected;
                pipe.server_waiters.armed.clear();
                (Some(pipe.name.clone()), wake)
            }
        }
    };
    wake.send();
    if record.end == PipeEnd::Client {
        let _parted = lock_pipes().pipes.remove(&record.instance);
    }
    // The name index is the registry's, so it is updated after the instance
    // lock is released: registry → instance is the one nesting order the rest
    // of this module uses, and reversing it here would deadlock against
    // `with_pipe`.
    if let Some(name) = freed_name {
        // The name frees the moment the server closes its last end.
        let mut registry = lock_pipes();
        let empty = match registry.by_name.get_mut(&name) {
            Some(ids) => {
                ids.retain(|id| *id != record.instance);
                ids.is_empty()
            }
            None => false,
        };
        if empty {
            let _removed = registry.by_name.remove(&name);
            registry.offers.wake();
        }
    }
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
        _ => match open_pipe_client(ctx.state, &name, false) {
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
        ctx.state.kernel.sync.release(handle);
    }
    result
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
        // A `DWORD`: the upper half of its register or slot is the caller's junk.
        let length = usize::try_from(in_size & 0xFFFF_FFFF).unwrap_or(0);
        let mut data = vec![0_u8; length];
        if length > 0 && in_buffer != 0 {
            ctx.engine.mem_read(in_buffer, &mut data)?;
        }
        let Some(pushed) = with_pipe(ctx.state, handle, |record, pipe| {
            if let Some(error) = peer_write_failure(record.end, pipe) {
                return Err(PipeStall::Failed(error));
            }
            let ring = match record.end {
                PipeEnd::Server => &mut pipe.to_client,
                PipeEnd::Client => &mut pipe.to_server,
            };
            if !ring.try_push(&data) {
                return Err(PipeStall::Wait(pipe.blocked_park(record.end)));
            }
            Ok(pipe.wake_end(record.end.peer()))
        }) else {
            ctx.state.set_last_error(ERROR_INVALID_HANDLE);
            return ctx.finish(0);
        };
        match pushed {
            Ok(wake) => {
                wake.send();
                ctx.state.os_floor().pending_transacts.insert(
                    tid,
                    PendingTransact {
                        handle,
                        written: true,
                        owned: pending.is_some_and(|p| p.owned),
                    },
                );
            }
            Err(PipeStall::Failed(error)) => {
                ctx.state.set_last_error(error);
                return ctx.finish(0);
            }
            Err(PipeStall::Wait(park)) => return park_on_pipe(ctx.state, park),
        }
    }

    // Phase 2 — read one reply message.
    let requested = usize::try_from(out_size & 0xFFFF_FFFF).unwrap_or(0);
    if requested == 0 || out_buffer == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let Some(taken) = with_pipe(ctx.state, handle, |record, pipe| {
        let message_mode = force_message_mode || (!record.read_mode_byte && !pipe.byte_mode);
        let peer_failure = peer_read_failure(record.end, pipe);
        let ring = match record.end {
            PipeEnd::Server => &mut pipe.to_server,
            PipeEnd::Client => &mut pipe.to_client,
        };
        if ring.is_empty() {
            return Err(peer_failure.map_or_else(
                || PipeStall::Wait(pipe.blocked_park(record.end)),
                PipeStall::Failed,
            ));
        }
        let mut data = vec![0_u8; requested];
        let (read, truncated) = if message_mode {
            ring.read_message_into(&mut data)
        } else {
            let read = ring.read_bytes_into(&mut data);
            (read, false)
        };
        data.truncate(read);
        Ok((data, truncated, pipe.wake_writers(record.end.peer())))
    }) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    let (data, truncated, drained) = match taken {
        Ok(taken) => taken,
        Err(PipeStall::Failed(error)) => {
            // Over: the thread's next transaction writes its request again.
            let _failed = ctx.state.os_floor().pending_transacts.remove(&tid);
            ctx.state.set_last_error(error);
            return ctx.finish(0);
        }
        Err(PipeStall::Wait(park)) => return park_on_pipe(ctx.state, park),
    };
    drained.send();
    ctx.engine.mem_write(out_buffer, &data)?;
    if read_out != 0 {
        write_u32(
            &mut *ctx.engine,
            read_out,
            u32::try_from(data.len()).unwrap_or(0),
        )?;
    }
    let _finished = ctx.state.os_floor().pending_transacts.remove(&tid);
    if truncated {
        ctx.state.set_last_error(ERROR_MORE_DATA);
        return ctx.finish(0);
    }
    ctx.state.process.last_error = 0;
    ctx.finish(1)
}

/// Park the calling guest thread until the pipe `park` was sampled from moves,
/// then re-dispatch the same fake API.
fn park_on_pipe(state: &mut WinApiState, park: PtPark) -> Result<WinApiHandlerResult> {
    let tid = state.kernel.threads.current_tid();
    state.pthread().parks.insert(tid, park);
    Err(crate::WinApiControlSignal::HostPark {
        reason: crate::HostParkReason::PthreadWait,
    }
    .into())
}

/// Park the calling guest thread until a callback thread returns, and run the
/// handler again. None returns meanwhile: that takes the WinAPI lock.
fn park_on_callbacks(state: &mut WinApiState) -> Result<WinApiHandlerResult> {
    let returned = Arc::clone(&tp_lock(state.os_floor().threadpool()).returned);
    let observed = returned.observe();
    Err(park_until(state, &returned, observed, None))
}

// ── Vista+ Threadpool ───────────────────────────────────────────────────────

/// Start any threadpool callbacks that are due, and reap finished ones.
///
/// Called from the session's spawn drain (once per primary quantum, and inside
/// every park) and from the posting handlers. Never call it while holding a
/// `TpRuntime` borrow.
pub fn poll_threadpool(engine: &mut dyn CpuEngine, state: &mut crate::WinApiState) {
    reap_finished_callback_threads(state);
    timer_queue::finish_deletions(state);
    crate::console::ctrl::poll(engine, state);
    let primary = primary_inbox(state);
    {
        let mut tp = tp_lock(state.os_floor().threadpool());
        tp.retry = None;
        let _known = tp.primary.get_or_insert(primary);
    }
    // Port-less overlapped pipe operations complete by setting their event;
    // do it before resolving the waits below so a wait on that event fires.
    service_port_reads(engine, state, NO_PORT);
    let runtime = Arc::clone(state.os_floor().threadpool());

    // Resolve the handles armed waits watch before touching the runtime: both
    // need the state, and `resolve_wait_target` only reads `kernel.sync`.
    let signaled: HashSet<u64> = {
        let targets = tp_lock(&runtime).wait_targets();
        let mut set = HashSet::new();
        for target in targets {
            if crate::kernel32::sync::resolve_wait_target(state, target)
                .is_some_and(|object| object.is_signaled())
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
            Ok((handle, tid)) if handle != 0 => {
                tp_lock(&runtime).note_started(tid, dispatch);
                // The fire is the acquisition: a wait on an auto-reset event or
                // a semaphore takes its signal now, once, on the guest's behalf.
                if dispatch.target != 0
                    && let Some(target) =
                        crate::kernel32::sync::resolve_wait_target(state, dispatch.target)
                {
                    target.consume_signal();
                }
            }
            _ => tp_lock(&runtime).requeue(dispatch),
        }
    }
    watch_armed_waits(state);
}

/// Have the primary thread woken for whatever a poll is needed for next: by the
/// objects the armed waits watch, and by an earlier deadline than the one it
/// sleeps to.
fn watch_armed_waits(state: &mut crate::WinApiState) {
    let runtime = Arc::clone(state.os_floor().threadpool());
    let armed: HashSet<u64> = tp_lock(&runtime).wait_targets().into_iter().collect();
    let on_primary = state.kernel.threads.current_tid() == state.lock_message_queue().primary_tid;
    let mut tp = tp_lock(&runtime);
    let Some(primary) = tp.primary.clone() else {
        return;
    };
    tp.watched.retain(|handle, target| {
        let keep = armed.contains(handle);
        if !keep {
            target.exit_wait(&primary, Interest::Watch);
        }
        keep
    });
    let mut missed = false;
    for handle in armed {
        if tp.watched.contains_key(&handle) {
            continue;
        }
        if let Some(target) = crate::kernel32::sync::resolve_wait_target(state, handle) {
            target.enter_wait(&primary, Interest::Watch);
            // Another process may have signalled it since the poll looked.
            missed |= target.is_signaled();
            let _new = tp.watched.insert(handle, target);
        }
    }
    let next = tp.next_due();
    let sooner = next.is_some_and(|next| tp.next_poll.is_none_or(|known| next < known));
    tp.next_poll = next;
    if missed || (sooner && !on_primary) {
        primary.send();
    }
}

/// When the primary thread has to run [`poll_threadpool`] again if nothing wakes
/// it before.
pub fn next_threadpool_poll(state: &mut crate::WinApiState) -> Option<Instant> {
    tp_lock(state.os_floor().threadpool()).next_poll
}

/// Fire the threadpool wait that `handle`'s signal just satisfied.
///
/// Windows queues a registered wait's callback *inside* `SetEvent` /
/// `ReleaseSemaphore`: the threadpool owns its own threads, so no other guest
/// thread has to be doing anything for the callback to run. WIE dispatches a
/// callback by spawning a guest thread, which needs the engine and the state, so
/// the signalling handler runs the poll itself. Without this a signal that lands
/// while every other guest thread is parked — a message pump inside
/// `GetQueuedCompletionStatus`, a bounded `WaitForSingleObject` — is seen only at
/// the next park boundary that happens to drain, which for an idle guest is
/// never, and the callback the guest is waiting on never runs.
///
/// Cheap when nothing is registered: the armed-wait scan runs before any handle
/// resolution.
pub fn poll_threadpool_for_signal(
    engine: &mut dyn CpuEngine,
    state: &mut crate::WinApiState,
    handle: u64,
) {
    let runtime = Arc::clone(state.os_floor().threadpool());
    if !tp_lock(&runtime).waits_armed_on(handle) {
        return;
    }
    poll_threadpool(engine, state);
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
        forget_callback_thread(state, tid);
    }
}

/// Drop what a callback thread that returned leaves behind.
pub(crate) fn forget_callback_thread(state: &mut crate::WinApiState, tid: u32) {
    // `remove_tid`, not `by_tid.remove`: a thread harvested right after it
    // returned can still own the `active` slot, where a table-only removal
    // would leave its body (and its TLS) behind forever.
    let _dropped = state.kernel.threads.remove_tid(tid);
    let _context = state.kernel.sync.thread_cpu.remove(&tid);
    state.kernel.sync.objects.retain(
        |_, object| !matches!(object, crate::KernelObject::Thread(thread) if thread.tid == tid),
    );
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
        return park_on_callbacks(ctx.state);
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
        // In 100 ns units: negative is relative to now, positive an absolute
        // FILETIME, and zero is "at once".
        let raw = read_u64(&mut *ctx.engine, due_va)?;
        let signed = i64::from_le_bytes(raw.to_le_bytes());
        let hundred_ns = if signed < 0 {
            signed.unsigned_abs()
        } else {
            raw.saturating_sub(crate::port::system_time_filetime())
        };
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
        return park_on_callbacks(ctx.state);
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
        return park_on_callbacks(ctx.state);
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
                long: false,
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
    let flags = low_u32(ctx.engine.read_r8()?, "QueueUserWorkItem flags")?;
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
                long: flags & WT_EXECUTELONGFUNCTION != 0,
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
    let in_wait_thread = (flags & 0x0000_0004) != 0;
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
                in_wait_thread,
                running: 0,
            },
        );
        handle
    };
    write_u64(&mut *ctx.engine, out_ptr, handle)?;
    poll_threadpool(&mut *ctx.engine, &mut *ctx.state);
    ctx.state.process.last_error = 0;
    ctx.finish(1)
}

/// `BOOL UnregisterWait(HANDLE WaitHandle)` / `BOOL UnregisterWaitEx(HANDLE, HANDLE CompletionEvent)`
///
/// `ex` selects the second form, whose `CompletionEvent` is an event to signal
/// once no callback of the wait is running, or `INVALID_HANDLE_VALUE` to block
/// until then. Chromium's `ObjectWatcher::StopWatching` passes an event and
/// waits on it with no timeout, on the browser UI thread, so an event left
/// unsignalled hangs the browser.
pub(crate) fn handle_unregister_wait(
    ctx: &mut HandlerContext<'_>,
    ex: bool,
) -> Result<WinApiHandlerResult> {
    const INVALID_HANDLE_VALUE: u64 = u64::MAX;
    let handle = ctx.engine.read_rcx()?;
    let completion = if ex { ctx.engine.read_rdx()? } else { 0 };
    let tid = ctx.state.kernel.threads.current_tid();
    let runtime = Arc::clone(ctx.state.os_floor().threadpool());
    {
        let mut tp = tp_lock(&runtime);
        // A callback unregistering its own wait does not wait for itself.
        let own = tp
            .running
            .get(&tid)
            .is_some_and(|running| running.object == handle);
        let Some(wait) = tp.waits.get_mut(&handle) else {
            // Windows invalidates the wait handle: a second unregister fails
            // with ERROR_INVALID_HANDLE.
            drop(tp);
            ctx.state.set_last_error(ERROR_INVALID_HANDLE);
            return ctx.finish(0);
        };
        wait.armed = false;
        wait.rearm = false;
        let others = wait.running.saturating_sub(u32::from(own));
        if others > 0 && completion != 0 {
            // Park (the handler re-runs on wake) until those callbacks return;
            // the event is signalled on the run that finds them done.
            drop(tp);
            return park_on_callbacks(ctx.state);
        }
        let _removed = tp.waits.remove(&handle);
    }
    watch_armed_waits(ctx.state);
    if completion != 0 && completion != INVALID_HANDLE_VALUE {
        let _signalled = ctx.state.kernel.sync.signal_event(completion);
        poll_threadpool_for_signal(&mut *ctx.engine, ctx.state, completion);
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

/// Create a job object: allocate its handle, then record it in this table.
///
/// The record is what `SetInformationJobObject`, `QueryInformationJobObject`
/// and `IsProcessInJob` look the handle up in, so a handle without one answers
/// `ERROR_INVALID_HANDLE` — which Chromium's sandbox broker reports as
/// `SBOX_ERROR_CANNOT_INIT_JOB` and the guest prints as
/// `GPU process launch failed: error_code=47`. A named job is also entered in
/// `jobs_by_name`, where `OpenJobObjectW/A` resolves it.
pub(crate) fn create_job_object(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut crate::WinApiState,
    name_va: u64,
    wide: bool,
) -> Result<u64> {
    let name = if name_va == 0 {
        None
    } else if wide {
        Some(read_wide_string_from_cpu(engine, name_va, 256)?.to_ascii_lowercase())
    } else {
        Some(read_ansi_string_from_cpu(engine, name_va, 256)?.to_ascii_lowercase())
    };
    let job = Arc::new(JobObject::default());
    if let Some(name) = name.filter(|name| !name.is_empty()) {
        let by_name = &mut state.os_floor().jobs_by_name;
        by_name.insert(name, Arc::downgrade(&job));
    }
    Ok(state.kernel.sync.insert(KernelObject::Job(job)))
}

/// The end of `OpenJobObject*`: a new handle to the job named `key`.
fn open_job(ctx: &mut HandlerContext<'_>, key: &str) -> Result<WinApiHandlerResult> {
    let job = ctx.state.os_floor().jobs_by_name.get(key);
    if let Some(job) = job.and_then(Weak::upgrade) {
        let handle = ctx.state.kernel.sync.insert(KernelObject::Job(job));
        ctx.finish(handle)
    } else {
        ctx.state.set_last_error(ERROR_FILE_NOT_FOUND);
        ctx.finish(0)
    }
}

pub(crate) fn handle_open_job_object_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let name_va = ctx.engine.read_r8()?;
    if name_va == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let key = read_wide_string_from_cpu(&mut *ctx.engine, name_va, 256)?.to_ascii_lowercase();
    open_job(ctx, &key)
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
    open_job(ctx, &key)
}

/// `JobObjectAssociateCompletionPortInformation`.
const JOB_OBJECT_ASSOCIATE_COMPLETION_PORT: u64 = 7;

pub(crate) fn handle_set_information_job_object(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let job_handle = ctx.engine.read_rcx()?;
    let class = ctx.engine.read_rdx()? & 0xffff_ffff;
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
    let Some(job) = ctx.state.kernel.sync.job(job_handle) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    if class == JOB_OBJECT_ASSOCIATE_COMPLETION_PORT {
        let field = |at: usize| {
            let bytes = data.get(at..at + 8)?;
            Some(u64::from_le_bytes(bytes.try_into().ok()?))
        };
        let (Some(key), Some(port)) = (field(0), field(8)) else {
            ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
            return ctx.finish(0);
        };
        // A null port ends the association.
        job.members().port = ctx
            .state
            .kernel
            .sync
            .port(port)
            .map(|port| (Arc::clone(port), key));
        return ctx.finish(1);
    }
    *job.limits() = data;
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
        let Some(job) = ctx.state.kernel.sync.job(job_handle) else {
            ctx.state.set_last_error(ERROR_INVALID_HANDLE);
            return ctx.finish(0);
        };
        job.limits().clone()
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
    if ctx.state.kernel.sync.job(job_handle).is_none() {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    }
    ctx.finish(1)
}

pub(crate) fn handle_is_process_in_job(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _process = ctx.engine.read_rcx()?;
    let _job = ctx.engine.read_rdx()?;
    let result_ptr = ctx.engine.read_r8()?;
    if result_ptr == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    // shortcut: no process says it is in a job, since a job limits nothing here;
    // answer from `ProcessObject::jobs` once one does.
    write_u32(&mut *ctx.engine, result_ptr, 0)?;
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
    /// A pipe name no other harness uses.
    ///
    /// Names are process-wide and the test binary is one process, so a shared
    /// name would let one test's pipe type refuse another test's server.
    fn fresh_pipe_name() -> String {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        format!(r"\\.\pipe\wie-test-{id}")
    }
    /// `PIPE_ACCESS_DUPLEX`.
    const DUPLEX: u64 = 0x3;

    /// One guest CPU + state pair, with the stack pointer reset per dispatch so
    /// every handler sees a fresh Win64 call frame.
    struct Harness {
        engine: IcedCpu,
        state: WinApiState,
        rsp: u64,
        /// The pipe [`Self::create_server`] and [`Self::open_client`] share.
        pipe_name: String,
        /// The state's threadpool runtime, held so a guard can outlive the
        /// state borrow the accessor needs.
        runtime: Arc<Mutex<TpRuntime>>,
    }

    impl Harness {
        fn new() -> Self {
            Self::with_state(test_state())
        }

        /// A harness over an *existing* state: the second call is the other
        /// session of a parent/child pair, which is what a cross-session test
        /// needs (two `WinApiState`s, one host process).
        fn with_state(mut state: WinApiState) -> Self {
            let mut engine = test_engine();
            let rsp = engine.read_rsp().expect("read the fixture stack pointer");
            let runtime = Arc::clone(state.os_floor().threadpool());
            Self {
                engine,
                state,
                rsp,
                pipe_name: fresh_pipe_name(),
                runtime,
            }
        }

        fn set_regs(&mut self, rcx: u64, rdx: u64, r8: u64, r9: u64) {
            self.engine.write_rcx(rcx).expect("rcx");
            self.engine.write_rdx(rdx).expect("rdx");
            self.engine.write_r8(r8).expect("r8");
            self.engine.write_r9(r9).expect("r9");
        }

        /// Clear the outgoing stack-argument area.
        ///
        /// The area lives in the fixture's stack, so a value written for one
        /// handler is still there for the next one: a stale `LPOVERLAPPED`
        /// would silently turn a plain `ReadFile` into an overlapped one.
        fn no_stack_args(&mut self) {
            let zeros = [0_u8; 64];
            self.engine
                .mem_write(self.rsp + 0x28, &zeros)
                .expect("clear stack arguments");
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

        /// Create a server end of this harness's own pipe.
        fn create_server(&mut self, pipe_mode: u64) -> u64 {
            self.create_server_named(&self.pipe_name.clone(), pipe_mode)
        }

        /// Create a server end of `name`, with an inheritable
        /// `SECURITY_ATTRIBUTES` when `send_attributes` carries one.
        fn create_server_named(&mut self, name: &str, pipe_mode: u64) -> u64 {
            self.write_wide(NAME_SCRATCH, name);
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
            self.open_client_named(&self.pipe_name.clone(), 0)
        }

        /// Open a client end of `name` through the `CreateFileW` route, passing
        /// `security_attributes` as `lpSecurityAttributes`.
        fn open_client_named(&mut self, name: &str, security_attributes: u64) -> u64 {
            self.write_wide(NAME_SCRATCH, name);
            self.set_regs(NAME_SCRATCH, 0, 0, security_attributes);
            let inherit = security_attributes_inherit(&mut self.engine, security_attributes);
            self.call_ok(|ctx| handle_create_pipe_client(ctx, name, inherit, 0))
        }

        fn pipe_write(&mut self, handle: u64, data: &[u8]) -> u64 {
            self.no_stack_args();
            let len = u64::try_from(data.len()).expect("length");
            self.write_bytes(DATA_SCRATCH, data);
            self.set_regs(handle, DATA_SCRATCH, len, 0);
            self.call(|ctx| handle_pipe_write(ctx, handle, DATA_SCRATCH, len, 0, 0))
                .expect("pipe write must not block when the ring has room")
        }

        fn pipe_read(
            &mut self,
            handle: u64,
            len: usize,
            count_out: u64,
        ) -> std::result::Result<u64, crate::WinApiControlSignal> {
            self.no_stack_args();
            let want = u64::try_from(len).expect("length");
            self.set_regs(handle, DATA_SCRATCH, want, count_out);
            self.call(|ctx| handle_pipe_read(ctx, handle, DATA_SCRATCH, want, count_out, 0))
        }

        /// The inherited-handle list `CreateProcessW(bInheritHandles = TRUE)`
        /// would collect, with `listed` as the `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`
        /// filter (`None` = no list, so plain inheritance).
        fn collect_inherited(
            &mut self,
            listed: Option<&[u64]>,
        ) -> Vec<crate::handle_table::InheritedHandle> {
            crate::kernel32::ipc::InheritedSpawnState::collect(
                &mut self.state,
                &mut self.engine,
                true,
                0,
                listed,
            )
            .expect("collect the inherited handles")
            .handles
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

    /// One write larger than the pipe's buffer (Chromium's Mojo writes 50 KB+
    /// messages over default-buffer pipes) must land on an empty ring: Windows
    /// blocks the writer only until the reader drains, and never rejects a
    /// write for exceeding the buffer. An oversized write over a ring that
    /// still holds an unread message must still park.
    #[test]
    fn named_pipe_write_larger_than_the_buffer_lands_on_an_empty_ring() {
        const BIG_BUF: u64 = 0x20000;
        const BIG_LEN: usize = 0x1_0000;

        let mut h = Harness::new();
        let server = h.create_server(0x0000_0006);
        let client = h.open_client();

        // The buffers the harness requests are 4096, so this message exceeds
        // the ring's capacity fivefold.
        let big: Vec<u8> = (0..BIG_LEN)
            .map(|i| u8::try_from(i % 251).expect("byte"))
            .collect();
        h.pipe_write(client, &big);

        // The message arrives whole: byte-mode-style reads drain it in pieces.
        // The count slot sits past the staged buffer: DATA_SCRATCH holds the
        // whole 64 KB message, and a count write inside it would corrupt the
        // bytes under comparison.
        let count_va = 0x1_A000;
        let mut seen = 0_usize;
        while seen < BIG_LEN {
            let want = BIG_LEN - seen;
            assert_eq!(h.pipe_read(server, want, count_va).expect("read"), 1);
            let got = h.read_u32_at(count_va) as usize;
            assert!(got > 0 && got <= want, "progress, not regress: {got}");
            assert_eq!(h.read_bytes(DATA_SCRATCH, got), &big[seen..seen + got]);
            seen += got;
        }
        assert_eq!(seen, BIG_LEN, "every byte crossed the pipe");

        // With the ring holding an unread message, an oversized write parks:
        // the all-or-nothing rule still applies while bytes are queued.
        h.pipe_write(client, b"queued");
        let oversized = vec![0x5A_u8; 0x8000];
        h.no_stack_args();
        h.write_bytes(BIG_BUF, &oversized);
        h.set_regs(client, BIG_BUF, oversized.len() as u64, 0);
        assert!(
            matches!(
                h.call(|ctx| handle_pipe_write(ctx, client, BIG_BUF, oversized.len() as u64, 0, 0)),
                Err(crate::WinApiControlSignal::HostPark {
                    reason: crate::HostParkReason::PthreadWait
                })
            ),
            "an oversized write over an occupied ring must park"
        );

        // After the reader drains, the parked write's retry lands whole.
        assert_eq!(h.pipe_read(server, 16, count_va).expect("read"), 1);
        assert_eq!(h.read_bytes(DATA_SCRATCH, 6), b"queued");
        h.no_stack_args();
        h.write_bytes(BIG_BUF, &oversized);
        h.set_regs(client, BIG_BUF, oversized.len() as u64, 0);
        assert_eq!(
            h.call_ok(|ctx| handle_pipe_write(ctx, client, BIG_BUF, oversized.len() as u64, 0, 0)),
            1,
            "the retry succeeds once the ring is empty"
        );
        // And the oversized reply crosses whole: drain and compare.
        let mut seen = 0_usize;
        while seen < oversized.len() {
            let want = oversized.len() - seen;
            assert_eq!(h.pipe_read(server, want, count_va).expect("read"), 1);
            let got = h.read_u32_at(count_va) as usize;
            assert!(got > 0 && got <= want, "progress, not regress: {got}");
            assert_eq!(
                h.read_bytes(DATA_SCRATCH, got),
                &oversized[seen..seen + got]
            );
            seen += got;
        }
        assert_eq!(seen, oversized.len(), "every byte of the retry crossed");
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

    /// Crashpad's handler answers, disconnects and listens again at once: the
    /// client still gets its answer, and closing its end leaves the next
    /// client's connection alone.
    #[test]
    fn a_server_may_disconnect_right_after_its_answer() {
        let mut h = Harness::new();
        let server = h.create_server(0x0000_0006);
        let client = h.open_client();
        let (in_va, out_va, count_va) = (0xB000, 0xB100, 0xB300);
        h.write_bytes(in_va, b"ping");
        h.set_regs(client, in_va, 4, out_va);
        h.stack_args(&[16, 0, 0]);
        assert!(h.call(handle_transact_named_pipe).is_err(), "no answer yet");

        assert_eq!(h.pipe_read(server, 16, count_va).expect("read"), 1);
        h.pipe_write(server, b"pong");
        h.set_regs(server, 0, 0, 0);
        assert_eq!(h.call_ok(handle_disconnect_named_pipe), 1);
        h.set_regs(server, 0, 0, 0);
        assert!(h.call(handle_connect_named_pipe).is_err(), "listening");
        let next = h.open_client();

        h.set_regs(client, in_va, 4, out_va);
        h.stack_args(&[16, 0, 0]);
        assert_eq!(h.call_ok(handle_transact_named_pipe), 1);
        assert_eq!(h.read_bytes(out_va, 4), b"pong");
        // Nobody answers a second one, and the one after starts afresh.
        for _ in 0..2 {
            h.set_regs(client, in_va, 4, out_va);
            h.stack_args(&[16, 0, 0]);
            assert_eq!(h.call_ok(handle_transact_named_pipe), 0);
            assert_eq!(h.state.process.last_error, ERROR_PIPE_NOT_CONNECTED);
        }
        h.set_regs(client, 0, 0, 0);
        assert_eq!(h.call_ok(crate::kernel32::file_io::handle_close_handle), 1);

        h.pipe_write(next, b"next");
        assert_eq!(h.pipe_read(server, 16, count_va).expect("read"), 1);
        assert_eq!(h.read_u32_at(count_va), 4);
    }

    // ── Pipes: lifecycle ────────────────────────────────────────────────────

    #[test]
    fn named_pipe_disconnect_of_a_listening_instance_succeeds_once() {
        let mut h = Harness::new();
        let server = h.create_server(0);

        // No client ever attached, so there is nothing to drop — Windows still
        // reports success and takes the instance out of the listening state.
        h.set_regs(server, 0, 0, 0);
        assert_eq!(h.call_ok(handle_disconnect_named_pipe), 1);
        h.set_regs(server, 0, 0, 0);
        assert_eq!(h.call_ok(handle_disconnect_named_pipe), 0);
        assert_eq!(h.state.process.last_error, ERROR_PIPE_NOT_CONNECTED);

        // A disconnected instance accepts nobody until ConnectNamedPipe
        // re-listens, so the client open fails and the name is still taken.
        assert_eq!(h.open_client(), INVALID_HANDLE_VALUE);
        assert_eq!(h.state.process.last_error, ERROR_PIPE_BUSY);

        h.set_regs(server, 0, 0, 0);
        assert!(
            h.call(handle_connect_named_pipe).is_err(),
            "ConnectNamedPipe must re-listen and park"
        );
        let client = h.open_client();
        assert!(client >= FIRST_OS_FLOOR_HANDLE, "client handle {client:#x}");
        h.set_regs(server, 0, 0, 0);
        assert_eq!(h.call_ok(handle_connect_named_pipe), 0);
        assert_eq!(h.state.process.last_error, ERROR_PIPE_CONNECTED);
    }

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

        // The client stays disconnected, also once the server end closes.
        h.set_regs(server, 0, 0, 0);
        assert_eq!(h.call_ok(crate::kernel32::file_io::handle_close_handle), 1);
        let count_va = 0xA074;
        assert_eq!(
            h.pipe_read(client, 16, count_va)
                .expect("read must not park"),
            0
        );
        assert_eq!(h.state.process.last_error, ERROR_PIPE_NOT_CONNECTED);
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
        // A minute in the future, in 100 ns units: from now, then as a FILETIME.
        const MINUTE: i64 = 600_000_000;
        let now = i64::try_from(crate::port::system_time_filetime()).expect("a FILETIME");
        for due in [-MINUTE, now + MINUTE] {
            h.write_bytes(due_va, &due.to_le_bytes());
            h.set_regs(timer, due_va, 0, 0);
            let _ = h.call_ok(handle_tp_set_timer);

            h.set_regs(timer, 0, 0, 0);
            assert_eq!(h.call_ok(handle_tp_is_timer_set), 1);
            assert!(h.state.kernel.sync.pending_spawns.is_empty(), "not due yet");
        }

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

    fn signaled(h: &Harness, handle: u64) -> bool {
        crate::kernel32::sync::resolve_wait_target(&h.state, handle)
            .expect("a waitable object")
            .is_signaled()
    }

    /// `CreateTimerQueueTimer` on the default queue.
    fn queue_timer(h: &mut Harness, due: u64, period: u64, flags: u64) -> u64 {
        let out_va = 0xC068;
        h.set_regs(out_va, 0, CALLBACK, PARAMETER);
        h.stack_args(&[due, period, flags]);
        assert_eq!(h.call_ok(timer_queue::handle_create_timer_queue_timer), 1);
        read_u64(&mut h.engine, out_va).expect("timer handle")
    }

    #[test]
    fn queue_timer_callback_takes_the_parameter_and_true() {
        let mut h = Harness::new();
        let _timer = queue_timer(&mut h, 0, 0, 0);
        assert_eq!(h.state.kernel.sync.pending_spawns.len(), 1);
        let spawn = h.state.kernel.sync.pending_spawns[0].clone();
        assert_eq!(spawn.start_address, CALLBACK);
        let context = h.state.saved_thread_context(spawn.tid).expect("context");
        assert_eq!(context.gpr[1], PARAMETER, "RCX = lpParameter");
        assert_eq!(context.gpr[2], 1, "RDX = TimerOrWaitFired");
    }

    #[test]
    fn deleting_an_idle_queue_timer_signals_at_once_and_ends_the_handle() {
        let mut h = Harness::new();
        let timer = queue_timer(&mut h, 60_000, 0, 0);
        let (event, _object) = h.state.kernel.sync.register_event(true, false);
        h.set_regs(0, timer, event, 0);
        assert_eq!(h.call_ok(timer_queue::handle_delete_timer_queue_timer), 1);
        assert!(signaled(&h, event));
        h.set_regs(0, timer, event, 0);
        assert_eq!(h.call_ok(timer_queue::handle_delete_timer_queue_timer), 0);
        assert_eq!(h.state.process.last_error, ERROR_INVALID_HANDLE);
    }

    #[test]
    fn deleting_a_running_queue_timer_pends_until_its_callback_returns() {
        let mut h = Harness::new();
        let timer = queue_timer(&mut h, 0, 10, 0);
        let tid = h.state.kernel.sync.pending_spawns[0].tid;

        // INVALID_HANDLE_VALUE waits in the call.
        h.set_regs(0, timer, u64::MAX, 0);
        assert!(
            h.call(timer_queue::handle_delete_timer_queue_timer)
                .is_err()
        );

        // An event is set later, and the call reports the delete as pending.
        let (event, _object) = h.state.kernel.sync.register_event(true, false);
        h.set_regs(0, timer, event, 0);
        assert_eq!(h.call_ok(timer_queue::handle_delete_timer_queue_timer), 0);
        assert_eq!(h.state.process.last_error, ERROR_IO_PENDING);
        assert!(!signaled(&h, event));

        h.state.finish_thread_object(tid, 0);
        poll_threadpool(&mut h.engine, &mut h.state);
        assert!(signaled(&h, event));
        assert!(!h.threadpool().timers.contains_key(&timer));
    }

    #[test]
    fn deleting_a_timer_queue_takes_its_timers_along() {
        let mut h = Harness::new();
        let queue = h.call_ok(timer_queue::handle_create_timer_queue);
        let out_va = 0xC070;
        h.set_regs(out_va, queue, CALLBACK, PARAMETER);
        h.stack_args(&[60_000, 0, 0]);
        assert_eq!(h.call_ok(timer_queue::handle_create_timer_queue_timer), 1);
        let other = queue_timer(&mut h, 60_000, 0, 0);

        h.set_regs(queue, u64::MAX, 0, 0);
        let delete =
            |ctx: &mut HandlerContext<'_>| timer_queue::handle_delete_timer_queue(ctx, true);
        assert_eq!(h.call_ok(delete), 1);
        let left: Vec<u64> = h.threadpool().timers.keys().copied().collect();
        assert_eq!(left, [other], "the default queue keeps its timer");

        // The queue is gone for new timers too.
        h.set_regs(out_va, queue, CALLBACK, PARAMETER);
        assert_eq!(h.call_ok(timer_queue::handle_create_timer_queue_timer), 0);
        assert_eq!(h.state.process.last_error, ERROR_INVALID_HANDLE);
    }

    #[test]
    fn a_wait_thread_callback_never_overlaps_itself() {
        const WT_EXECUTEINWAITTHREAD: u64 = 4;
        let mut h = Harness::new();
        // Manual reset: it stays signalled until the callback resets it.
        let (event, _object) = h.state.kernel.sync.register_event(true, true);
        h.set_regs(0xC048, event, CALLBACK, PARAMETER);
        h.stack_args(&[u64::from(crate::INFINITE), WT_EXECUTEINWAITTHREAD]);
        assert_eq!(h.call_ok(handle_register_wait_for_single_object), 1);
        poll_threadpool(&mut h.engine, &mut h.state);
        assert_eq!(h.state.kernel.sync.pending_spawns.len(), 1);

        let tid = h.state.kernel.sync.pending_spawns[0].tid;
        h.threadpool().complete(tid);
        poll_threadpool(&mut h.engine, &mut h.state);
        assert_eq!(h.state.kernel.sync.pending_spawns.len(), 2);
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

        // The signal came first, so the registration itself is the dispatch.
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
        assert_eq!(h.call_ok(|ctx| handle_unregister_wait(ctx, false)), 1);
        h.set_regs(wait, 0, 0, 0);
        assert_eq!(h.call_ok(|ctx| handle_unregister_wait(ctx, false)), 0);
        assert_eq!(h.state.process.last_error, ERROR_INVALID_HANDLE);
    }

    /// A signal that lands *after* the registration fires the callback from the
    /// signal itself, with no other thread having to park.
    ///
    /// This is the Chromium `ObjectWatcher` shape: `WSAEventSelect` associates an
    /// event, `connect` pends, `RegisterWaitForSingleObject` arms it, and the
    /// FD_CONNECT signal arrives later on the network thread. Before the signal
    /// hook existed the callback ran only when some other guest thread happened to
    /// drain the spawn queue, so a guest whose other threads were all parked (a
    /// message pump in `GetQueuedCompletionStatus`, a bounded
    /// `WaitForSingleObject`) never saw it.
    #[test]
    fn threadpool_signal_fires_an_armed_wait_without_another_park() {
        let mut h = Harness::new();
        let (event, _object) = h.state.kernel.sync.register_event(true, false);
        let out_va = 0xC058;
        h.set_regs(out_va, event, CALLBACK, PARAMETER);
        h.stack_args(&[u64::from(crate::INFINITE), 0x0000_0008]);
        assert_eq!(h.call_ok(handle_register_wait_for_single_object), 1);
        let wait = read_u64(&mut h.engine, out_va).expect("wait handle");

        // Nothing for a signal nobody sent, and nothing for a handle no wait
        // watches: the hook is a poll only when a registration is interested.
        let (other, _other_object) = h.state.kernel.sync.register_event(true, true);
        poll_threadpool_for_signal(&mut h.engine, &mut h.state, other);
        assert!(
            h.state.kernel.sync.pending_spawns.is_empty(),
            "an unrelated signal spawns nothing"
        );

        // The event's own signal is the dispatch.
        assert!(h.state.kernel.sync.signal_event(event));
        poll_threadpool_for_signal(&mut h.engine, &mut h.state, event);
        assert_eq!(h.state.kernel.sync.pending_spawns.len(), 1);
        let spawn = h.state.kernel.sync.pending_spawns[0].clone();
        assert_eq!(spawn.start_address, CALLBACK);
        let context = h
            .state
            .saved_thread_context(spawn.tid)
            .expect("wait context");
        assert_eq!(context.gpr[1], PARAMETER, "RCX = lpParameter");
        assert_eq!(context.gpr[2], 0, "RDX = FALSE: the wait fired");

        // WT_EXECUTEONLYONCE: the registration is spent, so a second signal
        // must not manufacture a second callback thread.
        h.state.kernel.sync.pending_spawns.clear();
        assert!(h.state.kernel.sync.signal_event(event));
        poll_threadpool_for_signal(&mut h.engine, &mut h.state, event);
        assert!(
            h.state.kernel.sync.pending_spawns.is_empty(),
            "an only-once wait does not re-fire"
        );
        let armed = {
            let tp = h.threadpool();
            tp.waits.get(&wait).is_some_and(|w| w.armed)
        };
        assert!(!armed, "the fired registration is disarmed");
    }

    /// A fired wait takes the signal it consumed, and a semaphore's unit is
    /// taken exactly once — by the fire, not by the readiness probe.
    #[test]
    fn threadpool_fire_takes_exactly_one_acquisition() {
        let mut h = Harness::new();
        let (semaphore, _object) = h.state.kernel.sync.register_semaphore(2, 4);
        let out_va = 0xC060;
        h.set_regs(out_va, semaphore, CALLBACK, PARAMETER);
        h.stack_args(&[u64::from(crate::INFINITE), 0x0000_0008]);
        assert_eq!(h.call_ok(handle_register_wait_for_single_object), 1);

        // Three polls see the signalled target and produce one fire; the two
        // units a consuming probe would have drained stay in the semaphore.
        poll_threadpool(&mut h.engine, &mut h.state);
        poll_threadpool(&mut h.engine, &mut h.state);
        assert_eq!(
            h.state.kernel.sync.pending_spawns.len(),
            1,
            "one fire, and the only-once registration is spent"
        );
        let count = match h.state.kernel.sync.object(semaphore) {
            Some(crate::KernelObject::Semaphore(sem)) => {
                sem.state.lock().map(|g| g.count).unwrap_or(-1)
            }
            _ => -1,
        };
        assert_eq!(count, 1, "the fire took one unit, not one per poll");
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

    /// Work that says it waits for long leaves the pool's own threads to the
    /// callbacks that do not.
    #[test]
    fn threadpool_long_work_does_not_hold_up_a_registered_wait() {
        let mut h = Harness::new();
        for _ in 0..=TP_MAX_CONCURRENT_CALLBACKS {
            h.set_regs(CALLBACK, PARAMETER, u64::from(WT_EXECUTELONGFUNCTION), 0);
            assert_eq!(h.call_ok(handle_queue_user_work_item), 1);
        }
        let long = usize::try_from(TP_MAX_CONCURRENT_CALLBACKS).expect("cap") + 1;
        assert_eq!(h.state.kernel.sync.pending_spawns.len(), long);

        let (event, _object) = h.state.kernel.sync.register_event(false, true);
        h.set_regs(0xC058, event, CALLBACK, PARAMETER);
        h.stack_args(&[u64::from(crate::INFINITE), 0x0000_0008]);
        assert_eq!(h.call_ok(handle_register_wait_for_single_object), 1);
        assert_eq!(h.state.kernel.sync.pending_spawns.len(), long + 1);

        // A returned one gives back the slot it took, and not one of the pool's.
        let tid = h.state.kernel.sync.pending_spawns[0].tid;
        h.state.finish_thread_object(tid, 0);
        let tp = h.threadpool();
        assert_eq!((tp.live, tp.live_long as usize), (1, long - 1));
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

    // ── I/O completion ports ───────────────────────────────────────────────

    /// Slots the IOCP tests use, all inside the fixture's guest pages.
    const IOCP_BYTES_OUT: u64 = 0x9000;
    const IOCP_KEY_OUT: u64 = 0x9008;
    const IOCP_OVL_OUT: u64 = 0x9010;
    /// A guest `OVERLAPPED` (0x20 bytes) and its `FILE_NOTIFY_INFORMATION`
    /// buffer.
    const IOCP_OVERLAPPED: u64 = 0x9100;
    const IOCP_BUFFER: u64 = 0x9200;

    impl Harness {
        fn read_u64_at(&mut self, va: u64) -> u64 {
            read_u64(&mut self.engine, va).expect("read u64")
        }

        fn write_u64_to(&mut self, va: u64, value: u64) {
            write_u64(&mut self.engine, va, value).expect("write u64");
        }

        /// `CreateIoCompletionPort(INVALID_HANDLE_VALUE, 0, 0, …)`.
        fn create_port(&mut self) -> u64 {
            self.set_regs(INVALID_HANDLE_VALUE, 0, 0, 0);
            self.call_ok(handle_create_io_completion_port)
        }

        /// One `GetQueuedCompletionStatus` with the outputs staged.
        fn gqcs(
            &mut self,
            port: u64,
            timeout_ms: u64,
        ) -> std::result::Result<u64, crate::WinApiControlSignal> {
            self.set_regs(port, IOCP_BYTES_OUT, IOCP_KEY_OUT, IOCP_OVL_OUT);
            self.stack_args(&[timeout_ms]);
            self.call(handle_get_queued_completion_status)
        }

        /// Associate `handle` with `port` (the `CreateIoCompletionPort` form the
        /// file watchers use).
        fn associate(&mut self, handle: u64, port: u64, key: u64) {
            self.set_regs(handle, port, key, 1);
            assert_eq!(
                self.call_ok(handle_create_io_completion_port),
                port,
                "association returns the existing port"
            );
        }

        /// A guest directory-watch anchor on a fresh host temp directory,
        /// associated with `port` under `key`.
        fn watch_anchor(&mut self, port: u64, key: u64) -> (u64, std::path::PathBuf) {
            static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let host = std::env::temp_dir().join(format!("wie-iocp-{}-{id}", std::process::id()));
            std::fs::create_dir_all(&host).expect("create watch directory");
            let handle = crate::kernel32::file_io::allocate_open_file(
                &mut self.state,
                "C:\\watch",
                Vec::new(),
                Some(host.clone()),
            )
            .expect("open the watched directory");
            self.state.kernel.sync.file_mut(handle).expect("file").watch = Some(Arc::new(
                DirectoryWatchObject::new("C:\\watch", host.clone()),
            ));
            self.associate(handle, port, key);
            (handle, host)
        }

        /// Issue the overlapped `ReadDirectoryChangesW` on `handle`.
        fn read_directory_changes_overlapped(&mut self, handle: u64, overlapped: u64) -> u64 {
            self.set_regs(handle, IOCP_BUFFER, 4096, 0);
            self.stack_args(&[
                u64::from(crate::sync_obj::FILE_NOTIFY_CHANGE_FILE_NAME),
                0,
                overlapped,
                0,
            ]);
            self.call_ok(crate::kernel32::file_io::handle_read_directory_changes_w)
        }
    }

    #[test]
    fn gqcs_poll_on_an_empty_port_reports_wait_timeout() {
        let mut h = Harness::new();
        let port = h.create_port();
        h.write_u64_to(IOCP_OVL_OUT, 0xAAAA);
        assert_eq!(
            h.gqcs(port, 0).expect("timeout 0 never parks"),
            0,
            "an empty port with dwMilliseconds = 0 fails immediately"
        );
        assert_eq!(h.state.process.last_error, WAIT_TIMEOUT);
        assert_eq!(
            h.read_u64_at(IOCP_OVL_OUT),
            0,
            "*lpOverlapped is NULL so the guest reads the timeout, not a packet"
        );
    }

    #[test]
    fn posted_packet_comes_back_through_gqcs() {
        let mut h = Harness::new();
        let port = h.create_port();
        h.set_regs(port, 9, 0x1234, 0x5678);
        assert_eq!(h.call_ok(handle_post_queued_completion_status), 1);
        assert_eq!(h.gqcs(port, 0).expect("packet is queued"), 1);
        assert_eq!(h.read_u32_at(IOCP_BYTES_OUT), 9);
        assert_eq!(h.read_u64_at(IOCP_KEY_OUT), 0x1234);
        assert_eq!(h.read_u64_at(IOCP_OVL_OUT), 0x5678);
        assert_eq!(h.state.process.last_error, 0);
    }

    /// `Start-Process -Wait` in PowerShell waits for this message.
    #[test]
    fn a_job_tells_its_port_when_its_last_process_ends() {
        let mut h = Harness::new();
        let port = h.create_port();
        h.set_regs(0, 0, 0, 0);
        let job = h
            .call(crate::kernel32::handle_create_job_object_w)
            .expect("job");
        h.write_bytes(DATA_SCRATCH, &0x77_u64.to_le_bytes());
        h.write_bytes(DATA_SCRATCH + 8, &port.to_le_bytes());
        h.set_regs(job, JOB_OBJECT_ASSOCIATE_COMPLETION_PORT, DATA_SCRATCH, 16);
        assert_eq!(h.call_ok(handle_set_information_job_object), 1);
        let (process, object) = h.state.kernel.sync.register_process(0x4321);
        h.set_regs(job, process, 0, 0);
        assert_eq!(
            h.call_ok(crate::kernel32::handle_assign_process_to_job_object),
            1
        );
        object.finish(0);
        object.finish(0);
        for (message, pid) in [(6, 0x4321), (7, 0x4321), (4, 0)] {
            assert_eq!(h.gqcs(port, 0).expect("message"), 1);
            assert_eq!(h.read_u32_at(IOCP_BYTES_OUT), message);
            assert_eq!(h.read_u64_at(IOCP_KEY_OUT), 0x77);
            assert_eq!(h.read_u64_at(IOCP_OVL_OUT), pid);
        }
        assert_eq!(h.gqcs(port, 0).expect("nothing more"), 0);
    }

    #[test]
    fn a_failed_packet_returns_false_with_its_status_and_filled_outputs() {
        let mut h = Harness::new();
        let port = h.create_port();
        h.state
            .kernel
            .sync
            .port(port)
            .expect("port")
            .push(CompletionPacket {
                bytes: 0,
                key: 0x77,
                overlapped: IOCP_OVERLAPPED,
                status: ERROR_OPERATION_ABORTED,
            });
        assert_eq!(h.gqcs(port, 0).expect("failed packet is still a packet"), 0);
        assert_eq!(
            h.state.process.last_error, ERROR_OPERATION_ABORTED,
            "a cancelled operation reports ERROR_OPERATION_ABORTED"
        );
        assert_eq!(
            h.read_u64_at(IOCP_OVL_OUT),
            IOCP_OVERLAPPED,
            "outputs stay filled so the guest knows which operation failed"
        );
        assert_eq!(h.read_u64_at(IOCP_KEY_OUT), 0x77);
    }

    #[test]
    fn an_empty_port_with_a_timeout_parks_instead_of_reporting_timeout_at_once() {
        let mut h = Harness::new();
        let port = h.create_port();
        let tid = h.state.kernel.threads.current_tid();
        let signal = h.gqcs(port, 1000).expect_err("must park, not time out");
        assert!(
            matches!(
                signal,
                crate::WinApiControlSignal::HostPark {
                    reason: crate::HostParkReason::PthreadWait
                }
            ),
            "a timed wait parks the host thread, got {signal:?}"
        );
        assert!(
            h.state.pthread().parks.contains_key(&tid),
            "the park is queued on the port's wake queue so a post wakes it"
        );
        assert_eq!(
            h.state.process.last_error, 0,
            "parking does not decide the call's error"
        );
    }

    #[test]
    fn a_parked_getter_is_woken_by_a_post_from_another_thread() {
        // The runtime blocks a parked handler on the thread's inbox after
        // registering it on the park queue's waiter registry; this is that
        // contract for the completion port's own wake queue.
        let port = Arc::new(IocpPort::default());
        let inbox = crate::wake::ThreadInbox::new();
        port.wake.enter_wait(&inbox);
        let observed = port.wake.observe();

        let poster_port = Arc::clone(&port);
        let poster = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            poster_port.push(CompletionPacket {
                bytes: 1,
                key: 2,
                overlapped: 3,
                status: 0,
            });
        });

        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        let woken = inbox.wait_until(Some(deadline));
        poster.join().expect("poster thread");
        port.wake.exit_wait(&inbox);
        assert!(woken, "the post must wake the parked getter");
        assert_ne!(
            port.wake.observe(),
            observed,
            "the wake sequence moved, so the runtime's park loop exits"
        );
        assert_eq!(port.pop().map(|packet| packet.key), Some(2));
    }

    #[test]
    fn completion_port_association_delivers_an_overlapped_directory_read() {
        let mut h = Harness::new();
        let port = h.create_port();
        let (handle, host) = h.watch_anchor(port, 0xC0FFEE);

        assert_eq!(
            h.read_directory_changes_overlapped(handle, IOCP_OVERLAPPED),
            1,
            "the overlapped form returns TRUE with the read pending"
        );
        assert!(h.state.os_floor().has_pending_dir_read(handle));
        assert_eq!(
            h.read_u64_at(IOCP_OVERLAPPED),
            STATUS_PENDING,
            "OVERLAPPED.Internal is STATUS_PENDING until it completes"
        );

        // The notify thread only queues records and wakes the port; the guest
        // buffer is filled by the getter.
        let object = h
            .state
            .kernel
            .sync
            .file(handle)
            .and_then(|file| file.watch.clone())
            .expect("watch anchor");
        object.push(crate::sync_obj::FileNotifyRecord {
            action: crate::sync_obj::FILE_ACTION_ADDED,
            file_name: "hello.txt".into(),
        });

        assert_eq!(h.gqcs(port, 0).expect("completed read"), 1);
        assert_eq!(
            h.read_u64_at(IOCP_KEY_OUT),
            0xC0FFEE,
            "the packet carries the handle's completion key"
        );
        assert_eq!(h.read_u64_at(IOCP_OVL_OUT), IOCP_OVERLAPPED);
        // "hello.txt" = 9 UTF-16 units = 18 bytes → 12-byte header + 18.
        assert_eq!(h.read_u32_at(IOCP_BYTES_OUT), 30);
        assert_eq!(
            h.read_u64_at(IOCP_OVERLAPPED + OVERLAPPED_INTERNAL_HIGH),
            30,
            "OVERLAPPED.InternalHigh gets the byte count"
        );
        let name = h.read_bytes(IOCP_BUFFER + 12, 18);
        let mut expected = Vec::new();
        for unit in "hello.txt".encode_utf16() {
            expected.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(name, expected, "the record names the changed file");
        assert!(
            !h.state.os_floor().has_pending_dir_read(handle),
            "the completed read is no longer pending"
        );

        // GetOverlappedResult agrees with what the completion wrote.
        h.set_regs(handle, IOCP_OVERLAPPED, IOCP_BYTES_OUT, 0);
        assert_eq!(h.call_ok(handle_get_overlapped_result), 1);
        assert_eq!(h.read_u32_at(IOCP_BYTES_OUT), 30);

        drop(std::fs::remove_dir_all(&host));
    }

    #[test]
    fn cancelio_completes_a_pending_read_with_operation_aborted() {
        let mut h = Harness::new();
        let port = h.create_port();
        let (handle, host) = h.watch_anchor(port, 0x5);
        assert_eq!(
            h.read_directory_changes_overlapped(handle, IOCP_OVERLAPPED),
            1
        );

        h.set_regs(handle, 0, 0, 0);
        assert_eq!(h.call_ok(handle_cancel_io), 1);

        assert_eq!(h.gqcs(port, 0).expect("cancelled read completes"), 0);
        assert_eq!(h.state.process.last_error, ERROR_OPERATION_ABORTED);
        assert_eq!(
            h.read_u64_at(IOCP_OVERLAPPED),
            STATUS_CANCELLED,
            "OVERLAPPED.Internal carries STATUS_CANCELLED"
        );
        assert_eq!(h.read_u32_at(IOCP_BYTES_OUT), 0);

        drop(std::fs::remove_dir_all(&host));
    }

    /// The first `(routine, arguments)` row of the call table a handler laid on
    /// the guest stack.
    fn first_guest_call(h: &mut Harness) -> [u64; 4] {
        let frame = h.engine.read_rsp().expect("rsp");
        [0x48, 0x50, 0x58, 0x60].map(|offset| h.read_u64_at(frame + offset))
    }

    #[test]
    fn a_queued_apc_ends_an_alertable_sleep_and_runs() {
        use crate::kernel32::apc::{handle_queue_user_apc, handle_sleep_ex};
        const ROUTINE: u64 = 0x1_4000_1000;
        let mut h = Harness::new();
        let tid = h.state.current_tid();
        let (thread, object) = h
            .state
            .kernel
            .sync
            .register_thread(tid, wie_cpu::ThreadContext::default());

        h.set_regs(0, 1, 0, 0);
        assert_eq!(h.call_ok(handle_sleep_ex), 0, "nothing queued, no time");
        h.set_regs(u64::from(crate::INFINITE), 1, 0, 0);
        assert!(h.call(handle_sleep_ex).is_err(), "parks until an APC comes");

        h.set_regs(ROUTINE, thread, 0x77, 0);
        assert_eq!(h.call_ok(handle_queue_user_apc), 1);
        h.set_regs(u64::from(crate::INFINITE), 1, 0, 0);
        assert_eq!(h.call_ok(handle_sleep_ex), 0xC0, "WAIT_IO_COMPLETION");
        assert_eq!(first_guest_call(&mut h), [ROUTINE, 0x77, 0, 0]);

        h.set_regs(0, 1, 0, 0);
        assert_eq!(h.call_ok(handle_sleep_ex), 0, "an APC runs once");

        object.finish(0);
        h.set_regs(ROUTINE, thread, 0, 0);
        assert_eq!(h.call_ok(handle_queue_user_apc), 0, "the thread ended");
        h.set_regs(ROUTINE, 0xBAD, 0, 0);
        assert_eq!(h.call_ok(handle_queue_user_apc), 0);
        assert_eq!(h.state.process.last_error, ERROR_INVALID_HANDLE);
    }

    /// VS Code's file watcher: the read reports to a completion routine, and
    /// `hEvent` holds a pointer of its own.
    #[test]
    fn a_directory_read_completes_through_its_routine() {
        use crate::kernel32::apc::handle_sleep_ex;
        const ROUTINE: u64 = 0x1_4000_2000;
        let mut h = Harness::new();
        let port = h.create_port();
        let (handle, host) = h.watch_anchor(port, 0);
        let arm = |h: &mut Harness| {
            h.set_regs(handle, IOCP_BUFFER, 4096, 0);
            h.stack_args(&[
                u64::from(crate::sync_obj::FILE_NOTIFY_CHANGE_FILE_NAME),
                0,
                IOCP_OVERLAPPED,
                ROUTINE,
            ]);
            h.call_ok(crate::kernel32::file_io::handle_read_directory_changes_w)
        };
        assert_eq!(arm(&mut h), 1);
        let object = h
            .state
            .kernel
            .sync
            .file(handle)
            .and_then(|file| file.watch.clone())
            .expect("watch anchor");
        object.push(crate::sync_obj::FileNotifyRecord {
            action: crate::sync_obj::FILE_ACTION_ADDED,
            file_name: "hello.txt".into(),
        });
        h.set_regs(u64::from(crate::INFINITE), 1, 0, 0);
        assert_eq!(h.call_ok(handle_sleep_ex), 0xC0);
        assert_eq!(first_guest_call(&mut h), [ROUTINE, 0, 30, IOCP_OVERLAPPED]);
        assert_eq!(h.gqcs(port, 0).expect("poll"), 0, "no packet as well");

        assert_eq!(arm(&mut h), 1);
        h.set_regs(handle, 0, 0, 0);
        assert_eq!(h.call_ok(handle_cancel_io), 1);
        h.set_regs(0, 1, 0, 0);
        assert_eq!(h.call_ok(handle_sleep_ex), 0xC0);
        assert_eq!(
            first_guest_call(&mut h),
            [
                ROUTINE,
                u64::from(ERROR_OPERATION_ABORTED),
                0,
                IOCP_OVERLAPPED
            ]
        );
        drop(std::fs::remove_dir_all(&host));
    }

    // ── Named pipes: cross-session identity and overlapped I/O ──────────────

    /// A pipe name no other test uses: the namespace is process-wide now (one
    /// machine, one namespace), so two tests sharing a name would attach to
    /// each other's instance instead of their own.
    fn unique_pipe_name(prefix: &str) -> String {
        format!(r"\\.\pipe\wie-test-{prefix}-{}", std::process::id())
    }

    /// `SECURITY_ATTRIBUTES` with `bInheritHandle` set, staged at a scratch VA.
    fn inheritable_attributes(h: &mut Harness) -> u64 {
        let va = 0xB000_u64;
        let mut bytes = vec![0_u8; 24];
        bytes[0..4].copy_from_slice(&24_u32.to_le_bytes());
        bytes[16..20].copy_from_slice(&1_u32.to_le_bytes());
        h.write_bytes(va, &bytes);
        va
    }

    /// The two ends of one named pipe are two sessions here: the parent creates
    /// both ends (as Chromium does) and the child inherits the client end.
    ///
    /// This is the whole Mojo failure in one assertion: the child's handle table
    /// must contain the parent's *value*, resolving to the same pipe.
    #[test]
    fn named_pipe_client_end_reaches_a_child_at_the_parents_handle_value() {
        let name = unique_pipe_name("inherit");
        let mut parent = Harness::new();
        let server = parent.create_server_named(&name, 0);
        let client = parent.open_client_named(&name, 0);
        assert_ne!(server, client);

        // Chromium's shape: the client end is what the child gets, and it is
        // marked inheritable before `CreateProcessW`.
        parent.state.kernel.sync.set_inheritable(client, true);
        let inherited = parent.state.kernel.sync.inherited_handles();
        let values: Vec<u64> = inherited.iter().map(|entry| entry.handle).collect();
        assert_eq!(values, vec![client], "only the marked end travels");

        // The invitation the browser sends first, before the child exists.
        parent.pipe_write(server, b"invitation");

        let mut child = Harness::with_state(test_state());
        crate::port::apply_inherited_spawn(
            &mut child.state,
            &inherited,
            &crate::ipc::SpawnStdio::default(),
        );
        assert!(
            child
                .state
                .kernel
                .sync
                .named_pipe(client)
                .copied()
                .is_some(),
            "the child must know the parent's handle value"
        );

        let count_va = 0xA100;
        assert_eq!(
            child
                .pipe_read(client, 32, count_va)
                .expect("the child's read must not park: the bytes are there"),
            1
        );
        assert_eq!(child.read_u32_at(count_va), 10);
        assert_eq!(child.read_bytes(DATA_SCRATCH, 10), b"invitation");

        // And the answer comes back through the parent's own end.
        child.pipe_write(client, b"reply");
        let parent_count = 0xA110;
        assert_eq!(parent.pipe_read(server, 32, parent_count).expect("read"), 1);
        assert_eq!(parent.read_u32_at(parent_count), 5);
        assert_eq!(parent.read_bytes(DATA_SCRATCH, 5), b"reply");

        // The inherited value is taken: the child's own handles stay clear of
        // it, or closing one of them would cut the inherited pipe.
        let own_name = unique_pipe_name("inherit-own");
        for _ in 0..8 {
            let own = child.create_server_named(&own_name, 0);
            assert_ne!(own, client, "a value in use is not handed out again");
        }
    }

    /// The `bInheritHandles` collection `CreateProcessW` actually runs: the
    /// handle list narrows the set, and a named-pipe end in the list survives.
    ///
    /// A list that does not name the pipe end must drop it, which is the
    /// failure mode that leaves a Mojo child with no channel at all.
    #[test]
    fn the_spawn_handle_list_keeps_the_marked_pipe_end() {
        let name = unique_pipe_name("collect");
        let mut parent = Harness::new();
        let server = parent.create_server_named(&name, 0);
        let client = parent.open_client_named(&name, 0);
        parent.state.kernel.sync.set_inheritable(client, true);

        let listed = parent.collect_inherited(Some(&[client]));
        let values: Vec<u64> = listed.iter().map(|entry| entry.handle).collect();
        assert_eq!(values, vec![client], "the listed end travels");

        // A list naming something else drops it: the documented meaning of the
        // attribute is "only these", not "at least these".
        let unlisted = parent.collect_inherited(Some(&[server]));
        let values: Vec<u64> = unlisted.iter().map(|entry| entry.handle).collect();
        assert!(!values.contains(&client), "an unlisted end must not travel");

        // Without a list, every marked end travels.
        let all = parent.collect_inherited(None);
        let values: Vec<u64> = all.iter().map(|entry| entry.handle).collect();
        assert_eq!(values, vec![client]);
    }

    /// A child that opens the *name* itself reaches the parent's instance: the
    /// namespace is one machine's, not one session's.
    #[test]
    fn named_pipe_name_is_visible_from_another_session() {
        let name = unique_pipe_name("byname");
        let mut parent = Harness::new();
        let server = parent.create_server_named(&name, 0);

        let mut child = Harness::with_state(test_state());
        let client = child.open_client_named(&name, 0);
        assert_ne!(client, INVALID_HANDLE_VALUE, "the name must resolve");

        parent.pipe_write(server, b"through-the-name");
        let count_va = 0xA120;
        assert_eq!(child.pipe_read(client, 32, count_va).expect("read"), 1);
        assert_eq!(
            child.read_u32_at(count_va),
            16,
            "sixteen bytes crossed the session boundary"
        );
        assert_eq!(child.read_bytes(DATA_SCRATCH, 16), b"through-the-name");
    }

    /// An overlapped read on a port-associated end reports `ERROR_IO_PENDING`
    /// and finishes with a packet — never inline, which is what a
    /// `GetQueuedCompletionStatus` IO thread waits for.
    #[test]
    fn overlapped_pipe_read_completes_through_the_completion_port() {
        let name = unique_pipe_name("overlapped");
        let mut h = Harness::new();
        let server = h.create_server_named(&name, 0);
        let client = h.open_client_named(&name, 0);

        // A new port, then the client end associated with it under key 7.
        h.set_regs(0, 0, 0, 1);
        let port = h.call_ok(handle_create_io_completion_port);
        assert!(port >= FIRST_OS_FLOOR_HANDLE);
        h.set_regs(client, port, 7, 1);
        assert_eq!(h.call_ok(handle_create_io_completion_port), port);

        // The overlap block: Internal, InternalHigh, Offset, OffsetHigh, hEvent.
        let overlapped = 0xB100_u64;
        h.write_bytes(overlapped, &[0_u8; 40]);
        let count_va = 0xA200;
        h.set_regs(client, DATA_SCRATCH, 32, count_va);
        h.stack_args(&[overlapped]);
        assert_eq!(
            h.call_ok(crate::kernel32::file_io::handle_read_file),
            0,
            "an overlapped read on a port handle must not complete inline"
        );
        assert_eq!(
            h.state.process.last_error, ERROR_IO_PENDING,
            "it reports ERROR_IO_PENDING"
        );
        assert_eq!(
            read_u64(&mut h.engine, overlapped + OVERLAPPED_INTERNAL).expect("Internal"),
            STATUS_PENDING,
            "OVERLAPPED.Internal says in-flight"
        );

        // Nothing queued yet, so the port has nothing...
        let bytes_out = 0xA210;
        let key_out = 0xA218;
        let ovl_out = 0xA220;
        h.set_regs(port, bytes_out, key_out, ovl_out);
        h.stack_args(&[0]);
        assert_eq!(
            h.call_ok(handle_get_queued_completion_status),
            0,
            "an empty port times out"
        );

        // ...until the peer writes, which is another session's job.
        h.pipe_write(server, b"invitation");
        h.set_regs(port, bytes_out, key_out, ovl_out);
        h.stack_args(&[0]);
        assert_eq!(
            h.call_ok(handle_get_queued_completion_status),
            1,
            "the write completes the armed read"
        );
        assert_eq!(h.read_u32_at(bytes_out), 10);
        assert_eq!(read_u64(&mut h.engine, key_out).expect("key"), 7);
        assert_eq!(
            read_u64(&mut h.engine, ovl_out).expect("overlapped"),
            overlapped
        );
        assert_eq!(h.read_bytes(DATA_SCRATCH, 10), b"invitation");
        assert_eq!(
            read_u64(&mut h.engine, overlapped + OVERLAPPED_INTERNAL_HIGH).expect("InternalHigh"),
            10,
            "the byte count lands in the OVERLAPPED too"
        );
        // A completed operation is no longer in flight.
        assert!(!h.state.os_floor().pending_pipe_reads.contains_key(&client));
    }

    /// The park a blocked call left for the runtime.
    fn queued_park(h: &mut Harness) -> PtPark {
        let tid = h.state.kernel.threads.current_tid();
        crate::pthread::take_park(&mut h.state, tid).expect("a queued park")
    }

    /// A getter parked on its port is woken by the peer's write, not by the end
    /// of its slice, and by the peer hanging up.
    #[test]
    fn a_pipe_write_wakes_the_port_the_peer_read_is_armed_on() {
        let name = unique_pipe_name("wake");
        let mut reader = Harness::new();
        let mut writer = Harness::new();
        let server = writer.create_server_named(&name, 0);
        let client = reader.open_client_named(&name, 0);
        reader.set_regs(0, 0, 0, 1);
        let port = reader.call_ok(handle_create_io_completion_port);
        reader.associate(client, port, 7);

        let overlapped = 0xB100_u64;
        for step in 0..3 {
            reader.write_bytes(overlapped, &[0_u8; 40]);
            reader.set_regs(client, DATA_SCRATCH, 32, 0);
            reader.stack_args(&[overlapped]);
            assert_eq!(
                reader.call_ok(crate::kernel32::file_io::handle_read_file),
                0
            );
            reader.set_regs(port, 0xA210, 0xA218, 0xA220);
            reader.stack_args(&[u64::from(crate::INFINITE)]);
            let _parked = reader
                .call(handle_get_queued_completion_status)
                .expect_err("an empty port parks the getter");
            let park = queued_park(&mut reader);
            assert_eq!(park.queue.observe(), park.observed, "nothing moved yet");

            if step < 2 {
                writer.pipe_write(server, b"piece");
            } else {
                assert!(crate::xproc::close_source(&mut writer.state, server));
            }
            assert_ne!(
                park.queue.observe(),
                park.observed,
                "the peer ends the park"
            );
            reader.set_regs(port, 0xA210, 0xA218, 0xA220);
            reader.stack_args(&[0]);
            let completed = reader.call_ok(handle_get_queued_completion_status);
            assert_eq!(completed, u64::from(step < 2), "step {step}");
        }

        // Re-arming the same port must not grow the list, and an end that is
        // gone wakes nobody.
        let armed = |h: &mut Harness, handle| {
            with_pipe(&h.state, handle, |_, pipe| {
                (
                    pipe.client_waiters.armed.len(),
                    pipe.server_waiters.armed.len(),
                )
            })
            .expect("pipe")
        };
        assert_eq!(armed(&mut reader, client), (1, 0));
    }

    /// The window between a getter's look at its pipes and its park: a write
    /// landing there must not be slept through.
    #[test]
    fn a_getter_samples_its_port_before_it_looks_at_the_pipes() {
        let mut h = Harness::new();
        h.set_regs(0, 0, 0, 1);
        let handle = h.call_ok(handle_create_io_completion_port);
        let port = Arc::clone(h.state.kernel.sync.port(handle).expect("port"));
        let observed = port.wake.observe();
        port.wake.wake();
        let waited = wait_for_packet(&mut h.state, handle, &port, crate::INFINITE, observed);
        assert!(waited.is_err(), "nothing queued: the getter parks");
        let park = queued_park(&mut h);
        assert_ne!(park.queue.observe(), park.observed, "and returns at once");
    }

    /// A read with no completion port is finished by the owning session's
    /// primary thread, which the peer's write has to wake.
    #[test]
    fn a_pipe_write_wakes_the_primary_thread_for_a_port_less_read() {
        let name = unique_pipe_name("event");
        let mut reader = Harness::new();
        let mut writer = Harness::new();
        let server = writer.create_server_named(&name, 0);
        let client = reader.open_client_named(&name, 0);
        reader
            .state
            .kernel
            .sync
            .named_pipe_mut(client)
            .expect("client end")
            .overlapped = true;
        let (event_handle, event) = reader.state.kernel.sync.register_event(true, false);
        let overlapped = 0xB100_u64;
        reader.write_bytes(overlapped, &[0_u8; 40]);
        reader.write_u64_to(overlapped + OVERLAPPED_EVENT, event_handle);
        reader.set_regs(client, DATA_SCRATCH, 32, 0);
        reader.stack_args(&[overlapped]);
        assert_eq!(
            reader.call_ok(crate::kernel32::file_io::handle_read_file),
            0
        );
        assert_eq!(reader.state.process.last_error, ERROR_IO_PENDING);

        let primary = reader.state.lock_message_queue().primary_tid;
        let inbox = reader.state.wake_hub().inbox_for(primary);
        assert!(!inbox.take());
        writer.pipe_write(server, b"one");
        writer.pipe_write(server, b"two");
        assert!(inbox.take(), "one token until the primary has looked");

        assert!(!event.is_signaled());
        poll_threadpool(&mut reader.engine, &mut reader.state);
        assert!(event.is_signaled(), "the woken primary completes the read");
        assert_eq!(reader.read_bytes(DATA_SCRATCH, 6), b"onetwo");
        writer.pipe_write(server, b"three");
        assert!(inbox.take(), "the look re-arms the token");
    }

    /// Synchronous calls block on the end they wait for: a read until the peer
    /// writes, a write until the peer makes room.
    #[test]
    fn blocked_pipe_calls_are_woken_by_the_peer() {
        let name = unique_pipe_name("blocked");
        let mut h = Harness::new();
        let server = h.create_server_named(&name, 0);
        let client = h.open_client_named(&name, 0);

        let _parked = h.pipe_read(server, 4, 0).expect_err("nothing to read");
        let park = queued_park(&mut h);
        assert_eq!(park.queue.observe(), park.observed);
        h.pipe_write(client, &[7_u8; 4096]);
        assert_ne!(park.queue.observe(), park.observed, "the write ends it");

        h.no_stack_args();
        let _parked = h
            .call(|ctx| handle_pipe_write(ctx, client, DATA_SCRATCH, 1, 0, 0))
            .expect_err("the ring is full");
        let park = queued_park(&mut h);
        assert_eq!(park.queue.observe(), park.observed);
        assert_eq!(h.pipe_read(server, 4096, 0).expect("read"), 1);
        assert_ne!(park.queue.observe(), park.observed, "the drain ends it");
    }

    /// The write half: an associated end queues its completion packet and
    /// leaves the bytes where the peer can read them.
    #[test]
    fn overlapped_pipe_write_queues_its_completion_packet() {
        let name = unique_pipe_name("overlapped-write");
        let mut h = Harness::new();
        let server = h.create_server_named(&name, 0);
        let client = h.open_client_named(&name, 0);

        h.set_regs(0, 0, 0, 1);
        let port = h.call_ok(handle_create_io_completion_port);
        h.set_regs(client, port, 9, 1);
        assert_eq!(h.call_ok(handle_create_io_completion_port), port);

        let overlapped = 0xB200_u64;
        h.write_bytes(overlapped, &[0_u8; 40]);
        h.write_bytes(DATA_SCRATCH, b"reply");
        h.set_regs(client, DATA_SCRATCH, 5, 0);
        h.stack_args(&[overlapped]);
        assert_eq!(
            h.call_ok(crate::kernel32::file_io::handle_write_file),
            0,
            "an associated write reports through the port"
        );
        assert_eq!(h.state.process.last_error, ERROR_IO_PENDING);

        let bytes_out = 0xA230;
        let key_out = 0xA238;
        let ovl_out = 0xA240;
        h.set_regs(port, bytes_out, key_out, ovl_out);
        h.stack_args(&[0]);
        assert_eq!(h.call_ok(handle_get_queued_completion_status), 1);
        assert_eq!(h.read_u32_at(bytes_out), 5);
        assert_eq!(read_u64(&mut h.engine, key_out).expect("key"), 9);

        // The peer reads what the write left in the ring.
        let count_va = 0xA250;
        assert_eq!(h.pipe_read(server, 32, count_va).expect("read"), 1);
        assert_eq!(h.read_bytes(DATA_SCRATCH, 5), b"reply");
    }

    /// The low bit of `hEvent` asks for no completion packet: libuv reads that
    /// way and would take the packet for its next request.
    #[test]
    fn a_marked_event_suppresses_the_completion_packet() {
        let name = unique_pipe_name("marked-event");
        let mut h = Harness::new();
        let _server = h.create_server_named(&name, 0);
        let client = h.open_client_named(&name, 0);
        h.set_regs(0, 0, 0, 1);
        let port = h.call_ok(handle_create_io_completion_port);
        h.set_regs(client, port, 9, 1);
        assert_eq!(h.call_ok(handle_create_io_completion_port), port);

        let overlapped = 0xB200_u64;
        let mut bytes = [0_u8; 32];
        bytes[24] = 1;
        h.write_bytes(overlapped, &bytes);
        h.write_bytes(DATA_SCRATCH, b"reply");
        h.set_regs(client, DATA_SCRATCH, 5, 0);
        h.stack_args(&[overlapped]);
        assert_eq!(h.call_ok(crate::kernel32::file_io::handle_write_file), 1);
        let queue = h.state.kernel.sync.port(port).cloned().expect("port");
        assert!(queue.pop().is_none(), "no packet for a marked event");
    }

    /// An overlapped write past the pipe's buffer returns at once and completes
    /// when the peer has made room; blocking would stop the guest's event loop.
    #[test]
    fn an_overlapped_write_past_the_buffer_completes_when_drained() {
        let name = unique_pipe_name("deferred-write");
        let mut h = Harness::new();
        let server = h.create_server_named(&name, 0);
        let client = h.open_client_named(&name, 0);
        if let Some(record) = h.state.kernel.sync.named_pipe_mut(client) {
            record.overlapped = true;
        }
        h.set_regs(0, 0, 0, 1);
        let port = h.call_ok(handle_create_io_completion_port);
        h.set_regs(client, port, 9, 1);
        assert_eq!(h.call_ok(handle_create_io_completion_port), port);
        let queue = h.state.kernel.sync.port(port).cloned().expect("port");

        let capacity =
            with_pipe(&h.state, client, |_, pipe| pipe.to_server.capacity).expect("pipe");
        let fill = u64::try_from(capacity).expect("fits");
        let mut overlapped = 0xB200_u64;
        for _ in 0..2 {
            h.write_bytes(overlapped, &[0_u8; 32]);
            h.set_regs(client, DATA_SCRATCH, fill.min(256), 0);
            h.stack_args(&[overlapped]);
            // Shrink the buffer to one write, so the second does not fit.
            with_pipe(&h.state, client, |_, pipe| {
                pipe.to_server.capacity = 256;
            });
            assert_eq!(h.call_ok(crate::kernel32::file_io::handle_write_file), 0);
            assert_eq!(h.state.process.last_error, ERROR_IO_PENDING);
            overlapped += 0x40;
        }
        assert!(queue.pop().is_some(), "the first write fits");
        assert!(queue.pop().is_none(), "the second waits for room");

        assert_eq!(h.pipe_read(server, 256, 0xA250).expect("read"), 1);
        service_port_reads(&mut h.engine, &mut h.state, port);
        let packet = queue.pop().expect("room was made");
        assert_eq!((packet.overlapped, packet.bytes), (0xB240, 256));
    }

    /// `CreateFileW` with an inheritable `SECURITY_ATTRIBUTES` marks the pipe
    /// end: Chromium hands its channel handle on with the attribute alone.
    #[test]
    fn create_file_with_inheritable_attributes_marks_the_pipe_end() {
        let name = unique_pipe_name("sa");
        let mut h = Harness::new();
        let _server = h.create_server_named(&name, 0);
        let attributes = inheritable_attributes(&mut h);
        let client = h.open_client_named(&name, attributes);
        assert_ne!(client, INVALID_HANDLE_VALUE);
        assert!(
            h.state.kernel.sync.is_inheritable(client),
            "bInheritHandle must reach the inheritance table"
        );
    }

    /// A named-pipe end exported from one session and imported into another:
    /// the cross-process `DuplicateHandle` path, for the kind of handle a Mojo
    /// channel is made of. Two `WinApiState`s are two guest processes here.
    #[test]
    fn a_named_pipe_end_can_be_imported_into_another_session() {
        let name = unique_pipe_name("xproc");
        let mut server_session = Harness::new();
        let server = server_session.create_server_named(&name, 0);
        let ticket = crate::xproc::describe(&mut server_session.state, server)
            .expect("export the server end");

        let mut child_session = Harness::with_state(test_state());
        let imported = crate::xproc::insert(&mut child_session.state, ticket, 0, false)
            .expect("import the server end");
        // Handle values are per-process namespaces; what matters is that the
        // CHILD's table resolves the value it was handed.
        assert!(
            child_session
                .state
                .kernel
                .sync
                .named_pipe(imported)
                .is_some(),
            "the child's handle names the same instance"
        );

        // One end, two handles: closing the parent's copy leaves the child's
        // working. This is the property Chromium's channel depends on after a
        // `DuplicateHandle` + `CloseHandle` of its own copy.
        assert!(
            crate::xproc::close_source(&mut server_session.state, server),
            "the parent's handle closes"
        );
        assert!(
            child_session
                .state
                .kernel
                .sync
                .named_pipe(imported)
                .is_some(),
            "the child's copy survives"
        );
    }

    /// A process that ends without closing its handles still breaks its pipes.
    #[test]
    fn a_process_that_ends_breaks_its_pipes() {
        let name = unique_pipe_name("exit");
        let mut parent = Harness::new();
        let mut child = Harness::with_state(test_state());
        let server = parent.create_server_named(&name, 0);
        let _client = child.open_client_named(&name, 0);
        let state =
            |h: &mut Harness| with_pipe(&h.state, server, |_, pipe| pipe.state).expect("pipe");
        assert_eq!(state(&mut parent), PipeState::Connected);
        close_process_pipes(&mut child.state);
        assert_eq!(state(&mut parent), PipeState::Closing);
    }

    /// Whatever call closes a pipe end, the peer learns of it.
    #[test]
    fn a_closed_handle_breaks_its_pipe() {
        let mut h = Harness::new();
        let server = h.create_server(0);
        let client = h.open_client();
        assert!(crate::handle_table::close(
            Some(&mut h.engine),
            &mut h.state,
            client
        ));
        assert_eq!(h.pipe_read(server, 32, 0xA070).expect("end of file"), 0);
        assert_eq!(h.state.process.last_error, ERROR_BROKEN_PIPE);
    }

    /// A getter that waits on a port when its handle closes returns, as Windows
    /// documents; a later one names no port at all.
    #[test]
    fn closing_a_port_ends_the_wait_on_it() {
        let mut h = Harness::new();
        let port = h.create_port();
        assert!(h.gqcs(port, 0xFFFF_FFFF).is_err(), "nothing queued: parks");
        h.set_regs(port, 0, 0, 0);
        assert_eq!(h.call_ok(crate::kernel32::file_io::handle_close_handle), 1);
        assert_eq!(h.gqcs(port, 0xFFFF_FFFF).expect("abandoned"), 0);
        assert_eq!(h.state.process.last_error, ERROR_ABANDONED_WAIT_0);
        assert_eq!(h.gqcs(port, 0xFFFF_FFFF).expect("no port"), 0);
        assert_eq!(h.state.process.last_error, ERROR_INVALID_HANDLE);
    }

    /// How libuv reads a child's output: a zero-byte read waits for data and
    /// takes none, what the child wrote before it closed is still there, and
    /// only then is the pipe broken.
    #[test]
    fn a_server_drains_what_a_closed_client_wrote_then_sees_a_broken_pipe() {
        let mut h = Harness::new();
        let server = h.create_server(0);
        let client = h.open_client();
        let count_va = 0xA070;

        h.pipe_write(client, b"last words");
        h.set_regs(client, 0, 0, 0);
        assert_eq!(h.call_ok(crate::kernel32::file_io::handle_close_handle), 1);

        assert_eq!(h.pipe_read(server, 0, count_va).expect("zero-byte read"), 1);
        assert_eq!(h.read_u32_at(count_va), 0);
        assert_eq!(h.pipe_read(server, 32, count_va).expect("drain"), 1);
        assert_eq!(h.read_u32_at(count_va), 10);
        assert_eq!(h.read_bytes(DATA_SCRATCH, 10), b"last words");

        assert_eq!(h.pipe_read(server, 0, count_va).expect("end of file"), 0);
        assert_eq!(h.state.process.last_error, ERROR_BROKEN_PIPE);
    }

    /// `DuplicateHandle` on a pipe end: a second handle over the same instance,
    /// and closing the copy leaves the original working.
    #[test]
    fn duplicate_handle_copies_a_pipe_end_without_tearing_it_down() {
        let name = unique_pipe_name("dup");
        let mut h = Harness::new();
        let server = h.create_server_named(&name, 0);
        let client = h.open_client_named(&name, 0);

        let out_va = 0xA300;
        h.write_bytes(out_va, &[0_u8; 8]);
        h.set_regs(u64::MAX - 1, client, u64::MAX - 1, out_va);
        h.stack_args(&[0, 0, 0]);
        assert_eq!(
            h.call_ok(crate::kernel32::file_io::handle_duplicate_handle),
            1,
            "DuplicateHandle on a pipe end must succeed"
        );
        let copy = read_u64(&mut h.engine, out_va).expect("copy");
        assert_ne!(copy, client, "a fresh handle value");
        assert_ne!(copy, INVALID_HANDLE_VALUE);

        // The copy is a real end: bytes written through it reach the server.
        h.pipe_write(copy, b"via-copy");
        let count_va = 0xA310;
        assert_eq!(h.pipe_read(server, 32, count_va).expect("read"), 1);
        assert_eq!(h.read_bytes(DATA_SCRATCH, 8), b"via-copy");

        // Closing the copy does not disconnect the pipe...
        h.set_regs(copy, 0, 0, 0);
        assert_eq!(
            h.call_ok(crate::kernel32::file_io::handle_close_handle),
            1,
            "CloseHandle on the copy"
        );
        // ...and the original still carries bytes.
        h.pipe_write(client, b"still-ok");
        let count_va = 0xA320;
        assert_eq!(h.pipe_read(server, 32, count_va).expect("read"), 1);
        assert_eq!(h.read_bytes(DATA_SCRATCH, 8), b"still-ok");
    }

    /// `DuplicateHandle` on the process token: WIE keeps one token handle, so
    /// the copy is that same handle. Chromium's sandbox duplicates the token it
    /// just created before spawning the target, and a `FALSE` here reaches the
    /// guest as `SBOX_ERROR_CANNOT_CREATE_RESTRICTED_TOKEN` — the GPU process
    /// launch failure `error_code=49`.
    #[test]
    fn duplicate_handle_of_the_process_token_is_the_same_handle() {
        let mut h = Harness::new();
        let out_va = 0xA400;
        h.write_bytes(out_va, &[0_u8; 8]);
        h.set_regs(
            u64::MAX - 1,
            crate::advapi32::FAKE_PROCESS_TOKEN,
            u64::MAX - 1,
            out_va,
        );
        h.stack_args(&[0, 0, 0]);
        assert_eq!(
            h.call_ok(crate::kernel32::file_io::handle_duplicate_handle),
            1,
            "DuplicateHandle on the process token must succeed"
        );
        assert_eq!(
            read_u64(&mut h.engine, out_va).expect("copy"),
            crate::advapi32::FAKE_PROCESS_TOKEN,
            "one token means one handle value"
        );
    }
}
