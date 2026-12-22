//! Kernel waitable objects for MT.2 / MT.3 (threads, events, CS wait queues).
//!
//! Host threads park on [`std::sync::Condvar`] while another guest thread holds
//! the shared CPU engine. Guest data races are still the application's problem;
//! engine metadata is serialized by the runtime process lock.

use foldhash::HashMap;
use foldhash::HashMapExt;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

use wie_cpu::ThreadContext;

use crate::state::handle_newtype;
use crate::wake::{ThreadInbox, WaiterRegistry, Wake, WakeHub};

/// `STILL_ACTIVE` — thread has not terminated (`GetExitCodeThread`).
pub const STILL_ACTIVE: u32 = 259;

/// First guest pid handed to a child spawned by `CreateProcessW/A`.
///
/// The root session's own `GetCurrentProcessId` reports
/// `ROOT_GUEST_PROCESS_ID` (0x1234); children get monotonic ids strictly above
/// it so `OpenProcess` lookups never collide.
pub(crate) const FIRST_CHILD_PID: u32 = 0x1235;

/// Next pid for a spawned child — PROCESS-GLOBAL, not per session.
///
/// A session's `SyncState` only maps *its own* children (`pid_to_handle`), but
/// the pid namespace is the whole run's: a grandchild spawned by a child session
/// must not reuse a pid its grandparent handed out, because the guest carries
/// pids across process boundaries (Chromium's mojo channel names, shared-memory
/// names, `OpenProcess(pid)` against a sibling). One counter for the process
/// keeps every pid in a run distinct.
static NEXT_CHILD_PID: AtomicU32 = AtomicU32::new(FIRST_CHILD_PID);

/// pid → the one object of every process that runs in this emulator.
///
/// `OpenProcess` names any process of the machine, not only the caller's own
/// children: VS Code's file watcher and extension host probe the process that
/// asked for them, which is a sibling, and end themselves when the probe fails.
/// `Weak`, so a pid leaves the namespace with the process and its last handle.
static PROCESSES: Mutex<BTreeMap<u32, Weak<ProcessObject>>> = Mutex::new(BTreeMap::new());

/// The object of the running guest process `pid`, whichever session owns it.
fn running_process(pid: u32) -> Option<Arc<ProcessObject>> {
    PROCESSES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&pid)?
        .upgrade()
}

// ── Directory change notifications (FindFirstChangeNotification* / ReadDirectoryChangesW) ──

/// `FILE_NOTIFY_CHANGE_FILE_NAME` — a file was created/removed/renamed.
pub(crate) const FILE_NOTIFY_CHANGE_FILE_NAME: u32 = 0x0000_0001;
/// `FILE_NOTIFY_CHANGE_DIR_NAME` — a directory was created/removed/renamed.
pub(crate) const FILE_NOTIFY_CHANGE_DIR_NAME: u32 = 0x0000_0002;
/// `FILE_NOTIFY_CHANGE_ATTRIBUTES` — attributes changed.
pub(crate) const FILE_NOTIFY_CHANGE_ATTRIBUTES: u32 = 0x0000_0004;
/// `FILE_NOTIFY_CHANGE_SIZE` — file size changed.
pub(crate) const FILE_NOTIFY_CHANGE_SIZE: u32 = 0x0000_0008;
/// `FILE_NOTIFY_CHANGE_LAST_WRITE` — last write time changed.
pub(crate) const FILE_NOTIFY_CHANGE_LAST_WRITE: u32 = 0x0000_0010;
/// `FILE_NOTIFY_CHANGE_LAST_ACCESS` — last access time changed.
pub(crate) const FILE_NOTIFY_CHANGE_LAST_ACCESS: u32 = 0x0000_0020;

/// `FILE_ACTION_ADDED` — the file was added to the directory.
pub(crate) const FILE_ACTION_ADDED: u32 = 1;
/// `FILE_ACTION_REMOVED` — the file was removed from the directory.
pub(crate) const FILE_ACTION_REMOVED: u32 = 2;
/// `FILE_ACTION_MODIFIED` — the file was modified.
pub(crate) const FILE_ACTION_MODIFIED: u32 = 3;
/// `FILE_ACTION_RENAMED_OLD_NAME` — old name of a renamed file.
pub(crate) const FILE_ACTION_RENAMED_OLD_NAME: u32 = 4;
/// `FILE_ACTION_RENAMED_NEW_NAME` — new name of a renamed file.
pub(crate) const FILE_ACTION_RENAMED_NEW_NAME: u32 = 5;

// A kernel-object handle (thread / event / semaphore) in the [`SyncState`]
// table. Typed so a `KernelHandle` cannot be mixed with file, window, or other
// handle namespaces (ADR-003). Handlers keep raw `u64` registers; lookups
// convert at the table boundary.
handle_newtype! {
    /// A kernel-object handle (thread / event / semaphore).
    KernelHandle
}

/// `WAIT_OBJECT_0` success from `WaitForSingleObject`.
pub const WAIT_OBJECT_0: u32 = 0;
/// `WAIT_TIMEOUT`.
pub const WAIT_TIMEOUT: u32 = 0x0000_0102;
/// `WAIT_FAILED`.
pub const WAIT_FAILED: u32 = 0xffff_ffff;
/// `INFINITE` timeout.
pub const INFINITE: u32 = 0xffff_ffff;

/// First kernel-object handle. Windows handles are multiples of four that fit
/// a signed 32-bit int (`HandleToLong` is lossless, and Chromium-derived code
/// `checked_cast<int>`s them), with the low two bits free for callers' tags
/// (`OVERLAPPED.hEvent | 1`). Above the token (`0x7000_xxxx`) and
/// power-notify (`0x7200_xxxx`) values, below the TEB page.
pub(crate) const FIRST_KERNEL_HANDLE: u64 = 0x0000_0000_7400_0004;
/// Kernel handles step by four (see [`FIRST_KERNEL_HANDLE`]).
const KERNEL_HANDLE_STRIDE: u64 = 4;
/// Exclusive end of the kernel-handle range; the allocator wraps there.
const LAST_KERNEL_HANDLE: u64 = 0x0000_0000_7EF0_0000;

/// Handle table + wait infrastructure owned by [`crate::WinApiState`].
#[derive(Debug, Clone, Default)]
pub struct SyncState {
    /// Next kernel handle value (never zero / `INVALID_HANDLE_VALUE`).
    ///
    /// `pub(crate)`: only the allocators here and the kernel32 handle writers
    /// touch the counter; external crates receive handles as raw `u64`.
    pub(crate) next_handle: KernelHandle,
    /// Live kernel objects keyed by handle.
    pub objects: HashMap<KernelHandle, KernelObject>,
    /// Guest TID → saved CPU context while not running on the shared engine.
    pub thread_cpu: HashMap<u32, ThreadContext>,
    /// Critical-section / SRW wait queues keyed by guest CS VA.
    ///
    /// Detached behind [`SrwWaitersHandle`] because a releasing thread has to
    /// wake a parked peer: reaching the table through `shared_winapi` would put
    /// every release behind the one mutex the read-modify-write no longer needs.
    pub cs_waiters: SrwWaitersHandle,
    /// Threads in `WaitOnAddress`.
    pub address_waiters: AddressWaiters,
    /// The registration of each thread about to park in `WaitOnAddress`, by TID
    /// (same stash rule as [`Self::multi_wait`]).
    pub address_wait: HashMap<u32, Arc<AddressWait>>,
    /// The guest lock each blocked thread (keyed by TID) is waiting for.
    pub(crate) lock_waits: HashMap<u32, LockWait>,
    /// Condition-variable wait queues keyed by guest `CONDITION_VARIABLE*` VA.
    pub cv_waiters: HashMap<u64, Arc<CvWaitQueue>>,
    /// Per-thread pending condition-variable re-entry state (keyed by TID).
    pub cv_pending: HashMap<u32, PendingCvWait>,
    /// Guest-VA allocator for worker stacks (first-fit, coalescing; see
    /// [`crate::kernel32::stack_alloc`]).
    ///
    /// Holds the window's free runs and the image's `SizeOfStackReserve`, which
    /// is what a `CreateThread` that asks for 0 bytes gets.
    pub stacks: crate::kernel32::stack_alloc::StackArena,
    /// Threads waiting to be spawned by the session after `CreateThread`.
    pub pending_spawns: Vec<PendingSpawn>,
    /// Whether [`Self::pending_spawns`] holds any, readable without the state
    /// lock. Set by [`Self::queue_spawn`], cleared by [`Self::take_pending_spawns`].
    pub(crate) spawns_waiting: Arc<AtomicBool>,
    /// `CREATE_SUSPENDED` threads awaiting `ResumeThread` (keyed by handle).
    pub(crate) suspended_spawns: HashMap<u64, PendingSpawn>,
    /// Pending `WaitForMultipleObjects` args, keyed by guest TID of the waiter.
    pub multi_wait: HashMap<u32, MultiWaitRequest>,
    /// Pending `MsgWaitForMultipleObjects(Ex)` args, keyed by guest TID of the
    /// waiter (same stash rule as [`Self::multi_wait`]).
    pub msg_wait: HashMap<u32, MsgWaitRequest>,
    /// Waitable-timer handles → arm generation (see
    /// [`crate::kernel32::waitable_timer`]); the timer body is the handle's event.
    pub waitable_timers: HashMap<u64, Arc<std::sync::atomic::AtomicU64>>,
    /// `ReadDirectoryChangesW` anchors keyed by the guest file handle that
    /// `CreateFileW(FILE_LIST_DIRECTORY)` returned for a directory.
    ///
    /// The anchor object is created at open time but its notify watcher is
    /// started lazily by the first `ReadDirectoryChangesW` on the handle, so
    /// opening a directory never spawns a background thread. `CloseHandle`
    /// removes the entry, which drops the last strong ref and stops the
    /// watcher (the watcher callback holds only a weak ref).
    pub watch_handles: HashMap<u64, Arc<DirectoryWatchObject>>,
    /// Process is dying (`ExitProcess`); workers should stop.
    pub process_dying: bool,
    /// The object other processes know this one by; `None` in a bare state no
    /// session runs.
    own_process: Option<Arc<ProcessObject>>,
    /// The thread running the process exit, and when it claimed it. Every
    /// other thread stops before its next quantum or API call.
    pub(crate) exit_owner: Option<(u32, Instant)>,
    /// Code of an `ExitProcess` called by a worker, for the primary to report.
    pub(crate) exit_code: Option<u32>,
    /// See [`QuantumGate`].
    pub(crate) quantum_gate: Arc<QuantumGate>,
    /// Asks every CPU engine to leave guest code at its next checkpoint. Set
    /// while the process exit waits for the other threads; see
    /// [`wie_cpu::StopSignal`].
    pub(crate) stop_signal: wie_cpu::StopSignal,
    /// Per-module function tables (image_base → sorted Vec of RuntimeFunction).
    /// Used by `RtlLookupFunctionEntry` to find unwind info for a given RIP.
    /// Seeded by the runtime at session init (`parse_pdata`).
    pub function_tables: HashMap<u64, Vec<crate::exception::RuntimeFunction>>,
    /// Tables added at run time by `RtlAddFunctionTable`, keyed by the
    /// `RUNTIME_FUNCTION` array the guest passed so `RtlDeleteFunctionTable`
    /// can find and unregister exactly what that call contributed.
    pub dynamic_function_tables: HashMap<u64, DynamicFunctionTable>,
    /// Guest pid → kernel handle of its `KernelObject::Process` (children
    /// spawned via `CreateProcessW/A`; the parent's own fixed pid is not
    /// registered). `OpenProcess` resolves through this.
    pub process_by_pid: HashMap<u32, u64>,
    /// Per-thread wake inboxes (Painpoint 1): guest TID → parked thread's
    /// channel. Producers (`PostMessage`, `SetTimer`, teardown) send
    /// [`Wake`] tokens; park sites block on their inbox instead of sleeping
    /// through poll quanta. Cloned out as an [`Arc`] so producers never need
    /// the big WinAPI mutex.
    pub wake_hub: crate::wake::WakeHub,
}

/// One thread's wait for a critical section or SRW lock, across the park and
/// re-entry cycles it is made of.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LockWait {
    pub(crate) lock_va: u64,
    pub(crate) since: Instant,
    /// The long-wait warning went out.
    pub(crate) reported: bool,
}

/// One table registered by `RtlAddFunctionTable`.
#[derive(Debug, Clone)]
pub struct DynamicFunctionTable {
    /// Base address the entries' `BeginAddress` fields are relative to — also
    /// the key the table's entries sit under in
    /// [`SyncState::function_tables`].
    pub base_address: u64,
    /// Every `BeginAddress` the table contributed. `RtlDeleteFunctionTable`
    /// takes out these entries and no others, so a table registered over an
    /// image base cannot strip that image's own `.pdata`.
    pub begin_rvas: Vec<u32>,
}

/// Detached args for one `WaitForMultipleObjects` host park.
#[derive(Debug, Clone)]
pub struct MultiWaitRequest {
    /// Kernel handles to wait on.
    pub handles: Vec<u64>,
    /// Wait for all (`true`) or any (`false`).
    pub wait_all: bool,
    /// Timeout in ms (`INFINITE` = forever).
    pub timeout_ms: u32,
}

/// Detached args for one `MsgWaitForMultipleObjects(Ex)` host park.
///
/// The handle list may be empty (`nCount == 0`, a pure message wait) — that is
/// the shape Qt's event dispatcher parks in.
#[derive(Debug, Clone)]
pub struct MsgWaitRequest {
    /// Kernel handles to wait on (possibly empty).
    pub handles: Vec<u64>,
    /// Wait for all handles (`MWMO_WAITALL` / non-Ex `fWaitAll`).
    pub wait_all: bool,
    /// Timeout in ms (`INFINITE` = forever).
    pub timeout_ms: u32,
    /// Requested wake mask (`QS_*`), carried for diagnostics only: WIE treats
    /// any pending input as qualifying (see
    /// [`crate::WinApiState::thread_has_pending_message`]).
    pub wake_mask: u32,
}

impl SyncState {
    /// Bootstrap empty sync state (primary thread is not a kernel object until needed).
    #[must_use]
    pub fn new() -> Self {
        Self {
            next_handle: KernelHandle::from(FIRST_KERNEL_HANDLE),
            objects: HashMap::new(),
            thread_cpu: HashMap::new(),
            cs_waiters: SrwWaitersHandle::default(),
            address_waiters: AddressWaiters::default(),
            address_wait: HashMap::default(),
            lock_waits: HashMap::new(),
            cv_waiters: HashMap::new(),
            cv_pending: HashMap::new(),
            stacks: crate::kernel32::stack_alloc::StackArena::default(),
            pending_spawns: Vec::new(),
            spawns_waiting: Arc::default(),
            suspended_spawns: HashMap::new(),
            multi_wait: HashMap::new(),
            msg_wait: HashMap::new(),
            waitable_timers: HashMap::new(),
            watch_handles: HashMap::new(),
            process_dying: false,
            own_process: None,
            exit_owner: None,
            exit_code: None,
            quantum_gate: Arc::default(),
            stop_signal: wie_cpu::StopSignal::new(),
            function_tables: HashMap::new(),
            dynamic_function_tables: HashMap::new(),
            process_by_pid: HashMap::new(),
            wake_hub: crate::wake::WakeHub::default(),
        }
    }

    fn alloc_handle(&mut self) -> KernelHandle {
        let h = self.next_handle;
        let next = h.as_u64().saturating_add(KERNEL_HANDLE_STRIDE);
        self.next_handle = if next >= LAST_KERNEL_HANDLE {
            KernelHandle::from(FIRST_KERNEL_HANDLE)
        } else {
            KernelHandle::from(next)
        };
        h
    }

    /// Register a new thread object; returns (handle, Arc body).
    pub fn register_thread(&mut self, tid: u32, ctx: ThreadContext) -> (u64, Arc<ThreadObject>) {
        let handle = self.alloc_handle();
        let handle_u64 = handle.as_u64();
        let object = Arc::new(ThreadObject {
            tid,
            handle: handle_u64,
            exit_code: std::sync::atomic::AtomicU32::new(STILL_ACTIVE),
            finished: Mutex::new(false),
            finished_cv: Condvar::new(),
            waiters: WaiterRegistry::default(),
            description: Mutex::new(Vec::new()),
            created_at: Instant::now(),
            exit_filetime: AtomicU64::new(0),
            // A `CreateThread` thread runs on its own: `CREATE_SUSPENDED` for a
            // guest thread is a pending spawn (`suspended_spawns`), released by
            // `ResumeThread` before the worker side ever sees it.
            start_gate: Arc::new(StartGate::running()),
        });
        self.thread_cpu.insert(tid, ctx);
        self.objects
            .insert(handle, KernelObject::Thread(Arc::clone(&object)));
        (handle_u64, object)
    }

    /// Register a Win32 event object.
    pub fn register_event(&mut self, manual_reset: bool, initial: bool) -> (u64, Arc<EventObject>) {
        self.register_event_object(Arc::new(EventObject::new(manual_reset, initial)))
    }

    /// Register an event body this session did not build — a named event the
    /// IPC registry owns, or one a parent inherited into this session.
    ///
    /// The handle is fresh: two sessions share the *object*, never the handle
    /// value, except where inheritance explicitly preserves it
    /// ([`Self::insert_event`]).
    pub fn register_event_object(&mut self, object: Arc<EventObject>) -> (u64, Arc<EventObject>) {
        let handle = self.alloc_handle();
        let handle_u64 = handle.as_u64();
        self.objects
            .insert(handle, KernelObject::Event(Arc::clone(&object)));
        (handle_u64, object)
    }

    /// Insert an event under an explicit handle value (`bInheritHandles`).
    ///
    /// The allocator is bumped past `handle` so a later `CreateEvent` cannot
    /// hand out a value the inherited table already occupies.
    pub fn insert_event(&mut self, handle: u64, object: Arc<EventObject>) {
        self.reserve_handle(handle);
        self.objects.insert(
            KernelHandle::from(handle),
            KernelObject::Event(Arc::clone(&object)),
        );
    }

    /// Keep the allocator ahead of an inherited handle value.
    fn reserve_handle(&mut self, handle: u64) {
        if handle >= self.next_handle.as_u64() {
            // The next multiple of the stride above `handle`.
            let next = (handle | (KERNEL_HANDLE_STRIDE - 1)).saturating_add(1);
            self.next_handle = KernelHandle::from(next);
        }
    }

    /// Insert an inherited process object under the parent's handle value.
    pub fn insert_process(&mut self, handle: u64, object: Arc<ProcessObject>) {
        self.reserve_handle(handle);
        self.process_by_pid.entry(object.pid).or_insert(handle);
        self.objects
            .insert(KernelHandle::from(handle), KernelObject::Process(object));
    }

    /// Register a Win32 semaphore (`CreateSemaphore*`).
    pub fn register_semaphore(
        &mut self,
        initial_count: i32,
        maximum_count: i32,
    ) -> (u64, Arc<SemaphoreObject>) {
        self.register_semaphore_object(Arc::new(SemaphoreObject::new(initial_count, maximum_count)))
    }

    /// Register a semaphore body this session did not build (named / inherited).
    pub fn register_semaphore_object(
        &mut self,
        object: Arc<SemaphoreObject>,
    ) -> (u64, Arc<SemaphoreObject>) {
        let handle = self.alloc_handle();
        let handle_u64 = handle.as_u64();
        self.objects
            .insert(handle, KernelObject::Semaphore(Arc::clone(&object)));
        (handle_u64, object)
    }

    /// Insert a semaphore under an explicit handle value (`bInheritHandles`).
    pub fn insert_semaphore(&mut self, handle: u64, object: Arc<SemaphoreObject>) {
        self.reserve_handle(handle);
        self.objects.insert(
            KernelHandle::from(handle),
            KernelObject::Semaphore(Arc::clone(&object)),
        );
    }

    /// Register a file mapping (`CreateFileMappingW`).
    ///
    /// The mapping keeps the file open; the actual byte copy happens at
    /// `MapViewOfFile` time, after the source handle may have closed.
    pub fn register_file_mapping(
        &mut self,
        guest_path: String,
        file: Option<Arc<std::fs::File>>,
        size: u64,
    ) -> (u64, Arc<FileMappingObject>) {
        let handle = self.alloc_handle();
        let handle_u64 = handle.as_u64();
        let object = Arc::new(FileMappingObject {
            handle: handle_u64,
            guest_path,
            file,
            size,
        });
        self.objects
            .insert(handle, KernelObject::FileMapping(Arc::clone(&object)));
        (handle_u64, object)
    }

    /// Register a directory change notification object
    /// (`FindFirstChangeNotification*`).
    ///
    /// The object is registered in the kernel table and therefore waitable;
    /// the notify watcher itself is started by the caller
    /// ([`crate::kernel32::file_io::watch`]) so a failed `watch()` can clean
    /// up before the handle is returned.
    pub fn register_directory_watch(
        &mut self,
        guest_path: &str,
        host_path: PathBuf,
        mask: u32,
    ) -> (u64, Arc<DirectoryWatchObject>) {
        let handle = self.alloc_handle();
        let handle_u64 = handle.as_u64();
        let object = Arc::new(DirectoryWatchObject::new(guest_path, host_path));
        object.mask.store(mask, Ordering::Release);
        self.objects
            .insert(handle, KernelObject::DirectoryWatch(Arc::clone(&object)));
        (handle_u64, object)
    }

    /// Register a child-process object for guest pid; returns (handle, Arc
    /// body). The object starts with `STILL_ACTIVE`; the child-session
    /// wrapper calls [`ProcessObject::finish`] when the child terminates.
    pub fn register_process(&mut self, pid: u32) -> (u64, Arc<ProcessObject>) {
        self.register_process_with_gate(pid, Arc::new(StartGate::running()))
    }

    /// [`Self::register_process`] for a `CREATE_SUSPENDED` child: the object
    /// shares `gate` with the child's primary-thread object, so
    /// `TerminateProcess` on this handle ends the wait `ResumeThread` would
    /// otherwise release. The gate starts at suspend count 1.
    pub fn register_process_with_gate(
        &mut self,
        pid: u32,
        gate: Arc<StartGate>,
    ) -> (u64, Arc<ProcessObject>) {
        let handle = self.alloc_handle();
        let handle_u64 = handle.as_u64();
        let object = Arc::new(ProcessObject::new(handle_u64, pid, gate));
        self.process_by_pid.insert(pid, handle_u64);
        self.objects
            .insert(handle, KernelObject::Process(Arc::clone(&object)));
        (handle_u64, object)
    }

    /// Insert an EXISTING process object under a fresh handle here.
    ///
    /// The cross-process `DuplicateHandle` case: two sessions name one process
    /// object through two handles, so a `WaitForSingleObject` in either sees
    /// the same termination. Distinct from [`Self::register_process`], which
    /// builds a new object for a pid this session spawned.
    pub fn register_process_object(&mut self, object: Arc<ProcessObject>) -> u64 {
        let handle = self.alloc_handle();
        self.process_by_pid.insert(object.pid, handle.as_u64());
        self.objects.insert(handle, KernelObject::Process(object));
        handle.as_u64()
    }

    /// Insert an EXISTING thread object under a fresh handle here (the
    /// cross-process `DuplicateHandle` case for a thread handle).
    pub fn register_thread_object(&mut self, object: Arc<ThreadObject>) -> u64 {
        let handle = self.alloc_handle();
        self.objects.insert(handle, KernelObject::Thread(object));
        handle.as_u64()
    }

    /// Register a detached thread object with NO guest CPU-context slot.
    ///
    /// Used for a spawned child's primary-thread handle: the child runs in
    /// its OWN session, so the parent-side object is only a closeable /
    /// waitable handle — inserting a `thread_cpu` entry under the real
    /// `PRIMARY_THREAD_ID` would clobber the parent's own primary context.
    /// `tid` is the child's primary tid (`session_primary_tid(child_pid)`), so
    /// `OpenThread(dwThreadId)` from `PROCESS_INFORMATION` resolves here.
    pub fn register_detached_thread(&mut self, tid: u32) -> (u64, Arc<ThreadObject>) {
        self.register_detached_thread_with_gate(tid, Arc::new(StartGate::running()))
    }

    /// [`Self::register_detached_thread`] with the start gate the caller
    /// already holds — the `CREATE_SUSPENDED` child case, where the same gate
    /// is in the child's [`ProcessObject`] too.
    pub fn register_detached_thread_with_gate(
        &mut self,
        tid: u32,
        gate: Arc<StartGate>,
    ) -> (u64, Arc<ThreadObject>) {
        let handle = self.alloc_handle();
        let handle_u64 = handle.as_u64();
        let object = Arc::new(ThreadObject {
            tid,
            handle: handle_u64,
            exit_code: std::sync::atomic::AtomicU32::new(STILL_ACTIVE),
            finished: Mutex::new(false),
            finished_cv: Condvar::new(),
            waiters: WaiterRegistry::default(),
            description: Mutex::new(Vec::new()),
            created_at: Instant::now(),
            exit_filetime: AtomicU64::new(0),
            start_gate: gate,
        });
        self.objects
            .insert(handle, KernelObject::Thread(Arc::clone(&object)));
        (handle_u64, object)
    }

    /// Look up a thread object by guest TID.
    pub fn thread_by_tid(&self, tid: u32) -> Option<Arc<ThreadObject>> {
        self.objects.values().find_map(|object| match object {
            KernelObject::Thread(t) if t.tid == tid => Some(Arc::clone(t)),
            _ => None,
        })
    }

    /// Look up a thread object by handle.
    pub fn thread_by_handle(&self, handle: u64) -> Option<Arc<ThreadObject>> {
        match self.objects.get(&KernelHandle::from(handle))? {
            KernelObject::Thread(t) => Some(Arc::clone(t)),
            KernelObject::Event(_)
            | KernelObject::Semaphore(_)
            | KernelObject::FileMapping(_)
            | KernelObject::DirectoryWatch(_)
            | KernelObject::Process(_) => None,
        }
    }

    /// Look up a child-process object by handle.
    pub fn process_by_handle(&self, handle: u64) -> Option<Arc<ProcessObject>> {
        match self.objects.get(&KernelHandle::from(handle))? {
            KernelObject::Process(p) => Some(Arc::clone(p)),
            KernelObject::Thread(_)
            | KernelObject::Event(_)
            | KernelObject::Semaphore(_)
            | KernelObject::FileMapping(_)
            | KernelObject::DirectoryWatch(_) => None,
        }
    }

    /// Kernel handle registered for guest pid (child processes only).
    pub fn pid_to_handle(&self, pid: u32) -> Option<u64> {
        self.process_by_pid.get(&pid).copied()
    }

    /// Make `process` the object every other process opens this one by, and
    /// the channel a `TerminateProcess` from outside arrives on.
    pub fn attach_own_process(&mut self, process: Arc<ProcessObject>) {
        // The first attach wins; a session only ever has one.
        process
            .session
            .get_or_init(|| (self.wake_hub.clone(), self.stop_signal.clone()));
        let mut processes = PROCESSES.lock().unwrap_or_else(PoisonError::into_inner);
        processes.retain(|_, known| known.strong_count() > 0);
        processes.insert(process.pid, Arc::downgrade(&process));
        self.own_process = Some(process);
    }

    /// The exit code another process gave this one with `TerminateProcess`.
    #[must_use]
    pub fn killed_with(&self) -> Option<u32> {
        self.own_process.as_ref()?.kill_code.get().copied()
    }

    /// Open a SECOND handle to the process `pid` (`OpenProcess`).
    ///
    /// Distinct from [`Self::pid_to_handle`], which names the creator's handle:
    /// Windows gives every opener its own handle to the same process object, so
    /// the opener's `CloseHandle` leaves the creator's handle (and the exit code
    /// it can still read, and the pid) intact. Returning the creator's value
    /// instead made one close destroy the other side's handle.
    pub fn open_process(&mut self, pid: u32) -> Option<u64> {
        let Some(existing) = self.pid_to_handle(pid) else {
            return Some(self.register_process_object(running_process(pid)?));
        };
        let object = match self.objects.get(&KernelHandle::from(existing))? {
            KernelObject::Process(process) => Arc::clone(process),
            KernelObject::Thread(_)
            | KernelObject::Event(_)
            | KernelObject::Semaphore(_)
            | KernelObject::FileMapping(_)
            | KernelObject::DirectoryWatch(_) => return None,
        };
        let handle = self.alloc_handle();
        self.objects.insert(handle, KernelObject::Process(object));
        Some(handle.as_u64())
    }

    /// Next guest pid for a spawned child (monotonic, from the run-wide
    /// counter; wraps past `u32::MAX` to the first child pid again — an
    /// emulator-only simplification).
    ///
    /// Taken from [`NEXT_CHILD_PID`] rather than a per-session counter because a
    /// pid outlives the session that minted it: `OpenProcess`, `GetProcessId`
    /// and the guest's own IPC names compare pids minted by different sessions.
    pub fn alloc_child_pid(&mut self) -> u32 {
        NEXT_CHILD_PID.fetch_add(1, Ordering::Relaxed)
    }

    /// Pids of the children this process can still reach, in pid order.
    ///
    /// `/proc`-style enumeration (`K32EnumProcesses`, and the pid list a guest
    /// uses to find its own helpers) must see the children a parent spawned.
    /// Windows' lifetime rule, which this follows: a process stays enumerable
    /// while any handle to it is open — a reaped child whose exit code the parent
    /// has already read is still in the list — and disappears with its last
    /// handle ([`Self::remove_object`] forgets the pid mapping).
    #[must_use]
    pub fn live_child_pids(&self) -> Vec<u32> {
        let mut pids: Vec<u32> = self
            .process_by_pid
            .iter()
            .filter(|(_, handle)| {
                matches!(
                    self.objects.get(&KernelHandle::from(**handle)),
                    Some(KernelObject::Process(_))
                )
            })
            .map(|(pid, _)| *pid)
            .collect();
        pids.sort_unstable();
        pids
    }

    /// Look up any waitable object.
    pub fn object(&self, handle: u64) -> Option<&KernelObject> {
        self.objects.get(&KernelHandle::from(handle))
    }
    /// CS wait queue for guest VA (created on demand).
    pub fn cs_queue(&mut self, cs_va: u64) -> Arc<CsWaitQueue> {
        self.cs_waiters.queue(cs_va)
    }

    // ── Scheduler verbs (ADR-0006) ─────────────────────────────────────────
    //
    // The session's scheduler and its park loops are the only outside readers
    // of this struct, and they need 15 operations — not 14 fields. Each verb
    // below is one of those operations, so `crate::port::Scheduler` can expose
    // them without handing out `&mut SyncState`. The table lives in
    // `crate::port`'s docs; the implementations live here, next to the state
    // they mutate.

    /// Give the process exit to `tid` unless another thread has it. Returns how
    /// long ago it was claimed.
    pub(crate) fn claim_exit(&mut self, tid: u32) -> Duration {
        let (_, since) = *self.exit_owner.get_or_insert((tid, Instant::now()));
        self.quantum_gate.close();
        since.elapsed()
    }

    /// Whether `tid` must stop because another thread is exiting the process.
    #[must_use]
    pub fn stops_thread(&self, tid: u32) -> bool {
        self.exit_owner.is_some_and(|(owner, _)| owner != tid)
    }

    /// Whether `tid` is the thread exiting the process.
    #[must_use]
    pub(crate) fn exits_process(&self, tid: u32) -> bool {
        self.exit_owner.is_some_and(|(owner, _)| owner == tid)
    }

    /// Record the exit code a worker passed to `ExitProcess`.
    pub fn set_exit_code(&mut self, code: u32) {
        self.exit_code.get_or_insert(code);
        // The primary has to see it before its next quantum.
        self.quantum_gate.close();
    }

    /// The exit code a worker passed to `ExitProcess`, or another process to
    /// `TerminateProcess`, if one did.
    #[must_use]
    pub fn exit_code(&self) -> Option<u32> {
        self.exit_code.or_else(|| self.killed_with())
    }

    /// The gate every guest quantum passes.
    #[must_use]
    pub fn quantum_gate(&self) -> Arc<QuantumGate> {
        Arc::clone(&self.quantum_gate)
    }

    /// The signal the CPU engines poll to leave guest code (the runtime installs
    /// it on every engine; this state owns it so the process-exit path can raise
    /// it without reaching the engines).
    #[must_use]
    pub fn stop_signal(&self) -> wie_cpu::StopSignal {
        self.stop_signal.clone()
    }

    /// Ask every engine to end its current quantum at its next checkpoint.
    ///
    /// The cooperative stop is otherwise only observed at a quantum boundary,
    /// which is up to `instruction_budget` guest instructions away — seconds on
    /// the non-preempting backends. That is too late for the process exit, which
    /// may not run the detach notifications while a peer still executes.
    pub(crate) fn request_guest_stop(&self) {
        self.stop_signal.request();
    }

    /// `ExitProcess` has been requested; workers must stop.
    pub fn mark_process_dying(&mut self) {
        self.process_dying = true;
    }

    /// Wake every blocked waiter: CS wait queues, then every kernel object
    /// that can hold one.
    ///
    /// File mappings hold no waiters; a directory watch is deactivated rather
    /// than signalled; thread objects are finished so a parked
    /// `WaitForSingleObject` returns instead of outliving the teardown. A
    /// process object belongs to another process, which outlives this one: its
    /// waiters are only woken, to notice that they are dying.
    pub fn wake_all_waiters(&mut self) {
        self.cs_waiters.close();
        self.address_waiters.wake_everyone();
        for queue in self.cv_waiters.values() {
            queue.wake_all();
        }
        for object in self.objects.values() {
            match object {
                KernelObject::Event(event) => event.set(),
                KernelObject::Semaphore(semaphore) => semaphore.notify_all(),
                KernelObject::Thread(thread) => {
                    if !thread.is_finished() {
                        thread.finish(1);
                    }
                }
                KernelObject::FileMapping(_) => {}
                KernelObject::DirectoryWatch(watch) => watch.deactivate(),
                KernelObject::Process(process) => {
                    // Nobody is left to resume a child that never started.
                    if process.start_gate.abort(1) {
                        process.finish(1);
                    }
                    process.waiters.wake_all(Wake::Shutdown);
                }
            }
        }
    }

    /// Deliver a shutdown token to every inbox-parked thread.
    pub fn broadcast_shutdown(&self) {
        self.wake_hub.broadcast(crate::wake::Wake::Shutdown);
    }

    /// Get or create the CV wait queue for a guest `CONDITION_VARIABLE*` VA.
    pub fn cv_queue(&mut self, cv_va: u64) -> Arc<CvWaitQueue> {
        self.cv_waiters
            .entry(cv_va)
            .or_insert_with(|| Arc::new(CvWaitQueue::default()))
            .clone()
    }

    /// Record whether a parked CV wait timed out (called by the runtime after
    /// `CvWaitQueue::wait` returns, before re-entering the handler).
    pub fn finish_cv_park(&mut self, tid: u32, woken: bool) {
        if let Some(pending) = self.cv_pending.get_mut(&tid) {
            pending.timed_out = !woken;
        }
    }

    /// Take the pending `WaitForMultipleObjects` request for `tid`.
    pub fn take_multi_wait(&mut self, tid: u32) -> Option<MultiWaitRequest> {
        self.multi_wait.remove(&tid)
    }

    /// Take the `WaitOnAddress` registration `tid` parks on.
    pub fn take_address_wait(&mut self, tid: u32) -> Option<Arc<AddressWait>> {
        self.address_wait.remove(&tid)
    }

    /// Take the pending `MsgWaitForMultipleObjects(Ex)` request for `tid`.
    pub fn take_msg_wait(&mut self, tid: u32) -> Option<MsgWaitRequest> {
        self.msg_wait.remove(&tid)
    }

    /// Signal the event object at `handle`, if that handle is an event.
    ///
    /// Returns whether anything was signalled — `false` for an unknown handle
    /// or a non-event object, which is the "not an event, nothing to do" case
    /// the pump has always treated as a no-op.
    pub fn signal_event(&self, handle: u64) -> bool {
        match self.object(handle) {
            Some(KernelObject::Event(event)) => {
                event.set();
                true
            }
            _ => false,
        }
    }

    /// Drop the kernel object at `handle` without signalling it.
    pub fn remove_object(&mut self, handle: u64) -> bool {
        match self.objects.remove(&KernelHandle::from(handle)) {
            Some(KernelObject::Process(process)) => {
                // The pid leaves the namespace with its LAST handle, not its
                // first: `OpenProcess` hands out an independent handle to the
                // same process, so an opener's `CloseHandle` must not take the
                // creator's handle (or the pid) with it.
                let still_open = self
                    .objects
                    .values()
                    .any(|object| matches!(object, KernelObject::Process(other) if other.pid == process.pid));
                if !still_open {
                    self.process_by_pid.remove(&process.pid);
                }
                true
            }
            Some(_) => true,
            None => false,
        }
    }

    /// Finish the guest thread object whose TID is `tid` (if registered).
    pub fn finish_thread_object(&self, tid: u32, code: u32) {
        for object in self.objects.values() {
            if let KernelObject::Thread(thread) = object
                && thread.tid == tid
            {
                thread.finish(code);
            }
        }
    }

    /// Guest threads that have not finished yet.
    ///
    /// The `CreateThread` cap is about *live* threads, and this is the only
    /// count that means that: the thread-body table
    /// ([`crate::thread::ThreadState`]) is never pruned, so a process that
    /// creates and joins threads in a loop — a Chromium thread pool — would
    /// otherwise trip the cap on the sixty-fifth thread it ever created and
    /// never recover.
    ///
    /// Counted by TID, not by object-table entry: every handle to a thread —
    /// `DuplicateHandle` of the current-thread pseudohandle, `OpenThread` — is
    /// an entry of its own, and Chromium holds several per thread, so a count of
    /// entries ran into the cap with about half that many threads alive.
    #[must_use]
    pub fn live_thread_count(&self) -> usize {
        self.objects
            .values()
            .filter_map(|object| match object {
                KernelObject::Thread(t) if !t.is_finished() => Some(t.tid),
                _ => None,
            })
            .collect::<std::collections::HashSet<u32>>()
            .len()
    }

    /// Take the spawns queued by `CreateThread` since the last call.
    pub fn take_pending_spawns(&mut self) -> Vec<PendingSpawn> {
        self.spawns_waiting.store(false, Ordering::Release);
        std::mem::take(&mut self.pending_spawns)
    }

    /// Queue one `CreateThread` spawn for the session to start.
    pub fn queue_spawn(&mut self, spawn: PendingSpawn) {
        self.pending_spawns.push(spawn);
        self.spawns_waiting.store(true, Ordering::Release);
    }

    /// Whether a spawn is queued, for a session that does not hold the lock.
    #[must_use]
    pub fn spawns_waiting(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.spawns_waiting)
    }

    /// The saved CPU context for `tid`, while it is not running on the engine.
    #[must_use]
    pub fn saved_thread_context(&self, tid: u32) -> Option<ThreadContext> {
        self.thread_cpu.get(&tid).cloned()
    }

    /// Forget the kernel handle of a child process that exited or failed to
    /// spawn.
    pub fn forget_process(&mut self, pid: u32) -> Option<u64> {
        self.process_by_pid.remove(&pid)
    }

    /// Register the unwind tables of one mapped image.
    pub fn install_function_table(
        &mut self,
        image_base: u64,
        entries: Vec<crate::exception::RuntimeFunction>,
    ) {
        self.function_tables.insert(image_base, entries);
    }
}

/// One pending `CreateThread` for the session to spawn as a host OS thread.
#[derive(Debug, Clone)]
pub struct PendingSpawn {
    /// Guest TID.
    pub tid: u32,
    /// Thread handle returned to the creator.
    pub handle: u64,
    /// Start routine guest VA.
    pub start_address: u64,
    /// Parameter in RCX.
    pub parameter: u64,
    /// Guest stack base (mapped) — the low end of the committed stack, i.e.
    /// the thread's `NT_TIB.StackLimit`.
    pub stack_base: u64,
    /// Guest stack size in bytes (committed, guard gap excluded).
    pub stack_size: usize,
    /// The span this stack came from, so whoever finishes the thread can hand
    /// it back to [`crate::kernel32::stack_alloc::StackArena`]. `None` for a
    /// stack the session did not allocate.
    pub stack: Option<crate::kernel32::stack_alloc::StackAllocation>,
}

/// Kernel object stored in the handle table.
#[derive(Debug, Clone)]
pub enum KernelObject {
    /// Guest thread (1:1 host thread after spawn).
    Thread(Arc<ThreadObject>),
    /// Auto/manual-reset event.
    Event(Arc<EventObject>),
    /// Counting semaphore.
    Semaphore(Arc<SemaphoreObject>),
    /// A file mapping (`CreateFileMappingW`) — a snapshot of an open file's
    /// bytes that `MapViewOfFile` copies into guest memory.
    FileMapping(Arc<FileMappingObject>),
    /// A directory change notification (`FindFirstChangeNotification*`).
    ///
    /// Kept at the end of the enum so a concurrently-landed kernel-object
    /// variant (e.g. Process) does not shift variant ordering.
    DirectoryWatch(Arc<DirectoryWatchObject>),
    /// A child process spawned via `CreateProcessW/A` (waitable on exit).
    ///
    /// Registered in the PARENT's handle table; the child's own session is a
    /// separate `RuntimeSession` whose termination notifies this object (see
    /// `wie-runtime`'s `ChildProcessSpawnRequested` pump arm).
    Process(Arc<ProcessObject>),
}

/// The start gate of a thread that has not run guest code yet, and its kernel
/// suspend count once it has.
///
/// `CREATE_SUSPENDED` is a real Windows contract and Chromium's sandbox depends
/// on it: every child is created suspended, set up from the outside
/// (`VirtualAllocEx`/`WriteProcessMemory` into its address space, a job object,
/// a thread token) and only then resumed with `ResumeThread(pi.hThread)` — or
/// killed with `TerminateProcess` when the setup failed. A child that starts on
/// its own cannot be set up that way, and one that was never resumed runs anyway
/// (the orphan GPU processes a failed launch used to leave behind, each still
/// holding a vCPU while it initialized).
///
/// One gate is shared by a suspended child's [`ProcessObject`] and its primary
/// [`ThreadObject`] because either handle ends the wait: `ResumeThread` names the
/// thread, `TerminateProcess` the process. The waiting side is the child's own
/// host thread, which parks here between building its session (image mapped,
/// PEB/TEB, handles in `PROCESS_INFORMATION`) and running its first instruction
/// — see `wie-runtime`'s `session/child_spawn.rs`.
///
/// A thread created running has a gate that is already open, so every count
/// operation on it answers the zero Windows would.
#[derive(Debug)]
pub struct StartGate {
    state: Mutex<StartGateState>,
    cv: Condvar,
}

/// Interior of a [`StartGate`].
#[derive(Debug)]
struct StartGateState {
    /// Kernel suspend count; the gate is open at zero.
    suspend_count: u32,
    /// Set by `TerminateProcess` on a child that had not started: the parked
    /// thread reports this as its exit code and runs nothing.
    abort_code: Option<u32>,
}

impl StartGate {
    /// A gate that is already open — a thread that runs from creation.
    #[must_use]
    pub fn running() -> Self {
        Self::with_count(0)
    }

    /// A gate held at suspend count 1: `CREATE_SUSPENDED`.
    #[must_use]
    pub fn suspended() -> Self {
        Self::with_count(1)
    }

    fn with_count(suspend_count: u32) -> Self {
        Self {
            state: Mutex::new(StartGateState {
                suspend_count,
                abort_code: None,
            }),
            cv: Condvar::new(),
        }
    }

    /// `SuspendThread` — one more suspension; returns the previous count.
    pub fn suspend(&self) -> u32 {
        let mut state = self.lock();
        let previous = state.suspend_count;
        state.suspend_count = previous.saturating_add(1);
        previous
    }

    /// `ResumeThread` — one less suspension; returns the previous count, and the
    /// count reaching zero is what releases a parked start.
    pub fn resume(&self) -> u32 {
        let previous = {
            let mut state = self.lock();
            let previous = state.suspend_count;
            state.suspend_count = previous.saturating_sub(1);
            previous
        };
        if previous <= 1 {
            self.cv.notify_all();
        }
        previous
    }

    /// The process this gate belongs to ended: a thread still waiting here must
    /// never run. A thread that already started is unaffected (its gate is
    /// open). Returns whether the gate was still closed.
    pub fn abort(&self, code: u32) -> bool {
        let closed = {
            let mut state = self.lock();
            let closed = state.suspend_count > 0;
            if closed && state.abort_code.is_none() {
                state.abort_code = Some(code);
            }
            closed
        };
        self.cv.notify_all();
        closed
    }

    /// The current kernel suspend count.
    #[must_use]
    pub fn suspend_count(&self) -> u32 {
        self.lock().suspend_count
    }

    /// Wait until the gate opens. `None` means "run": the count reached zero.
    /// `Some(code)` means the owning process was terminated first, and `code` is
    /// the exit code it must report instead of running.
    ///
    /// Called on the child's own host thread before its first instruction, so a
    /// blocking wait is the whole point; nothing else ever calls it.
    pub fn wait_for_start(&self) -> Option<u32> {
        let mut state = self.lock();
        loop {
            if let Some(code) = state.abort_code {
                return Some(code);
            }
            if state.suspend_count == 0 {
                return None;
            }
            state = match self.cv.wait(state) {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, StartGateState> {
        match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

/// Guest thread waitable + exit state.
#[derive(Debug)]
pub struct ThreadObject {
    /// Guest TID (`GetCurrentThreadId` for that thread).
    pub tid: u32,
    /// Kernel handle value.
    pub handle: u64,
    /// Exit code or [`STILL_ACTIVE`].
    pub exit_code: std::sync::atomic::AtomicU32,
    /// True after `ExitThread` / natural end.
    pub finished: Mutex<bool>,
    /// Notified when the thread finishes.
    pub finished_cv: Condvar,
    /// Inbox-parked joiners (Painpoint 1): `finish` wakes ALL of them.
    pub waiters: WaiterRegistry,
    /// The thread's description (`SetThreadDescription`), as UTF-16 units
    /// without a terminator. Empty until the guest names the thread.
    pub description: Mutex<Vec<u16>>,
    /// Host instant the thread object was created at (`GetThreadTimes`).
    ///
    /// WIE has no per-thread host CPU clock to read (macOS exposes
    /// `CLOCK_THREAD_CPUTIME_ID` only to the calling thread, and the handler
    /// usually answers for a *different* thread), so guest "CPU time" is the
    /// elapsed lifetime — an upper bound that moves monotonically, which is
    /// what a pacing/metrics caller actually depends on. The creation
    /// `FILETIME` is derived from it at query time (`now - elapsed`), so the
    /// creation time and the elapsed time cannot disagree.
    pub created_at: Instant,
    /// Wall-clock `FILETIME` the thread finished at, `0` while it runs
    /// (`GetThreadTimes`' `lpExitTime`).
    pub exit_filetime: AtomicU64,
    /// Start gate and suspend count (see [`StartGate`]).
    ///
    /// Shared with the [`ProcessObject`] of a `CREATE_SUSPENDED` child, so that
    /// `TerminateProcess` on the process can end the wait the thread is in.
    pub start_gate: Arc<StartGate>,
}

impl ThreadObject {
    /// Mark finished with `code` and wake joiners.
    pub fn finish(&self, code: u32) {
        // `GetThreadTimes` reports an exit time only after the thread ended;
        // 0 is "still running", so the first finish wins.
        let _ = self.exit_filetime.compare_exchange(
            0,
            crate::kernel32::clock::system_time_filetime(),
            Ordering::AcqRel,
            Ordering::Relaxed,
        );
        self.exit_code
            .store(code, std::sync::atomic::Ordering::Release);
        if let Ok(mut g) = self.finished.lock() {
            *g = true;
            self.finished_cv.notify_all();
        }
        // Wake inbox-parked joiners (Painpoint 1). Tokens are hints — a
        // joiner that also waits on something else re-checks and re-parks.
        self.waiters.wake_all(Wake::Shutdown);
    }

    /// Whether the thread has terminated.
    pub fn is_finished(&self) -> bool {
        self.finished.lock().map_or(true, |g| *g)
    }

    /// Block until finished or timeout. Returns true if finished.
    pub fn wait_until_finished(&self, timeout_ms: u32) -> bool {
        let Ok(guard) = self.finished.lock() else {
            return true;
        };
        if *guard {
            return true;
        }
        if timeout_ms == 0 {
            return false;
        }
        if timeout_ms == INFINITE {
            let mut g = guard;
            while !*g {
                g = match self.finished_cv.wait(g) {
                    Ok(x) => x,
                    Err(p) => p.into_inner(),
                };
            }
            return true;
        }
        let remain = Duration::from_millis(u64::from(timeout_ms));
        let (next, timeout_result) = match self.finished_cv.wait_timeout(guard, remain) {
            Ok(x) => x,
            Err(p) => {
                let (inner, _) = p.into_inner();
                return *inner;
            }
        };
        if *next {
            return true;
        }
        // One-shot wait; for short timeouts this is enough for micros.
        // Extended waits loop with fixed slices.
        if timeout_result.timed_out() {
            return false;
        }
        true
    }
}

/// Guest child-process object (`CreateProcessW/A`), waitable on termination.
///
/// Mirrors [`ThreadObject`]: the exit code starts at [`STILL_ACTIVE`] and the
/// child-session wrapper stores the real code via [`ProcessObject::finish`].
/// A process handle never resets — once finished it stays signaled.
#[derive(Debug)]
pub struct ProcessObject {
    /// Kernel handle value (in the parent's table).
    pub handle: u64,
    /// Guest-visible process id (`PROCESS_INFORMATION.dwProcessId`,
    /// `OpenProcess`).
    pub pid: u32,
    /// Exit code or [`STILL_ACTIVE`].
    pub exit_code: std::sync::atomic::AtomicU32,
    /// True after the child session terminated.
    pub finished: Mutex<bool>,
    /// Notified when the child terminates.
    pub finished_cv: Condvar,
    /// Inbox-parked waiters (Painpoint 1): `finish` wakes ALL of them.
    pub waiters: WaiterRegistry,
    /// Start gate and suspend count of the child's primary thread (see
    /// [`StartGate`]).
    ///
    /// Shared with that thread's [`ThreadObject`]: a `CREATE_SUSPENDED` child is
    /// held here until `ResumeThread` opens the gate, and `finish` — which is
    /// what `TerminateProcess` on this handle calls — aborts a gate that is
    /// still closed, so the child never runs.
    pub start_gate: Arc<StartGate>,
    /// Exit code of a `TerminateProcess` from outside; the first one counts.
    pub kill_code: OnceLock<u32>,
    /// How to reach the session that runs this process: its parked threads and
    /// its engines. Empty until the session is built.
    pub session: OnceLock<(WakeHub, wie_cpu::StopSignal)>,
}

impl ProcessObject {
    /// An object for the running process `pid`, whose primary thread starts
    /// through `start_gate`.
    #[must_use]
    pub fn new(handle: u64, pid: u32, start_gate: Arc<StartGate>) -> Self {
        Self {
            handle,
            pid,
            exit_code: std::sync::atomic::AtomicU32::new(STILL_ACTIVE),
            finished: Mutex::new(false),
            finished_cv: Condvar::new(),
            waiters: WaiterRegistry::default(),
            start_gate,
            kill_code: OnceLock::new(),
            session: OnceLock::new(),
        }
    }

    /// `TerminateProcess` from another process.
    ///
    /// A running process is asked to stop and becomes signaled once it has, as
    /// on Windows, where the call only starts the termination. One that never
    /// started, or that no session runs, is over at once.
    pub fn terminate(&self, code: u32) {
        let never_started = self.start_gate.abort(code);
        match self.session.get() {
            Some((wake_hub, stop_signal)) if !never_started => {
                if self.kill_code.set(code).is_ok() {
                    tracing::info!(target: "wiegui", pid = self.pid, code, "terminated by another process");
                    stop_signal.request();
                    wake_hub.broadcast(Wake::Shutdown);
                }
            }
            _ => self.finish(code),
        }
    }

    /// Mark finished with `code` and wake waiters.
    ///
    /// A child that had not started yet must not start: the gate carries the
    /// exit code to the parked host thread, which drops its session without
    /// running an instruction. A child that started long ago has an open gate,
    /// which `abort` leaves alone.
    pub fn finish(&self, code: u32) {
        self.start_gate.abort(code);
        self.exit_code
            .store(code, std::sync::atomic::Ordering::Release);
        if let Ok(mut g) = self.finished.lock() {
            *g = true;
            self.finished_cv.notify_all();
        }
        // Wake inbox-parked waiters (Painpoint 1).
        self.waiters.wake_all(Wake::Shutdown);
    }

    /// Whether the child has terminated.
    pub fn is_finished(&self) -> bool {
        self.finished.lock().map_or(true, |g| *g)
    }

    /// Block until finished or timeout. Returns true if finished.
    pub fn wait_until_finished(&self, timeout_ms: u32) -> bool {
        let Ok(guard) = self.finished.lock() else {
            return true;
        };
        if *guard {
            return true;
        }
        if timeout_ms == 0 {
            return false;
        }
        if timeout_ms == INFINITE {
            let mut g = guard;
            while !*g {
                g = match self.finished_cv.wait(g) {
                    Ok(x) => x,
                    Err(p) => p.into_inner(),
                };
            }
            return true;
        }
        let remain = Duration::from_millis(u64::from(timeout_ms));
        let (next, timeout_result) = match self.finished_cv.wait_timeout(guard, remain) {
            Ok(x) => x,
            Err(p) => {
                let (inner, _) = p.into_inner();
                return *inner;
            }
        };
        if *next {
            return true;
        }
        // Spurious wake without finish: report retry so poll-loop callers
        // re-check rather than returning success on nothing.
        let _ = timeout_result;
        false
    }
}

/// Win32 event object.
#[derive(Debug)]
pub struct EventObject {
    /// Kernel handle.
    pub handle: u64,
    /// Manual-reset vs auto-reset.
    pub manual_reset: bool,
    /// Signaled flag.
    pub state: Mutex<EventInner>,
    /// Waiters.
    pub cv: Condvar,
    /// Inbox-parked waiters (Painpoint 1): manual-reset `set` wakes ALL,
    /// auto-reset `set` wakes exactly ONE (Win32 acquire semantics).
    pub waiters: WaiterRegistry,
}

/// Interior of an event (under mutex).
#[derive(Debug)]
pub struct EventInner {
    /// Whether the event is signaled.
    pub signaled: bool,
}

impl EventObject {
    /// A fresh event named object.
    ///
    /// `handle` is left at 0: a *named* event is owned by the process-wide IPC
    /// registry ([`crate::ipc`]) and carries a different handle value in every
    /// session that opens it, so the field is debug context only, not identity.
    #[must_use]
    pub fn new(manual_reset: bool, initial: bool) -> Self {
        Self {
            handle: 0,
            manual_reset,
            state: Mutex::new(EventInner { signaled: initial }),
            cv: Condvar::new(),
            waiters: WaiterRegistry::default(),
        }
    }

    /// Whether the event is currently signaled.
    #[must_use]
    pub fn is_signaled(&self) -> bool {
        self.state.lock().map_or(true, |guard| guard.signaled)
    }

    /// `SetEvent` — signal; wake all (manual) or one (auto).
    pub fn set(&self) {
        if let Ok(mut g) = self.state.lock() {
            g.signaled = true;
            if self.manual_reset {
                self.cv.notify_all();
                // Manual-reset: every waiter may pass — wake all.
                drop(g);
                self.waiters.wake_all(Wake::Shutdown);
            } else {
                self.cv.notify_one();
                // Auto-reset: exactly one acquirer wins the state; one token.
                drop(g);
                self.waiters.wake_one(Wake::Shutdown);
            }
        }
    }

    /// `ResetEvent`.
    pub fn reset(&self) {
        if let Ok(mut g) = self.state.lock() {
            g.signaled = false;
        }
    }

    /// Wait until signaled (auto-reset consumes). Returns false on timeout.
    ///
    /// **A wake is not a signal.** `Condvar` is allowed to return from a timed
    /// wait without either a notification or the deadline expiring (a spurious
    /// wake), and a notification can arrive for a state change that this wait
    /// does not consume. Neither may be reported as `WAIT_OBJECT_0`: the return
    /// value is the guest's only evidence that the object was acquired, so a
    /// falsely-`true` return is a wrong answer the guest acts on (it consumes a
    /// handshake it never received, and the peer's signal is left for someone
    /// else). The timeout branch therefore re-checks `signaled` in a loop until
    /// the **deadline** — not until the next wake — and only consumption or the
    /// deadline can end the wait. `timeout_result.timed_out()` is deliberately
    /// not consulted: a wake that arrives just before the deadline must still be
    /// honoured, or the last signal before a timeout would be lost instead.
    pub fn wait(&self, timeout_ms: u32) -> bool {
        let Ok(mut guard) = self.state.lock() else {
            return true;
        };
        if guard.signaled {
            if !self.manual_reset {
                guard.signaled = false;
            }
            return true;
        }
        if timeout_ms == 0 {
            return false;
        }
        if timeout_ms == INFINITE {
            while !guard.signaled {
                guard = match self.cv.wait(guard) {
                    Ok(x) => x,
                    Err(p) => p.into_inner(),
                };
            }
            if !self.manual_reset {
                guard.signaled = false;
            }
            return true;
        }
        let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
        loop {
            if guard.signaled {
                if !self.manual_reset {
                    guard.signaled = false;
                }
                return true;
            }
            let Some(remain) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            if remain.is_zero() {
                return false;
            }
            guard = match self.cv.wait_timeout(guard, remain) {
                Ok((next, _)) => next,
                Err(p) => p.into_inner().0,
            };
        }
    }
}

/// Win32 counting semaphore.
#[derive(Debug)]
pub struct SemaphoreObject {
    /// Kernel handle.
    pub handle: u64,
    /// Maximum count (`lMaximumCount`).
    pub maximum: i32,
    /// Current count under mutex.
    pub state: Mutex<SemaphoreInner>,
    /// Waiters for count &gt; 0.
    pub cv: Condvar,
    /// Inbox-parked waiters (Painpoint 1): `ReleaseSemaphore(n)` wakes ALL
    /// registered waiters (tokens are hints; losers re-check the count).
    pub waiters: WaiterRegistry,
}

/// Interior of a semaphore (under mutex).
#[derive(Debug)]
pub struct SemaphoreInner {
    /// Current count (`0..=maximum`).
    pub count: i32,
}

impl SemaphoreObject {
    /// A fresh semaphore named object.
    ///
    /// Like [`EventObject::new`], `handle` stays 0 because a named semaphore is
    /// shared through [`crate::ipc`] and has a per-session handle value.
    #[must_use]
    pub fn new(initial_count: i32, maximum_count: i32) -> Self {
        let maximum = maximum_count.max(1);
        Self {
            handle: 0,
            maximum,
            state: Mutex::new(SemaphoreInner {
                count: initial_count.clamp(0, maximum),
            }),
            cv: Condvar::new(),
            waiters: WaiterRegistry::default(),
        }
    }

    /// Non-blocking acquire: true if a unit was taken.
    pub fn try_acquire(&self) -> bool {
        let Ok(mut g) = self.state.lock() else {
            return false;
        };
        if g.count > 0 {
            g.count = g.count.saturating_sub(1);
            true
        } else {
            false
        }
    }

    /// Non-consuming readiness: whether a unit is available right now.
    ///
    /// The threadpool's poll needs to know a wait *would* succeed without taking
    /// the unit, because it produces no guest acquisition until it dispatches.
    #[must_use]
    pub fn is_available(&self) -> bool {
        self.state.lock().is_ok_and(|g| g.count > 0)
    }

    /// Wait until a unit is available (decrements). Returns false on timeout.
    pub fn wait(&self, timeout_ms: u32) -> bool {
        let Ok(mut guard) = self.state.lock() else {
            return true;
        };
        if guard.count > 0 {
            guard.count = guard.count.saturating_sub(1);
            return true;
        }
        if timeout_ms == 0 {
            return false;
        }
        if timeout_ms == INFINITE {
            while guard.count <= 0 {
                guard = match self.cv.wait(guard) {
                    Ok(x) => x,
                    Err(p) => p.into_inner(),
                };
            }
            guard.count = guard.count.saturating_sub(1);
            return true;
        }
        let remain = Duration::from_millis(u64::from(timeout_ms));
        let (next, timeout_result) = match self.cv.wait_timeout(guard, remain) {
            Ok(x) => x,
            Err(p) => {
                let (inner, _) = p.into_inner();
                return inner.count > 0;
            }
        };
        guard = next;
        if guard.count > 0 {
            guard.count = guard.count.saturating_sub(1);
            return true;
        }
        if timeout_result.timed_out() {
            return false;
        }
        // Spurious wake: treat as timeout for short waits (caller may retry).
        false
    }

    /// `ReleaseSemaphore` — add `release_count` units. Returns previous count, or `None` if invalid.
    pub fn release(&self, release_count: i32) -> Option<i32> {
        if release_count <= 0 {
            return None;
        }
        let Ok(mut g) = self.state.lock() else {
            return None;
        };
        let previous_count = g.count;
        let new_count = previous_count.checked_add(release_count)?;
        if new_count > self.maximum {
            return None;
        }
        g.count = new_count;
        // Wake waiters proportional to units released (notify_all is safe).
        if previous_count == 0 {
            self.cv.notify_all();
        } else {
            for _ in 0..release_count.min(16) {
                self.cv.notify_one();
            }
        }
        drop(g);
        // ReleaseSemaphore(n): token to ALL registered waiters — losers
        // re-check the count and re-park (hints-never-data).
        self.waiters.wake_all(Wake::Shutdown);
        Some(previous_count)
    }

    /// Wake all waiters during process teardown (does not change count semantics for dying).
    pub fn notify_all(&self) {
        self.cv.notify_all();
        self.waiters.wake_all(Wake::Shutdown);
    }
}

/// A file-mapping object (`CreateFileMappingW`).
///
/// Carries the mapped file's guest path and size so `MapViewOfFile` can copy
/// its bytes into guest memory. Not waitable (Windows maps never are).
#[derive(Debug)]
pub struct FileMappingObject {
    /// Kernel handle.
    pub handle: u64,
    /// The mapped file's guest path (`C:\...` / `Z:\pick{N}\...`).
    pub guest_path: String,
    /// The host file, when there is one.
    pub file: Option<Arc<std::fs::File>>,
    /// Mapped size in bytes (the file size at creation).
    pub size: u64,
}

/// One queued change notification for a [`DirectoryWatchObject`].
#[derive(Debug, Clone)]
pub struct FileNotifyRecord {
    /// `FILE_ACTION_*` code (ADDED / REMOVED / MODIFIED / RENAMED_*).
    pub action: u32,
    /// File name relative to the watched directory (guest `WCHAR` units,
    /// `\`-separated for subdirectories under recursive watches).
    pub file_name: String,
}

/// Directory change notification object backing `FindFirstChangeNotification*`
/// and `ReadDirectoryChangesW`.
///
/// The notify-crate watcher lives inside the object behind
/// `Arc<Mutex<Option<_>>>` so the object stays `Clone` (the kernel table
/// derives `Clone`). The watcher's callback holds a **weak** reference, so
/// dropping the last strong ref (`FindCloseChangeNotification`, `CloseHandle`
/// of a `ReadDirectoryChangesW` anchor) drops the watcher and stops event
/// delivery without a reference cycle.
///
/// Signaled state: `pending` is non-empty, or the watch was closed
/// (`active == false`). Unlike events, waiting does **not** consume records —
/// `ReadDirectoryChangesW` drains them; `FindNextChangeNotification` resets.
pub struct DirectoryWatchObject {
    /// Kernel handle when registered in the objects table (0 for
    /// `ReadDirectoryChangesW`-only anchors held in [`SyncState::watch_handles`]).
    pub handle: u64,
    /// Guest Windows path of the watched directory (`C:\...`).
    pub guest_path: Arc<str>,
    /// Host path the notify watcher monitors.
    pub host_path: Arc<Path>,
    /// `FILE_NOTIFY_CHANGE_*` filter mask; events not matching are dropped.
    pub mask: AtomicU32,
    /// Pending change records (consumed by `ReadDirectoryChangesW`).
    pub pending: Mutex<Vec<FileNotifyRecord>>,
    /// Waiter notification: a pushed record wakes parked host waits.
    pub cv: Condvar,
    /// Inbox-parked waiters (Painpoint 1): push / deactivate wake ALL.
    pub waiters: WaiterRegistry,
    /// False after close/teardown; wakes waiters so they stop blocking.
    pub active: AtomicBool,
    /// Wake queues of the I/O completion ports a `ReadDirectoryChangesW`
    /// overlapped read is pending on.
    ///
    /// The notify thread has no guest engine, so it cannot fill the guest
    /// buffer itself; it only wakes the port. The blocked
    /// `GetQueuedCompletionStatus` then re-checks its port's pending reads and
    /// completes them with the records `push` queued here.
    pub io_wake: Mutex<Vec<Arc<crate::pthread::WakeQueue>>>,
    /// The notify watcher, started lazily. `pub(crate)` so the watch module
    /// (`kernel32/file_io/watch.rs`) can create it via
    /// [`DirectoryWatchObject::start_watching`].
    pub(crate) watcher: Arc<Mutex<Option<notify::RecommendedWatcher>>>,
}

impl std::fmt::Debug for DirectoryWatchObject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirectoryWatchObject")
            .field("handle", &self.handle)
            .field("guest_path", &self.guest_path)
            .field("host_path", &self.host_path)
            .field("mask", &self.mask.load(Ordering::Relaxed))
            .field("pending_len", &self.pending.lock().map_or(0, |g| g.len()))
            .field("active", &self.active.load(Ordering::Relaxed))
            .finish()
    }
}

impl DirectoryWatchObject {
    /// Build an inactive watch (no watcher started). `mask` starts at 0, so
    /// no events match until a handler stores the real filter.
    #[must_use]
    pub fn new(guest_path: &str, host_path: PathBuf) -> Self {
        Self {
            handle: 0,
            guest_path: Arc::from(guest_path),
            host_path: Arc::from(host_path.as_path()),
            mask: AtomicU32::new(0),
            pending: Mutex::new(Vec::new()),
            cv: Condvar::new(),
            waiters: WaiterRegistry::default(),
            active: AtomicBool::new(true),
            io_wake: Mutex::new(Vec::new()),
            watcher: Arc::new(Mutex::new(None)),
        }
    }

    /// Register a completion port's wake queue as interested in this watch
    /// (idempotent per queue). Called when an overlapped read arms.
    pub fn register_io_wake(&self, queue: &Arc<crate::pthread::WakeQueue>) {
        let mut queues = self.io_wake.lock().unwrap_or_else(|p| p.into_inner());
        if !queues.iter().any(|q| Arc::ptr_eq(q, queue)) {
            queues.push(Arc::clone(queue));
        }
    }

    /// Drop a port's wake queue (its overlapped read completed or was
    /// cancelled). Leaves other ports' queues alone.
    pub fn unregister_io_wake(&self, queue: &Arc<crate::pthread::WakeQueue>) {
        let mut queues = self.io_wake.lock().unwrap_or_else(|p| p.into_inner());
        queues.retain(|q| !Arc::ptr_eq(q, queue));
    }

    /// Wake every `GetQueuedCompletionStatus` parked on a port with a pending
    /// read on this watch. Tokens/sequence bumps are hints only: each woken
    /// waiter re-checks its own port for completable reads.
    fn wake_io(&self) {
        let queues: Vec<Arc<crate::pthread::WakeQueue>> = {
            let guard = self.io_wake.lock().unwrap_or_else(|p| p.into_inner());
            guard.clone()
        };
        for queue in queues {
            queue.wake();
        }
    }

    /// The waitable "signaled" state: a change is pending, or the watch
    /// closed. A poisoned pending mutex counts as signaled (fail open), like
    /// [`EventObject::wait`].
    pub fn is_signaled(&self) -> bool {
        if !self.active.load(Ordering::Acquire) {
            return true;
        }
        self.pending.lock().map_or(true, |guard| !guard.is_empty())
    }

    /// Non-blocking readiness check (does not consume records).
    pub fn try_wait(&self) -> bool {
        self.is_signaled()
    }

    /// Whether change records are queued. A closed watch reports `try_wait`
    /// without having any, and an overlapped read must not answer that with an
    /// empty completion.
    pub fn has_records(&self) -> bool {
        self.pending.lock().is_ok_and(|guard| !guard.is_empty())
    }

    /// Whether the watch is still open.
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    /// Block until a change is pending or the watch closes. Does **not**
    /// consume records. Returns false only on timeout (or a spurious wake
    /// with no pending records, which the poll-loop callers treat as retry).
    pub fn wait(&self, timeout_ms: u32) -> bool {
        let Ok(mut guard) = self.pending.lock() else {
            return true;
        };
        if !guard.is_empty() || !self.active.load(Ordering::Acquire) {
            return true;
        }
        if timeout_ms == 0 {
            return false;
        }
        if timeout_ms == INFINITE {
            while guard.is_empty() && self.active.load(Ordering::Acquire) {
                guard = match self.cv.wait(guard) {
                    Ok(next) => next,
                    Err(poisoned) => poisoned.into_inner(),
                };
            }
            return !guard.is_empty() || !self.active.load(Ordering::Acquire);
        }
        let remain = Duration::from_millis(u64::from(timeout_ms));
        let (next, timeout_result) = match self.cv.wait_timeout(guard, remain) {
            Ok(pair) => pair,
            Err(poisoned) => {
                let (inner, _) = poisoned.into_inner();
                return !inner.is_empty() || !self.active.load(Ordering::Acquire);
            }
        };
        guard = next;
        if !guard.is_empty() || !self.active.load(Ordering::Acquire) {
            return true;
        }
        // Spurious wake without records: report retry so the 50 ms poll-loop
        // callers re-check rather than returning success on nothing.
        let _ = timeout_result;
        false
    }
    /// `FindNextChangeNotification`: clear pending records so the next wait
    /// re-blocks until NEW changes arrive.
    pub fn reset(&self) {
        if let Ok(mut guard) = self.pending.lock() {
            guard.clear();
        }
    }

    /// `FindCloseChangeNotification` / teardown: stop delivering and wake any
    /// parked waiter (a wait on a closed watch returns satisfied).
    pub fn deactivate(&self) {
        self.active.store(false, Ordering::Release);
        self.cv.notify_all();
        self.waiters.wake_all(Wake::Shutdown);
        self.wake_io();
    }

    /// Queue one change record and wake parked waiters.
    pub fn push(&self, record: FileNotifyRecord) {
        if let Ok(mut guard) = self.pending.lock() {
            guard.push(record);
            self.cv.notify_all();
            drop(guard);
            self.waiters.wake_all(Wake::Shutdown);
            self.wake_io();
        }
    }
}

/// Which lock a sleeping `SleepConditionVariable*` released and must
/// re-acquire before returning to the guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CvLockKind {
    /// `RTL_CRITICAL_SECTION*` with its saved recursion count (`>= 1`).
    CriticalSection { cs: u64, recursion: u32 },
    /// `SRWLOCK*` acquired exclusively.
    SrwExclusive { lock: u64 },
    /// `SRWLOCK*` acquired shared (`CONDITION_VARIABLE_LOCKMODE_SHARED`).
    SrwShared { lock: u64 },
}

/// Per-thread state for a `SleepConditionVariableCS/SRW` currently parked or
/// re-acquiring its lock on re-entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingCvWait {
    pub lock: CvLockKind,
    pub timed_out: bool,
}

/// What lets a thread enter guest code without the WinAPI lock, and still lets
/// the thread that exits the process stop all the others.
///
/// The entering thread counts itself, then looks at `closed`; the exiting one
/// closes, then looks at the count. Whichever comes second sees the other, so
/// no thread slips into guest code behind the exit's back.
#[derive(Debug, Default)]
pub struct QuantumGate {
    running: AtomicUsize,
    closed: AtomicBool,
}

impl QuantumGate {
    /// Count the calling thread as inside guest code, until the pass is dropped.
    #[must_use]
    pub fn enter(self: Arc<Self>) -> QuantumPass {
        self.running.fetch_add(1, Ordering::SeqCst);
        QuantumPass(self)
    }

    /// Whether the process is ending: a thread that wants to enter
    /// guest code must ask the shared state, under its lock, whether it may.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Threads inside a guest quantum.
    pub(crate) fn running(&self) -> usize {
        self.running.load(Ordering::SeqCst)
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

/// One thread inside guest code; see [`QuantumGate`].
#[derive(Debug)]
pub struct QuantumPass(Arc<QuantumGate>);

impl QuantumPass {
    /// [`QuantumGate::is_closed`] of the gate this thread passed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.0.is_closed()
    }
}

impl Drop for QuantumPass {
    fn drop(&mut self) {
        self.0.running.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Host wait queue for one guest `CONDITION_VARIABLE*` or `WaitOnAddress` address.
///
/// Lost-wakeup safe: callers register (`enter()`) while still holding the
/// WinAPI lock (atomically with releasing the guest CS/SRW lock), then park
/// (`wait()`) outside the WinAPI lock.
///
/// A wake-up picks its thread when it happens, the longest waiting first. A
/// count of wake-ups that any waiter may take is not enough: a thread that
/// starts to wait afterwards would take one, and the thread it was for sleeps on.
#[derive(Debug, Default)]
pub struct CvWaitQueue {
    waiters: Mutex<CvWaiters>,
}

#[derive(Debug, Default)]
struct CvWaiters {
    next_ticket: u64,
    /// In order of arrival.
    list: Vec<CvWaiter>,
}

#[derive(Debug)]
struct CvWaiter {
    ticket: u64,
    woken: bool,
    /// Only ever used with [`CvWaitQueue::waiters`].
    signal: Arc<Condvar>,
}

impl CvWaitQueue {
    /// Register one waiter before releasing the WinAPI lock. Returns the ticket
    /// to pass into [`Self::wait`].
    #[must_use]
    pub fn enter(&self) -> u64 {
        let mut waiters = self.waiters();
        let ticket = waiters.next_ticket;
        waiters.next_ticket = ticket.wrapping_add(1);
        waiters.list.push(CvWaiter {
            ticket,
            woken: false,
            signal: Arc::new(Condvar::new()),
        });
        ticket
    }

    /// Wake the longest waiting thread (`WakeConditionVariable`).
    pub fn wake_one(&self) {
        let mut waiters = self.waiters();
        if let Some(waiter) = waiters.list.iter_mut().find(|waiter| !waiter.woken) {
            waiter.woken = true;
            waiter.signal.notify_one();
        }
    }

    /// Wake every thread waiting now (`WakeAllConditionVariable`).
    pub fn wake_all(&self) {
        for waiter in &mut self.waiters().list {
            waiter.woken = true;
            waiter.signal.notify_one();
        }
    }

    /// Block outside the WinAPI lock until woken by `Wake[All]ConditionVariable`,
    /// `timeout_ms` elapses, or `poll_dying()` returns `true`; it is asked at
    /// least every `slice`. Ends the registration [`Self::enter`] made.
    ///
    /// Returns `true` if woken by a signal, `false` on timeout or teardown.
    pub fn wait(
        &self,
        ticket: u64,
        timeout_ms: u32,
        slice: Duration,
        poll_dying: impl FnMut() -> bool,
    ) -> bool {
        self.block(ticket, timeout_ms, slice, poll_dying);
        self.leave(ticket)
    }

    /// End a registration; returns whether a wake-up was for it. One that comes
    /// just after the time ran out still counts: no other thread will get it.
    fn leave(&self, ticket: u64) -> bool {
        let mut waiters = self.waiters();
        let place = waiters
            .list
            .iter()
            .position(|waiter| waiter.ticket == ticket);
        place.is_some_and(|place| waiters.list.remove(place).woken)
    }

    /// Whether no thread is registered.
    fn is_idle(&self) -> bool {
        self.waiters().list.is_empty()
    }

    fn block(
        &self,
        ticket: u64,
        timeout_ms: u32,
        slice: Duration,
        mut poll_dying: impl FnMut() -> bool,
    ) {
        let deadline = (timeout_ms != INFINITE)
            .then(|| Instant::now() + Duration::from_millis(u64::from(timeout_ms)));
        // The signal of a waiter nobody has woken yet.
        let sleeping = |waiters: &CvWaiters| {
            waiters
                .list
                .iter()
                .find(|waiter| waiter.ticket == ticket && !waiter.woken)
                .map(|waiter| Arc::clone(&waiter.signal))
        };
        loop {
            // Asked with no lock held: it may lock the WinAPI mutex.
            if sleeping(&self.waiters()).is_none() || poll_dying() {
                return;
            }
            let left = deadline.map_or(slice, |end| {
                end.saturating_duration_since(Instant::now()).min(slice)
            });
            if left.is_zero() {
                return;
            }
            let waiters = self.waiters();
            let Some(signal) = sleeping(&waiters) else {
                return;
            };
            drop(
                signal
                    .wait_timeout(waiters, left)
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
        }
    }

    fn waiters(&self) -> std::sync::MutexGuard<'_, CvWaiters> {
        self.waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Wait queue for one guest lock (critical section or SRW lock).
///
/// A wake-up that finds nobody asleep is kept for the next thread that parks, so
/// a release between a thread's failed attempt and its park is not lost. One is
/// enough: a thread that was woken takes the lock with the waiters mark on, and
/// its own release wakes the next.
#[derive(Debug, Default)]
pub struct CsWaitQueue {
    state: Mutex<LockWake>,
    cv: Condvar,
}

#[derive(Debug, Default)]
struct LockWake {
    /// A release nobody has consumed yet.
    released: bool,
    /// The process is going away: nobody parks here any more.
    closed: bool,
}

impl CsWaitQueue {
    /// Wait for a release, at most `limit`. Returns whether one came (or the
    /// process is going away); the caller retries the lock either way.
    pub fn park(&self, limit: Duration) -> bool {
        let mut state = self.state();
        let deadline = Instant::now() + limit;
        loop {
            if state.closed {
                return true;
            }
            if std::mem::take(&mut state.released) {
                return true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            state = self
                .cv
                .wait_timeout(state, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }

    /// Give the owner a few scheduling slots to release the lock before this
    /// thread sleeps: most guest locks are held for less than a sleep costs.
    pub fn spin(&self) -> bool {
        for _ in 0..14 {
            std::thread::yield_now();
            let mut state = self.state();
            if state.closed || std::mem::take(&mut state.released) {
                return true;
            }
        }
        false
    }

    /// Wake one waiter after a release.
    pub fn notify_one(&self) {
        self.state().released = true;
        self.cv.notify_one();
    }

    /// Wake all waiters for good (process teardown).
    fn close(&self) {
        self.state().closed = true;
        self.cv.notify_all();
    }

    fn state(&self) -> std::sync::MutexGuard<'_, LockWake> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Detached CS/SRW wait queues: guest VA → the queue threads park on.
///
/// Same shape as [`crate::wake::WakeHub`] and for the same reason: a releasing
/// host thread must be able to wake the peer parked on its address *without*
/// taking `shared_winapi`. Handlers that already hold that lock keep using it
/// through [`SyncState::cs_queue`]; the lock-free SRW fast path
/// ([`release_srw_exclusive_fast`], [`release_srw_shared_fast`]) takes this
/// handle instead. Queues are never removed, so a parked waiter's
/// [`Arc`] stays the identity of its address for the whole session.
#[derive(Debug, Clone, Default)]
pub struct SrwWaitersHandle {
    inner: Arc<Mutex<LockQueues>>,
}

#[derive(Debug, Default)]
struct LockQueues {
    by_va: HashMap<u64, Arc<CsWaitQueue>>,
    /// Set at teardown: a queue made after it starts closed.
    closed: bool,
}

impl SrwWaitersHandle {
    /// The queue for guest VA `va`, created on first use.
    pub fn queue(&self, va: u64) -> Arc<CsWaitQueue> {
        let mut queues = self.queues();
        let closed = queues.closed;
        Arc::clone(queues.by_va.entry(va).or_insert_with(|| {
            let queue = CsWaitQueue::default();
            if closed {
                queue.close();
            }
            Arc::new(queue)
        }))
    }

    /// The queue for `va`, if a thread has ever parked on it.
    pub fn get(&self, va: u64) -> Option<Arc<CsWaitQueue>> {
        self.queues().by_va.get(&va).map(Arc::clone)
    }

    /// Wake one waiter parked on `va` — a release that freed the word.
    pub fn notify_one(&self, va: u64) {
        if let Some(queue) = self.get(va) {
            queue.notify_one();
        }
    }

    /// Wake every waiter on every queue, for good (process teardown).
    pub fn close(&self) {
        let mut queues = self.queues();
        queues.closed = true;
        for queue in queues.by_va.values() {
            queue.close();
        }
    }

    /// Lock the table, treating a poisoned mutex as usable: the map is a table
    /// of `Arc`s, never a partially-updated invariant a panic could break.
    fn queues(&self) -> std::sync::MutexGuard<'_, LockQueues> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The threads in `WaitOnAddress`, by the guest address they wait on.
///
/// A waiter registers *before* it compares the value, and a waker looks for
/// waiters *after* the guest stored the new one, so one of the two always sees
/// the other. An address leaves the table with its last waiter: guests wait on
/// stack addresses, and there is no end to those.
#[derive(Debug, Clone, Default)]
pub struct AddressWaiters {
    by_va: Arc<Mutex<HashMap<u64, Arc<CvWaitQueue>>>>,
}

/// One registered `WaitOnAddress`; dropping it takes the thread off the table.
#[derive(Debug)]
pub struct AddressWait {
    waiters: AddressWaiters,
    queue: Arc<CvWaitQueue>,
    va: u64,
    ticket: u64,
}

impl AddressWaiters {
    /// Register the calling thread as a waiter on `va`.
    #[must_use]
    pub fn enter(&self, va: u64) -> AddressWait {
        let mut by_va = self.table();
        let queue = Arc::clone(by_va.entry(va).or_default());
        AddressWait {
            waiters: self.clone(),
            ticket: queue.enter(),
            queue,
            va,
        }
    }

    /// `WakeByAddressSingle` / `WakeByAddressAll`.
    pub fn wake(&self, va: u64, all: bool) {
        let Some(queue) = self.table().get(&va).map(Arc::clone) else {
            return;
        };
        if all {
            queue.wake_all();
        } else {
            queue.wake_one();
        }
    }

    /// Wake every waiter (process teardown).
    pub fn wake_everyone(&self) {
        for queue in self.table().values() {
            queue.wake_all();
        }
    }

    fn table(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Arc<CvWaitQueue>>> {
        self.by_va
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl AddressWait {
    /// Block until a wake-up, for at most `timeout_ms`. Returns `false` when the
    /// time ran out or `stop` said so; it is asked at least every `slice`.
    pub fn wait(&self, timeout_ms: u32, slice: Duration, stop: impl FnMut() -> bool) -> bool {
        self.queue.block(self.ticket, timeout_ms, slice, stop);
        self.queue.leave(self.ticket)
    }
}

impl Drop for AddressWait {
    fn drop(&mut self) {
        let mut by_va = self.waiters.table();
        let _woken = self.queue.leave(self.ticket);
        if self.queue.is_idle() {
            by_va.remove(&self.va);
        }
    }
}

// ── RTL_CRITICAL_SECTION.LockCount ─────────────────────────────────────────
//
// `LockCount` alone says who may own a critical section, and every change of it
// is one atomic step: the guest's stubs take and free an uncontended section
// themselves (`guest_stubs`), at the same time as these handlers run.
// `RecursionCount` and `OwningThread` belong to the thread that holds it.

/// `LockCount` of a free critical section.
pub const CS_FREE: i32 = -1;
/// `LockCount` of a held one nobody waits for.
pub const CS_HELD: i32 = 0;
/// `LockCount` of a held one with a thread parked on it. Its owner comes to the
/// host to release it, like the owner of a [`SRW_WAITERS_BIT`] word.
pub const CS_CONTENDED: i32 = 1;

/// Take the critical section whose `LockCount` is at `lock_count_va`. `false`
/// when it is held, by whomever: recursion is the caller's to check first.
pub(crate) fn cs_try_acquire(
    engine: &mut dyn wie_cpu::CpuEngine,
    lock_count_va: u64,
    attempt: LockAttempt,
) -> anyhow::Result<bool> {
    let (taken, mark) = match attempt {
        LockAttempt::Once => (CS_HELD, false),
        LockAttempt::Park { waited: false } => (CS_HELD, true),
        LockAttempt::Park { waited: true } => (CS_CONTENDED, true),
    };
    let acquired = engine.mem_atomic_i32(lock_count_va, &mut |count| {
        let mut current = count.load(Ordering::Acquire);
        loop {
            let next = if current < CS_HELD {
                taken
            } else if mark && current == CS_HELD {
                CS_CONTENDED
            } else {
                return 0;
            };
            match count.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return i32::from(current < CS_HELD),
                Err(seen) => current = seen,
            }
        }
    })?;
    Ok(acquired != 0)
}

/// Free the critical section whose `LockCount` is at `lock_count_va`; `true`
/// when a thread is parked on it.
pub(crate) fn cs_release(
    engine: &mut dyn wie_cpu::CpuEngine,
    lock_count_va: u64,
) -> anyhow::Result<bool> {
    let before = engine.mem_atomic_i32(lock_count_va, &mut |count| {
        count.swap(CS_FREE, Ordering::AcqRel)
    })?;
    Ok(before > CS_HELD)
}

// ── SRWLOCK words ──────────────────────────────────────────────────────────
//
// A guest `SRWLOCK` is one pointer-sized word. Every read-modify-write of it is
// a compare-and-swap (`CpuEngine::mem_atomic_cas_u64`, see [`srw_rmw`]) so two
// guest threads on two host threads cannot both win the word; only a backend
// that cannot make the access atomic falls back to a plain read/write pair.
//
// The four `*_fast` functions are the detached form: no `shared_winapi`, no
// `HandlerContext` — the runtime calls them around a guest quantum and parks the
// host thread itself on [`SrwWaitersHandle`] when an acquire loses.

/// Low bit of the owner word: set while the lock is held *shared*.
///
/// One word carries both shapes because a guest may take either on the same
/// lock: an exclusive owner is its TID, and a shared hold is
/// `1 | readers << 1`, whose reader count is never zero.
///
/// The exclusive half is only unambiguous because **every guest TID is even**:
/// `0x5678` (primary) and the workers from [`crate::FIRST_WORKER_TID`] on a
/// `+2` stride. That invariant is what this encoding rests on (see
/// [`crate::thread::FIRST_WORKER_TID`]); it used to be violated — workers were
/// handed out from `0x5679`, whose word reads back as "shared, 0x2B3C readers",
/// so worker 1's exclusive hold was indistinguishable from a reader count and a
/// peer shared acquisition incremented it instead of blocking. TIDs are not
/// guest-visible arithmetic, so widening the stride costs nothing and needs no
/// reserved bit or second word in the guest's `SRWLOCK`.
pub const SRW_SHARED_BIT: u64 = 1;

/// High bit of a held owner word: a thread is parked for the lock.
///
/// The guest takes and frees an uncontended lock with its own compare-and-swap
/// (`guest_stubs`: a free word is 0, a hold is the bare TID) and the host never
/// hears of it. This bit is what makes the owner's release come to the host,
/// where the parked thread is woken: the guest's swap expects the bare TID, so
/// it fails on a marked word. A free word never carries it.
pub const SRW_WAITERS_BIT: u64 = 1 << 63;

/// What a thread does when it does not get a lock at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LockAttempt {
    /// It gives up (`TryAcquire*`), and leaves the word as it was.
    Once,
    /// It parks, so a refusal marks the word with [`SRW_WAITERS_BIT`].
    ///
    /// `waited`: it has parked for this lock already. The release that woke it
    /// woke nobody else, so it takes the lock with the mark on, and its own
    /// release wakes the next.
    Park { waited: bool },
}

impl LockAttempt {
    /// The mark a word gets when this attempt takes the lock.
    const fn taken(self) -> u64 {
        match self {
            Self::Park { waited: true } => SRW_WAITERS_BIT,
            Self::Once | Self::Park { waited: false } => 0,
        }
    }

    /// The word to store when `current` refuses this attempt.
    const fn refused(self, current: u64) -> Option<u64> {
        match self {
            Self::Park { .. } if current & SRW_WAITERS_BIT == 0 => Some(current | SRW_WAITERS_BIT),
            Self::Once | Self::Park { .. } => None,
        }
    }
}

/// One guest `SRWLOCK` word, read without an atomic.
fn srw_word(engine: &mut dyn wie_cpu::CpuEngine, lock_va: u64) -> anyhow::Result<u64> {
    crate::guest_memory::read_u64(engine, lock_va)
}

/// One guest `SRWLOCK` word, written without an atomic.
fn set_srw_word(
    engine: &mut dyn wie_cpu::CpuEngine,
    lock_va: u64,
    word: u64,
) -> anyhow::Result<()> {
    crate::guest_memory::write_u64(engine, lock_va, word)
}

/// Read-modify-write the guest `SRWLOCK` word at `lock_va` as one atomic step.
///
/// `decide` sees the current word and answers the word to store (`None`: leave
/// it) and the caller's result. The store is a compare-and-swap through
/// [`wie_cpu::CpuEngine::mem_atomic_cas_u64`]; a lost race re-runs `decide` on
/// the word a peer left, so two guest threads on two host threads can never
/// both win the lock. Only a backend that cannot make the access atomic at all
/// (`Err` from the CAS) falls back to a plain write.
fn srw_rmw<R>(
    engine: &mut dyn wie_cpu::CpuEngine,
    lock_va: u64,
    mut decide: impl FnMut(u64) -> (Option<u64>, R),
) -> anyhow::Result<R> {
    let mut current = srw_word(engine, lock_va)?;
    loop {
        let (next, result) = decide(current);
        let Some(next) = next else {
            return Ok(result);
        };
        match engine.mem_atomic_cas_u64(lock_va, current, next) {
            Ok((true, _)) => return Ok(result),
            Ok((false, seen)) => current = seen,
            Err(_) => {
                set_srw_word(engine, lock_va, next)?;
                return Ok(result);
            }
        }
    }
}

/// What one shared acquisition attempt does to the word it observed.
enum SharedStep {
    /// The caller already holds the lock (its own exclusive hold): no write.
    Held,
    /// A foreign exclusive holder blocks the acquire.
    Blocked,
    /// Take the lock by writing this word.
    Write(u64),
}

/// Classify one observed owner word for a shared acquisition by `owner`.
fn shared_acquire_step(word: u64, owner: u64) -> SharedStep {
    let mark = word & SRW_WAITERS_BIT;
    let current = word & !SRW_WAITERS_BIT;
    if current & SRW_SHARED_BIT == 0 {
        // Free, or an exclusive holder. Only the caller's own exclusive hold
        // counts as acquired.
        if current == 0 {
            return SharedStep::Write(SRW_SHARED_BIT | (1_u64 << 1));
        }
        return if current == owner {
            SharedStep::Held
        } else {
            SharedStep::Blocked
        };
    }
    // One more reader (`readers << 1`), which must not reach the waiters bit.
    match current.checked_add(2) {
        Some(next) if next & SRW_WAITERS_BIT == 0 => SharedStep::Write(next | mark),
        _ => SharedStep::Blocked,
    }
}

/// Take the SRW word at `lock_va` exclusively for `owner`.
///
/// A word already owned by `owner` counts as acquired: `SRWLOCK` exclusion is
/// not recursive, but a guest that re-enters its own exclusive lock would
/// otherwise deadlock, and Windows' own acquire on an owned lock is undefined
/// rather than diagnosable.
pub(crate) fn srw_try_acquire_exclusive(
    engine: &mut dyn wie_cpu::CpuEngine,
    lock_va: u64,
    owner: u64,
    attempt: LockAttempt,
) -> anyhow::Result<bool> {
    // The word stores `owner` verbatim, so an odd owner would be read back as a
    // shared hold by [`srw_try_acquire_shared`] and by the release paths. TIDs
    // are even by construction (see [`crate::thread::FIRST_WORKER_TID`]); this
    // pins the invariant at the one place that would silently corrupt the word.
    debug_assert!(
        owner & SRW_SHARED_BIT == 0,
        "an SRW exclusive owner must be an even guest TID, got {owner:#x}"
    );
    if lock_va == 0 {
        return Ok(true);
    }
    srw_rmw(engine, lock_va, |current| {
        if current == 0 {
            (Some(owner | attempt.taken()), true)
        } else if current & !SRW_WAITERS_BIT == owner {
            (None, true)
        } else {
            (attempt.refused(current), false)
        }
    })
}

/// Take the SRW word at `lock_va` shared for `owner`.
///
/// Any number of readers hold it at once, and an exclusive owner blocks a
/// reader. The caller's own exclusive hold counts as acquired, the same
/// non-recursive tolerance [`srw_try_acquire_exclusive`] gives, so a guest that
/// mixes the two shapes on one lock cannot deadlock against itself.
pub(crate) fn srw_try_acquire_shared(
    engine: &mut dyn wie_cpu::CpuEngine,
    lock_va: u64,
    owner: u64,
    attempt: LockAttempt,
) -> anyhow::Result<bool> {
    if lock_va == 0 {
        return Ok(true);
    }
    // A lost race re-classifies what the word became instead of writing over
    // it (a reader count that dropped to zero, or an exclusive taker that now
    // blocks us).
    srw_rmw(engine, lock_va, |current| {
        match shared_acquire_step(current, owner) {
            SharedStep::Held => (None, true),
            SharedStep::Blocked => (attempt.refused(current), false),
            SharedStep::Write(next) => (Some(next | attempt.taken()), true),
        }
    })
}

/// Release the SRW word at `lock_va` if `owner` holds it.
///
/// `true` when the word went free (the caller then wakes one parked waiter). A
/// release from a thread that does not own the lock is ignored rather than
/// clearing another thread's ownership — Windows calls that undefined, and
/// silently unlocking would corrupt the mutual exclusion instead.
pub(crate) fn srw_release_exclusive(
    engine: &mut dyn wie_cpu::CpuEngine,
    lock_va: u64,
    owner: u64,
) -> anyhow::Result<bool> {
    if lock_va == 0 {
        return Ok(false);
    }
    srw_rmw(engine, lock_va, |current| {
        if current & !SRW_WAITERS_BIT == owner {
            (Some(0), true)
        } else {
            (None, false)
        }
    })
}

/// Drop one shared hold on the SRW word at `lock_va`; the word goes free when
/// the last reader leaves.
///
/// `true` when the word went free — the only answer a caller may turn into a
/// wake. An exclusive hold is not a shared hold: releasing shares from the
/// thread that owns it exclusively is a guest bug, and silently unlocking would
/// break the mutual exclusion. `owner` is therefore accepted for symmetry with
/// the acquire half and never consulted; the reader count alone decides.
pub(crate) fn srw_release_shared(
    engine: &mut dyn wie_cpu::CpuEngine,
    lock_va: u64,
    _owner: u64,
) -> anyhow::Result<bool> {
    if lock_va == 0 {
        return Ok(false);
    }
    // A shared release has always tolerated an unreadable word (it reports
    // "nothing went free" rather than failing the guest call).
    if srw_word(engine, lock_va).is_err() {
        return Ok(false);
    }
    srw_rmw(engine, lock_va, |current| {
        if current & SRW_SHARED_BIT == 0 {
            // An exclusive hold is not a shared hold: releasing shares from the
            // owner clears nothing, so nothing went free and nobody may be
            // woken. Reporting the ownership as a "release" only handed a
            // parked peer a spurious token — it wakes, re-reads the word, finds
            // it still exclusively held, and parks again.
            return (None, false);
        }
        let readers = (current & !SRW_WAITERS_BIT) >> 1;
        // Readers that stay keep the mark: the last one out wakes the waiter.
        let next = if readers <= 1 { 0 } else { current - 2 };
        // Freeing the word is what wakes a waiter; a remaining reader keeps it
        // shared and wakes nobody.
        (Some(next), next == 0)
    })
}

/// Acquire the SRW word at `lock_va` exclusively for guest thread `tid`, without
/// the process lock.
///
/// The runtime's fast path: `Ok(false)` means "another thread holds it" and the
/// caller parks on `waiters` itself. `waiters` is taken for signature symmetry
/// with the releasing halves and is never touched here — the owner word alone
/// decides acquisition. Consulting the queue would make an empty-but-present
/// queue (queues outlive their waiters) look like starvation and wedge the lock.
///
/// A guest-memory fault is returned, never swallowed into `Ok(false)`: the
/// runtime turns `false` into a park, so a fault read as "contended" would leave
/// the guest thread parked on a lock nobody can release and hide the access
/// violation the guest was supposed to take.
pub fn try_acquire_srw_exclusive_fast(
    engine: &mut dyn wie_cpu::CpuEngine,
    tid: u32,
    lock_va: u64,
    _waiters: &SrwWaitersHandle,
) -> anyhow::Result<bool> {
    srw_try_acquire_exclusive(engine, lock_va, u64::from(tid), LockAttempt::Once)
}

/// Acquire the SRW word at `lock_va` shared for guest thread `tid`, without the
/// process lock. See [`try_acquire_srw_exclusive_fast`] for the `waiters`
/// contract and for why a fault must not be reported as contention.
pub fn try_acquire_srw_shared_fast(
    engine: &mut dyn wie_cpu::CpuEngine,
    tid: u32,
    lock_va: u64,
    _waiters: &SrwWaitersHandle,
) -> anyhow::Result<bool> {
    srw_try_acquire_shared(engine, lock_va, u64::from(tid), LockAttempt::Once)
}

/// Release the SRW word at `lock_va` from `tid`, waking one queued waiter.
///
/// Returns whether the word went free. Nothing is woken when `tid` did not own
/// the lock: a non-owner release is ignored (see [`srw_release_exclusive`]) and
/// a wake would only be a spurious token for a parked peer. A fault is returned
/// so it cannot be read as "nothing went free" — the guest takes the access
/// violation instead of leaking a lock the whole process is waiting on.
pub fn release_srw_exclusive_fast(
    engine: &mut dyn wie_cpu::CpuEngine,
    tid: u32,
    lock_va: u64,
    waiters: &SrwWaitersHandle,
) -> anyhow::Result<bool> {
    let freed = srw_release_exclusive(engine, lock_va, u64::from(tid))?;
    if freed {
        waiters.notify_one(lock_va);
    }
    Ok(freed)
}

/// Drop one shared hold from `tid`, waking a waiter when the last reader leaves.
pub fn release_srw_shared_fast(
    engine: &mut dyn wie_cpu::CpuEngine,
    tid: u32,
    lock_va: u64,
    waiters: &SrwWaitersHandle,
) -> anyhow::Result<bool> {
    let freed = srw_release_shared(engine, lock_va, u64::from(tid))?;
    if freed {
        waiters.notify_one(lock_va);
    }
    Ok(freed)
}

/// Detached wait target so the host can park **without** holding process locks.
///
/// Holding `engine`/`winapi` mutexes while waiting deadlocks workers that need
/// those locks to `ExitThread` / `LeaveCriticalSection` / `SetEvent`.
#[derive(Debug, Clone)]
pub enum WaitTarget {
    /// Thread object (join).
    Thread(Arc<ThreadObject>),
    /// Event object.
    Event(Arc<EventObject>),
    /// Semaphore object.
    Semaphore(Arc<SemaphoreObject>),
    /// Directory change notification object.
    DirectoryWatch(Arc<DirectoryWatchObject>),
    /// Child-process object (signaled when the child session terminated).
    Process(Arc<ProcessObject>),
}

impl WaitTarget {
    /// Non-blocking check / consume. True if the wait would succeed immediately.
    pub fn try_wait(&self) -> bool {
        match self {
            Self::Thread(t) => t.is_finished(),
            Self::Event(e) => e.wait(0),
            Self::Semaphore(s) => s.try_acquire(),
            Self::DirectoryWatch(d) => d.try_wait(),
            Self::Process(p) => p.is_finished(),
        }
    }

    /// Non-consuming readiness: whether a wait would succeed right now.
    ///
    /// The threadpool polls its armed waits on every park, so its probe must not
    /// acquire: [`Self::try_wait`] takes the signal (an auto-reset event, a
    /// semaphore unit), and a poll is not an acquisition — a consuming probe
    /// here would steal the wakeup from the guest thread the signal belongs to
    /// and, for a semaphore, drain one unit per poll.
    pub fn is_signaled(&self) -> bool {
        match self {
            Self::Thread(t) => t.is_finished(),
            Self::Event(e) => e.is_signaled(),
            Self::Semaphore(s) => s.is_available(),
            Self::DirectoryWatch(d) => d.try_wait(),
            Self::Process(p) => p.is_finished(),
        }
    }

    /// Take the signal one satisfied wait performs, the acquisition a fired
    /// threadpool wait does on the guest's behalf.
    ///
    /// Only the acquiring object types consume: an auto-reset event is reset and
    /// a semaphore unit is taken, exactly as if a guest thread had won the wait.
    /// A manual-reset event, a thread, a process and a directory watch have
    /// nothing to take — their readiness is not consumed by being observed.
    pub fn consume_signal(&self) {
        match self {
            Self::Event(e) => {
                let _acquired = e.wait(0);
            }
            Self::Semaphore(s) => {
                let _acquired = s.try_acquire();
            }
            Self::Thread(_) | Self::DirectoryWatch(_) | Self::Process(_) => {}
        }
    }

    /// Register an inbox-parked waiter on this object (wait-enter).
    ///
    /// Call BEFORE the first readiness check: a signal landing between the
    /// check and a later park then always delivers a token (no lost wakeup).
    pub fn enter_wait(&self, inbox: &ThreadInbox) {
        match self {
            Self::Thread(t) => t.waiters.enter(inbox),
            Self::Event(e) => e.waiters.enter(inbox),
            Self::Semaphore(s) => s.waiters.enter(inbox),
            Self::DirectoryWatch(d) => d.waiters.enter(inbox),
            Self::Process(p) => p.waiters.enter(inbox),
        }
    }

    /// Unregister a parked waiter on this object (wait-exit).
    pub fn exit_wait(&self, inbox: &ThreadInbox) {
        match self {
            Self::Thread(t) => t.waiters.exit(inbox),
            Self::Event(e) => e.waiters.exit(inbox),
            Self::Semaphore(s) => s.waiters.exit(inbox),
            Self::DirectoryWatch(d) => d.waiters.exit(inbox),
            Self::Process(p) => p.waiters.exit(inbox),
        }
    }

    /// Block until signaled / finished. Returns `WAIT_*` codes.
    pub fn wait(&self, timeout_ms: u32) -> u32 {
        match self {
            Self::Thread(t) => {
                if t.wait_until_finished(timeout_ms) {
                    WAIT_OBJECT_0
                } else {
                    WAIT_TIMEOUT
                }
            }
            Self::Event(e) => {
                if e.wait(timeout_ms) {
                    WAIT_OBJECT_0
                } else {
                    WAIT_TIMEOUT
                }
            }
            Self::Semaphore(s) => {
                if s.wait(timeout_ms) {
                    WAIT_OBJECT_0
                } else {
                    WAIT_TIMEOUT
                }
            }
            Self::DirectoryWatch(d) => {
                if d.wait(timeout_ms) {
                    WAIT_OBJECT_0
                } else {
                    WAIT_TIMEOUT
                }
            }
            Self::Process(p) => {
                if p.wait_until_finished(timeout_ms) {
                    WAIT_OBJECT_0
                } else {
                    WAIT_TIMEOUT
                }
            }
        }
    }
}

/// Maximum handles for `WaitForMultipleObjects` (Windows `MAXIMUM_WAIT_OBJECTS`).
pub const MAXIMUM_WAIT_OBJECTS: usize = 64;

/// Wait on multiple detached targets (any or all). Parks event-driven on the
/// waiter registries: every target's signal delivers a token that wakes the
/// recheck loop, so there are no fixed poll slices. The process lock is never
/// held while sleeping.
///
/// Returns `WAIT_OBJECT_0 + index` for wait-any, `WAIT_OBJECT_0` for wait-all,
/// or `WAIT_TIMEOUT` / `WAIT_FAILED`.
pub fn wait_multiple(targets: &[WaitTarget], wait_all: bool, timeout_ms: u32) -> u32 {
    if targets.is_empty() || targets.len() > MAXIMUM_WAIT_OBJECTS {
        return WAIT_FAILED;
    }

    if let Some(code) = multi_try_once(targets, wait_all) {
        return code;
    }
    if timeout_ms == 0 {
        return WAIT_TIMEOUT;
    }

    let infinite = timeout_ms == INFINITE;
    let deadline = (!infinite).then(|| {
        std::time::Instant::now()
            .checked_add(Duration::from_millis(u64::from(timeout_ms)))
            .unwrap_or_else(std::time::Instant::now)
    });

    // Register BEFORE the first re-check (enter → check → park ordering): a
    // signal landing after registration always delivers a token, and a signal
    // landing before it is covered by the check itself.
    let inbox = crate::wake::ThreadInbox::new();
    for target in targets {
        target.enter_wait(&inbox);
    }
    let result = loop {
        if let Some(code) = multi_try_once(targets, wait_all) {
            break code;
        }
        match deadline {
            Some(dl) if std::time::Instant::now() >= dl => break WAIT_TIMEOUT,
            _ => {}
        }
        // Bounded tick: tokens wake early; the cap only bounds shutdown
        // latency (this function has no dying-observation hook of its own —
        // callers driving INFINITE waits layer that outside).
        inbox.wait_bounded(deadline, Duration::from_millis(50));
    };
    for target in targets {
        target.exit_wait(&inbox);
    }
    result
}

/// One non-blocking multi-wait attempt. `Some` if satisfied.
pub fn wait_multiple_step(targets: &[WaitTarget], wait_all: bool) -> Option<u32> {
    multi_try_once(targets, wait_all)
}

/// One non-blocking multi-wait attempt (internal). `Some` if satisfied.
fn multi_try_once(targets: &[WaitTarget], wait_all: bool) -> Option<u32> {
    if wait_all {
        // Threads: readiness is non-destructive. Events/semaphores consume on
        // acquire — only acquire after every thread is finished; if a later
        // acquire fails, earlier units stay taken (emulator limitation).
        for t in targets {
            if let WaitTarget::Thread(th) = t
                && !th.is_finished()
            {
                return None;
            }
        }
        for t in targets {
            if !t.try_wait() {
                return None;
            }
        }
        Some(WAIT_OBJECT_0)
    } else {
        for (i, t) in targets.iter().enumerate() {
            if t.try_wait() {
                return Some(WAIT_OBJECT_0.saturating_add(u32::try_from(i).unwrap_or(0)));
            }
        }
        None
    }
}

impl SyncState {
    /// Clone a waitable handle into a [`WaitTarget`] (or `None` if invalid).
    pub fn wait_target(&self, handle: u64) -> Option<WaitTarget> {
        match self.objects.get(&KernelHandle::from(handle))? {
            KernelObject::Thread(t) => Some(WaitTarget::Thread(Arc::clone(t))),
            KernelObject::Event(e) => Some(WaitTarget::Event(Arc::clone(e))),
            KernelObject::Semaphore(s) => Some(WaitTarget::Semaphore(Arc::clone(s))),
            // File mappings are not waitable.
            KernelObject::FileMapping(_) => None,
            KernelObject::DirectoryWatch(d) => Some(WaitTarget::DirectoryWatch(Arc::clone(d))),
            KernelObject::Process(p) => Some(WaitTarget::Process(Arc::clone(p))),
        }
    }

    /// Build wait targets for a handle list; `None` if any handle is invalid.
    pub fn wait_targets(&self, handles: &[u64]) -> Option<Vec<WaitTarget>> {
        let mut targets = Vec::with_capacity(handles.len());
        for &h in handles {
            targets.push(self.wait_target(h)?);
        }
        Some(targets)
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod wait_registry_tests {
    use super::*;
    use crate::wake::ThreadInbox;
    use std::time::{Duration, Instant};

    /// A **notification that is not a signal** must not satisfy a wait.
    ///
    /// `Condvar` may return from a timed wait with neither the predicate set nor
    /// the deadline reached. Before the deadline loop in [`EventObject::wait`],
    /// that shape was reported as `WAIT_OBJECT_0` (`if timed_out { false } else
    /// { true }` never re-read `signaled`), so the guest consumed a handshake it
    /// never received and the peer's later `SetEvent` stayed pending — a
    /// wrong-wake, which on an auto-reset event is a wrong answer the guest acts
    /// on. This test produces exactly that shape (a bare `notify_one` with no
    /// state change) and fails if the re-check is dropped: the waiter would then
    /// return `true` within milliseconds of the notification.
    #[test]
    fn spurious_notification_does_not_satisfy_an_event_wait() {
        let event = Arc::new(EventObject {
            handle: 0xA003,
            manual_reset: false,
            state: Mutex::new(EventInner { signaled: false }),
            cv: Condvar::new(),
            waiters: WaiterRegistry::default(),
        });
        let returned: Arc<Mutex<Option<bool>>> = Arc::new(Mutex::new(None));
        let waiter = {
            let event = Arc::clone(&event);
            let returned = Arc::clone(&returned);
            std::thread::spawn(move || {
                let value = event.wait(5_000);
                *returned.lock().unwrap_or_else(|p| p.into_inner()) = Some(value);
            })
        };
        // Let the waiter reach the timed wait, then notify without signalling.
        std::thread::sleep(Duration::from_millis(50));
        event.cv.notify_one();
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(
            *returned.lock().unwrap_or_else(|p| p.into_inner()),
            None,
            "a bare notification must leave the wait parked"
        );
        // The real signal must still complete it, and be consumed by it.
        event.set();
        waiter.join().expect("waiter");
        assert_eq!(
            *returned.lock().unwrap_or_else(|p| p.into_inner()),
            Some(true),
            "set() satisfies the parked wait"
        );
        assert!(
            !event
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .signaled,
            "auto-reset consume cleared the signal"
        );
    }

    /// The threadpool's readiness probe must not acquire.
    ///
    /// `poll_threadpool` runs on every park, so its probe is not an acquisition:
    /// it must leave an auto-reset event signalled and a semaphore's count
    /// untouched. A consuming probe would drain one semaphore unit per poll and
    /// steal an auto-reset wakeup from the guest thread it belongs to.
    #[test]
    fn readiness_probe_does_not_consume_an_auto_reset_signal() {
        let event = Arc::new(EventObject::new(false, true));
        let target = WaitTarget::Event(Arc::clone(&event));
        for _ in 0..5 {
            assert!(target.is_signaled(), "an auto-reset signal stays readable");
        }
        assert!(
            event.is_signaled(),
            "five probes must not have taken the signal"
        );

        let semaphore = Arc::new(SemaphoreObject::new(2, 4));
        let target = WaitTarget::Semaphore(Arc::clone(&semaphore));
        for _ in 0..5 {
            assert!(target.is_signaled(), "a unit is available");
        }
        assert_eq!(
            semaphore.state.lock().expect("count").count,
            2,
            "probing must not drain units"
        );
    }

    /// A fired wait is the acquisition: `consume_signal` takes exactly one unit,
    /// and leaves a manual-reset event signalled for the other waiters.
    #[test]
    fn consume_signal_takes_one_acquisition() {
        let auto_reset = WaitTarget::Event(Arc::new(EventObject::new(false, true)));
        auto_reset.consume_signal();
        assert!(
            !auto_reset.is_signaled(),
            "an auto-reset fire clears the signal"
        );

        let manual = WaitTarget::Event(Arc::new(EventObject::new(true, true)));
        manual.consume_signal();
        assert!(
            manual.is_signaled(),
            "a manual-reset fire leaves the signal set for the rest"
        );

        let semaphore = Arc::new(SemaphoreObject::new(1, 4));
        let target = WaitTarget::Semaphore(Arc::clone(&semaphore));
        target.consume_signal();
        assert_eq!(semaphore.state.lock().expect("count").count, 0);
        assert!(!target.is_signaled(), "the last unit is gone");
    }

    /// A finite timeout returns `false` at its deadline, and not before it: a
    /// wait that gave up early would be the mirror-image bug (a missed wake).
    #[test]
    fn finite_timeout_returns_false_at_the_deadline_not_before() {
        let event = EventObject {
            handle: 0xA004,
            manual_reset: false,
            state: Mutex::new(EventInner { signaled: false }),
            cv: Condvar::new(),
            waiters: WaiterRegistry::default(),
        };
        let t0 = Instant::now();
        assert!(!event.wait(120), "an unsignalled event times out");
        assert!(
            t0.elapsed() >= Duration::from_millis(100),
            "must wait out the timeout, took {:?}",
            t0.elapsed()
        );
    }

    /// A signal arriving inside the timeout window is honoured even when it
    /// lands late, so the deadline loop must not swallow the last wake before
    /// the timeout expires.
    #[test]
    fn signal_just_before_the_deadline_is_honoured() {
        let event = Arc::new(EventObject {
            handle: 0xA005,
            manual_reset: false,
            state: Mutex::new(EventInner { signaled: false }),
            cv: Condvar::new(),
            waiters: WaiterRegistry::default(),
        });
        let signaler = {
            let event = Arc::clone(&event);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(150));
                event.set();
            })
        };
        assert!(event.wait(5_000), "a signal inside the window is consumed");
        signaler.join().expect("signaler");
    }

    /// A manual-reset `SetEvent` delivers a token to every inbox-parked
    /// waiter; an auto-reset set delivers exactly one.
    #[test]
    fn event_set_wakes_registered_inboxes_manual_all_auto_one() {
        let manual = Arc::new(EventObject {
            handle: 0xA001,
            manual_reset: true,
            state: Mutex::new(EventInner { signaled: false }),
            cv: Condvar::new(),
            waiters: WaiterRegistry::default(),
        });
        let a = ThreadInbox::new();
        let b = ThreadInbox::new();
        manual.waiters.enter(&a);
        manual.waiters.enter(&b);
        manual.set();
        assert_eq!(a.drain(), 1, "manual reset wakes A");
        assert_eq!(b.drain(), 1, "manual reset wakes B");

        let auto = Arc::new(EventObject {
            handle: 0xA002,
            manual_reset: false,
            state: Mutex::new(EventInner { signaled: false }),
            cv: Condvar::new(),
            waiters: WaiterRegistry::default(),
        });
        auto.waiters.enter(&a);
        auto.waiters.enter(&b);
        auto.set();
        let woke_a = a.drain();
        let woke_b = b.drain();
        assert_eq!(
            woke_a + woke_b,
            1,
            "auto reset selects exactly one acquirer"
        );
    }

    /// `ReleaseSemaphore` and thread finish deliver tokens to ALL registered
    /// waiters; `exit_wait` stops delivery.
    #[test]
    fn semaphore_release_and_thread_finish_wake_all_registered() {
        let sem = Arc::new(SemaphoreObject {
            handle: 0xB001,
            maximum: 4,
            state: Mutex::new(SemaphoreInner { count: 0 }),
            cv: Condvar::new(),
            waiters: WaiterRegistry::default(),
        });
        let a = ThreadInbox::new();
        let b = ThreadInbox::new();
        sem.waiters.enter(&a);
        sem.waiters.enter(&b);
        sem.release(1).expect("release");
        assert_eq!(a.drain(), 1, "semaphore release wakes A");
        assert_eq!(b.drain(), 1, "semaphore release wakes B");

        let (handle, thread) = SyncState::new().register_thread(7, ThreadContext::default());
        let target = crate::WaitTarget::Thread(Arc::clone(&thread));
        let joiner_a = ThreadInbox::new();
        let joiner_b = ThreadInbox::new();
        target.enter_wait(&joiner_a);
        target.enter_wait(&joiner_b);
        thread.finish(0);
        assert_eq!(joiner_a.drain(), 1, "finish wakes parked joiner A");
        assert_eq!(joiner_b.drain(), 1, "finish wakes parked joiner B");
        assert!(handle > 0, "registered thread returned a handle");

        // exit removes the entry: later signals deliver nothing.
        target.exit_wait(&joiner_a);
        thread.finish(1); // idempotent finish still broadcasts — but A exited
        std::thread::sleep(Duration::from_millis(10));
        assert_eq!(joiner_a.drain(), 0, "exited waiter receives nothing");
    }

    /// The rewritten `wait_multiple` returns promptly when one of its targets
    /// is signaled from another host thread (event-driven, no poll slices).
    #[test]
    fn wait_multiple_wakes_on_signal_within_bound() {
        let mut sync = SyncState::new();
        let (_h_event, event) = sync.register_event(true, false);
        let (_h_thread, thread) = sync.register_thread(9, ThreadContext::default());
        let targets = vec![
            crate::WaitTarget::Event(Arc::clone(&event)),
            crate::WaitTarget::Thread(Arc::clone(&thread)),
        ];
        let signaler = {
            let event = Arc::clone(&event);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(30));
                event.set();
            })
        };
        let t0 = Instant::now();
        let result = wait_multiple(&targets, false, 5_000);
        assert_eq!(result, WAIT_OBJECT_0, "the event index satisfied the wait");
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "signal-driven wake must be prompt, took {:?}",
            t0.elapsed()
        );
        signaler.join().expect("signaler");
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod directory_watch_tests {
    use super::*;

    fn watch_obj() -> DirectoryWatchObject {
        DirectoryWatchObject::new("C:\\watch", PathBuf::from("/tmp/watch"))
    }

    #[test]
    fn directory_watch_wait_reset_semantics() {
        let obj = Arc::new(watch_obj());
        assert!(!obj.try_wait(), "fresh watch is not signaled");
        assert!(!obj.wait(0), "zero-timeout wait on a fresh watch times out");

        obj.push(FileNotifyRecord {
            action: FILE_ACTION_ADDED,
            file_name: "x.txt".into(),
        });
        assert!(obj.try_wait(), "pushed record signals the watch");
        // Waiting must NOT consume: FindNextChangeNotification owns the reset.
        assert!(obj.wait(0), "wait is satisfied while records are pending");
        assert!(obj.try_wait(), "records survive the wait");

        obj.reset();
        assert!(!obj.try_wait(), "reset clears the signaled state");

        obj.push(FileNotifyRecord {
            action: FILE_ACTION_REMOVED,
            file_name: "x.txt".into(),
        });
        let waiter = {
            let obj = Arc::clone(&obj);
            std::thread::spawn(move || obj.wait(5_000))
        };
        assert!(
            waiter.join().expect("waiter thread"),
            "push wakes a parked waiter"
        );
        obj.deactivate();
        assert!(obj.try_wait(), "a closed watch reads as signaled");
        assert!(obj.wait(0), "zero-timeout wait on a closed watch succeeds");
    }

    #[test]
    fn directory_watch_kernel_object_wait_target() {
        let mut sync = SyncState::new();
        let (handle, obj) =
            sync.register_directory_watch("C:\\watch", PathBuf::from("/tmp/watch"), 0);
        assert!(
            sync.wait_target(handle).is_some(),
            "watch handles resolve to a wait target"
        );
        obj.push(FileNotifyRecord {
            action: FILE_ACTION_MODIFIED,
            file_name: "y.txt".into(),
        });
        let target = sync.wait_target(handle).expect("wait target");
        assert!(target.try_wait(), "signaled watch is immediately waitable");
        let result = target.wait(0);
        assert_eq!(
            result, WAIT_OBJECT_0,
            "wait on a signaled watch returns WAIT_OBJECT_0"
        );
    }

    #[test]
    fn process_object_wait_semantics() {
        let obj = Arc::new(ProcessObject::new(
            0x1234,
            FIRST_CHILD_PID,
            Arc::new(StartGate::running()),
        ));
        assert!(!obj.is_finished(), "a fresh child is running");
        assert_eq!(
            obj.exit_code.load(std::sync::atomic::Ordering::Acquire),
            STILL_ACTIVE,
            "STILL_ACTIVE until the child terminates"
        );
        assert!(!obj.wait_until_finished(0), "zero-timeout wait times out");
        assert!(!obj.wait_until_finished(1), "1 ms wait times out");

        obj.finish(42);
        assert!(obj.is_finished(), "finish marks the child terminated");
        assert_eq!(
            obj.exit_code.load(std::sync::atomic::Ordering::Acquire),
            42,
            "finish stores the exit code"
        );
        // A process handle never resets: it stays signaled forever.
        assert!(
            obj.wait_until_finished(0),
            "finished is immediately waitable"
        );
        assert!(
            obj.wait_until_finished(5_000),
            "a long wait on a finished process returns immediately"
        );

        // Parked waiter is woken by finish from another thread.
        let waiter_obj = Arc::new(ProcessObject::new(
            0x1235,
            FIRST_CHILD_PID + 1,
            Arc::new(StartGate::running()),
        ));
        let waiter_clone = Arc::clone(&waiter_obj);
        let waiter = std::thread::spawn(move || waiter_clone.wait_until_finished(5_000));
        std::thread::sleep(Duration::from_millis(20));
        waiter_obj.finish(7);
        assert!(
            waiter.join().expect("waiter thread"),
            "finish wakes a parked waiter"
        );
    }

    #[test]
    fn live_child_pids_lists_registered_children() {
        let mut sync = SyncState::new();
        assert!(sync.live_child_pids().is_empty());
        let (handle, child) = sync.register_process(0x1235);
        assert_eq!(sync.live_child_pids(), vec![0x1235]);
        // Windows keeps a process enumerable until its last handle closes, so a
        // reaped child stays listed while the parent still holds the handle...
        child.finish(0);
        assert_eq!(sync.live_child_pids(), vec![0x1235]);
        // ...and leaves the pid namespace with that handle.
        assert!(sync.remove_object(handle));
        assert!(sync.live_child_pids().is_empty());
        assert_eq!(sync.pid_to_handle(0x1235), None);
    }

    /// `OpenProcess` gives the opener its OWN handle to the child.
    ///
    /// Returning the creator's value instead made one `CloseHandle` destroy the
    /// other side's handle, exit code and pid mapping — and a parent that opens
    /// a child by pid (Chromium's `base::Process`) then loses the handle it was
    /// waiting on.
    #[test]
    fn open_process_hands_out_an_independent_handle() {
        let mut sync = SyncState::new();
        let (creator_handle, child) = sync.register_process(0x1235);

        let opener = sync.open_process(0x1235).expect("child is openable by pid");
        assert_ne!(opener, creator_handle, "the opener gets its own handle");
        assert_eq!(
            sync.process_by_handle(opener).map(|p| p.pid),
            Some(0x1235),
            "the new handle names the same process"
        );

        // The opener's close leaves the creator's handle and the pid alone.
        assert!(sync.remove_object(opener));
        assert!(sync.process_by_handle(creator_handle).is_some());
        assert_eq!(sync.pid_to_handle(0x1235), Some(creator_handle));

        // The creator's close takes the pid with it.
        assert!(sync.remove_object(creator_handle));
        assert_eq!(sync.pid_to_handle(0x1235), None);
        assert_eq!(sync.open_process(0x1235), None);
        child.finish(0);
    }

    /// A process outside the opener's family tree is openable while it runs,
    /// and `TerminateProcess` on it asks its session to stop.
    #[test]
    fn a_running_process_is_openable_and_stoppable_from_any_session() {
        const PID: u32 = 0xA11CE;
        let mut running = SyncState::new();
        let gate = Arc::new(StartGate::running());
        let own = Arc::new(ProcessObject::new(0, PID, gate));
        running.attach_own_process(Arc::clone(&own));

        let mut other = SyncState::new();
        let handle = other.open_process(PID).expect("a live pid opens");
        let seen = other.process_by_handle(handle).expect("process object");
        assert!(!seen.is_finished());
        seen.terminate(15);
        assert_eq!(running.killed_with(), Some(15));
        assert!(!own.is_finished(), "over once its session has stopped");

        own.finish(15);
        assert!(seen.is_finished());
        drop((running, own, seen));
        assert!(other.remove_object(handle));
        assert_eq!(other.open_process(PID), None, "gone with its last handle");
    }

    #[test]
    fn process_pid_map_round_trip() {
        let mut sync = SyncState::new();
        let first_pid = sync.alloc_child_pid();
        assert!(
            first_pid >= FIRST_CHILD_PID,
            "child pids start after the parent's fixed pid"
        );
        let second_pid = sync.alloc_child_pid();
        assert_ne!(first_pid, second_pid, "pids are monotonic");

        let (handle, obj) = sync.register_process(first_pid);
        assert_eq!(
            sync.pid_to_handle(first_pid),
            Some(handle),
            "pid maps to the registered handle"
        );
        assert_eq!(
            sync.process_by_handle(handle).map(|p| p.pid),
            Some(first_pid),
            "handle maps back to the pid"
        );
        assert_eq!(
            obj.exit_code.load(std::sync::atomic::Ordering::Acquire),
            STILL_ACTIVE,
            "a fresh process reports STILL_ACTIVE"
        );
        assert_eq!(
            sync.pid_to_handle(second_pid),
            None,
            "unregistered pids do not resolve"
        );
        assert!(
            sync.process_by_handle(0).is_none(),
            "handle 0 is never a process"
        );
        // Process objects participate in the wait-target table.
        assert!(
            sync.wait_target(handle).is_some(),
            "process handles resolve to a wait target"
        );
        obj.finish(3);
        let target = sync.wait_target(handle).expect("process wait target");
        assert!(
            target.try_wait(),
            "a finished process is immediately waitable"
        );
        assert_eq!(target.wait(0), WAIT_OBJECT_0);
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::indexing_slicing)]
mod srw_lock_tests {
    use super::*;
    use std::time::{Duration, Instant};
    use wie_cpu::CpuEngine;

    /// Guest address of the 8-byte `SRWLOCK` word.
    const LOCK_VA: u64 = 0x3000;
    /// Two guest TIDs: the primary and worker 1.
    ///
    /// Both even because the owner word is the TID itself and [`SRW_SHARED_BIT`]
    /// is bit 0, so an odd owner would read back as a shared word. `OWNER_B` is
    /// [`crate::FIRST_WORKER_TID`] on purpose: that is the TID whose low bit used
    /// to make a worker's exclusive hold look like a reader count.
    const OWNER_A: u32 = crate::PRIMARY_THREAD_ID;
    const OWNER_B: u32 = crate::FIRST_WORKER_TID;

    /// Guest pages that are writable but **not** executable.
    ///
    /// `host_span` refuses to host-span a *write* onto executable pages (SMC has
    /// to go through `mem_write` + code invalidation), so the atomic path is
    /// only reachable on RW pages — which is exactly where a guest's `SRWLOCK`
    /// lives, in `.data`.
    fn rw_engine() -> wie_cpu::IcedCpu {
        let mut cpu = wie_cpu::IcedCpu::open_x86_64();
        cpu.mem_map(0x1000, 0x10_0000, wie_cpu::RwxPerms::READ_WRITE)
            .expect("map RW guest pages");
        cpu.mem_write(LOCK_VA, &0_u64.to_le_bytes())
            .expect("free the lock word");
        cpu
    }

    fn read_word(engine: &mut wie_cpu::IcedCpu) -> u64 {
        let mut bytes = [0_u8; 8];
        engine.mem_read(LOCK_VA, &mut bytes).expect("read the word");
        u64::from_le_bytes(bytes)
    }

    /// The fixture must expose a host span, or every assertion below would be
    /// exercising the non-atomic fallback and the test would prove nothing.
    fn assert_host_span(engine: &mut wie_cpu::IcedCpu) {
        assert!(
            engine.host_span(LOCK_VA, 8, true).is_some(),
            "the SRW word must live in an 8-byte-aligned writable host span"
        );
    }

    /// Unwrap one fast-path call.
    ///
    /// The fast paths return the guest-memory fault instead of reading it as
    /// "contended" / "nothing freed"; nothing in this fixture can fault, so the
    /// assertions below stay about lock behaviour rather than error plumbing.
    fn acquired(result: anyhow::Result<bool>) -> bool {
        result.expect("the SRW fast path must not fault on mapped guest pages")
    }

    /// Acquire/release in both shapes, including the two tolerances the handlers
    /// have always given: re-entering your own exclusive lock counts as
    /// acquired, and so does taking a lock you hold exclusively in shared mode.
    #[test]
    fn srw_fast_path_round_trips_exclusive_and_shared() {
        let mut engine = rw_engine();
        assert_host_span(&mut engine);
        let waiters = SrwWaitersHandle::default();

        // Exclusive: the word becomes the owner TID and a peer is refused.
        assert!(acquired(try_acquire_srw_exclusive_fast(
            &mut engine,
            OWNER_A,
            LOCK_VA,
            &waiters
        )));
        assert_eq!(read_word(&mut engine), u64::from(OWNER_A));
        assert!(
            !acquired(try_acquire_srw_exclusive_fast(
                &mut engine,
                OWNER_B,
                LOCK_VA,
                &waiters
            )),
            "a lock held by another thread is not stolen"
        );
        assert!(
            acquired(try_acquire_srw_exclusive_fast(
                &mut engine,
                OWNER_A,
                LOCK_VA,
                &waiters
            )),
            "own-lock tolerance: re-entering the exclusive lock reports acquired"
        );

        // A foreign release is ignored, and it must not wake anyone either.
        assert!(!acquired(release_srw_exclusive_fast(
            &mut engine,
            OWNER_B,
            LOCK_VA,
            &waiters
        )));
        assert_eq!(
            read_word(&mut engine),
            u64::from(OWNER_A),
            "another thread's release leaves the owner word alone"
        );
        assert!(acquired(release_srw_exclusive_fast(
            &mut engine,
            OWNER_A,
            LOCK_VA,
            &waiters
        )));
        assert_eq!(read_word(&mut engine), 0, "the word is free again");

        // Shared: two readers at once; only the last one frees the word.
        assert!(acquired(try_acquire_srw_shared_fast(
            &mut engine,
            OWNER_A,
            LOCK_VA,
            &waiters
        )));
        assert!(acquired(try_acquire_srw_shared_fast(
            &mut engine,
            OWNER_B,
            LOCK_VA,
            &waiters
        )));
        assert_eq!(
            read_word(&mut engine),
            SRW_SHARED_BIT | (2_u64 << 1),
            "two readers in the one word"
        );
        assert!(
            !acquired(release_srw_shared_fast(
                &mut engine,
                OWNER_A,
                LOCK_VA,
                &waiters
            )),
            "one reader left: the word is still shared, nobody is woken"
        );
        assert_eq!(read_word(&mut engine), SRW_SHARED_BIT | (1_u64 << 1));
        assert!(acquired(release_srw_shared_fast(
            &mut engine,
            OWNER_B,
            LOCK_VA,
            &waiters
        )));
        assert_eq!(read_word(&mut engine), 0, "the last reader frees the word");

        // Reader vs. exclusive holder, in both directions.
        assert!(acquired(try_acquire_srw_exclusive_fast(
            &mut engine,
            OWNER_A,
            LOCK_VA,
            &waiters
        )));
        assert!(
            !acquired(try_acquire_srw_shared_fast(
                &mut engine,
                OWNER_B,
                LOCK_VA,
                &waiters
            )),
            "an exclusive holder blocks a reader"
        );
        assert!(
            acquired(try_acquire_srw_shared_fast(
                &mut engine,
                OWNER_A,
                LOCK_VA,
                &waiters
            )),
            "the holder's own shared acquisition is tolerated"
        );
        assert_eq!(
            read_word(&mut engine),
            u64::from(OWNER_A),
            "a tolerated shared hold does not rewrite the word"
        );
        // Releasing *shared* from the exclusive owner is a guest bug; the word
        // must not be freed behind its back, and nothing went free — so the
        // release reports false and wakes no parked peer with a token it would
        // only have to discard after re-reading the still-held word.
        assert!(
            !acquired(release_srw_shared_fast(
                &mut engine,
                OWNER_A,
                LOCK_VA,
                &waiters
            )),
            "a shared release frees nothing while the word is held exclusively"
        );
        assert_eq!(
            read_word(&mut engine),
            u64::from(OWNER_A),
            "an exclusive hold is never cleared by a shared release"
        );
        assert!(acquired(release_srw_exclusive_fast(
            &mut engine,
            OWNER_A,
            LOCK_VA,
            &waiters
        )));
        assert_eq!(read_word(&mut engine), 0);
    }

    /// A release that frees the word wakes the peer parked on that address —
    /// the notification the detached handle exists for, since the releasing
    /// thread holds no `shared_winapi` lock.
    #[test]
    fn srw_release_wakes_the_waiter_queued_on_the_address() {
        let mut engine = rw_engine();
        assert_host_span(&mut engine);
        let waiters = SrwWaitersHandle::default();
        let queue = waiters.queue(LOCK_VA);
        assert!(
            waiters.get(LOCK_VA).is_some(),
            "the queue is registered for the address"
        );

        let parked = std::thread::spawn(move || {
            let started = Instant::now();
            let _woken = queue.park(Duration::from_secs(5));
            started.elapsed()
        });
        // Let the peer reach the condvar wait: a token sent before it parks is a
        // lost wakeup, and this queue is a real park, not a rechecked one.
        std::thread::sleep(Duration::from_millis(50));

        assert!(acquired(try_acquire_srw_exclusive_fast(
            &mut engine,
            OWNER_A,
            LOCK_VA,
            &waiters
        )));
        assert!(acquired(release_srw_exclusive_fast(
            &mut engine,
            OWNER_A,
            LOCK_VA,
            &waiters
        )));
        let waited = parked.join().expect("parked peer");
        assert!(
            waited < Duration::from_secs(2),
            "the release must wake the queued waiter, but it slept {waited:?}"
        );
    }

    /// The mark a parking thread leaves is what brings the owner's release to
    /// the host: it survives readers coming and going, the thread that had to
    /// wait takes the lock with it, and a free word never has it.
    #[test]
    fn a_parked_thread_marks_the_srw_word_until_its_turn() {
        const FIRST: LockAttempt = LockAttempt::Park { waited: false };
        const AGAIN: LockAttempt = LockAttempt::Park { waited: true };
        let (a, b) = (u64::from(OWNER_A), u64::from(OWNER_B));
        let mut engine = rw_engine();
        let engine = &mut engine;

        assert!(acquired(srw_try_acquire_exclusive(
            engine, LOCK_VA, a, FIRST
        )));
        assert_eq!(read_word(engine), a, "nobody waits yet");
        assert!(!acquired(srw_try_acquire_exclusive(
            engine,
            LOCK_VA,
            b,
            LockAttempt::Once
        )));
        assert_eq!(read_word(engine), a, "a Try leaves no mark");
        assert!(!acquired(srw_try_acquire_shared(engine, LOCK_VA, b, FIRST)));
        assert_eq!(read_word(engine), a | SRW_WAITERS_BIT);
        assert!(
            acquired(srw_try_acquire_exclusive(engine, LOCK_VA, a, FIRST)),
            "the owner still knows its own marked lock"
        );
        assert!(!acquired(srw_release_exclusive(engine, LOCK_VA, b)));
        assert!(acquired(srw_release_exclusive(engine, LOCK_VA, a)));
        assert_eq!(read_word(engine), 0);

        assert!(acquired(srw_try_acquire_shared(engine, LOCK_VA, b, AGAIN)));
        assert!(acquired(srw_try_acquire_shared(engine, LOCK_VA, a, FIRST)));
        assert_eq!(
            read_word(engine),
            SRW_WAITERS_BIT | SRW_SHARED_BIT | (2 << 1),
            "two readers and the mark"
        );
        assert!(!acquired(srw_release_shared(engine, LOCK_VA, a)));
        assert_eq!(
            read_word(engine),
            SRW_WAITERS_BIT | SRW_SHARED_BIT | (1 << 1)
        );
        assert!(acquired(srw_release_shared(engine, LOCK_VA, b)));
        assert_eq!(read_word(engine), 0);
    }

    /// Two guest threads on two host threads, one shared guest memory: the word
    /// must let exactly one of them in. The read/write fallback cannot pass this
    /// — a lost update would show as two threads inside at once.
    #[test]
    fn srw_fast_path_excludes_two_engines_sharing_guest_memory() {
        let mut source = rw_engine();
        assert_host_span(&mut source);
        let mem = Arc::clone(source.guest_mem_arc());

        let waiters = SrwWaitersHandle::default();
        let inside = Arc::new(AtomicUsize::new(0));
        let acquisitions = Arc::new(AtomicUsize::new(0));
        let overlap = Arc::new(AtomicBool::new(false));

        // Enough rounds to interleave both engines on every core; small enough
        // that the yield-when-lost spin below does not slow the suite down.
        const ROUNDS: usize = 500;
        let mut peers = Vec::new();
        for tid in [OWNER_A, OWNER_B] {
            let mem = Arc::clone(&mem);
            let waiters = waiters.clone();
            let inside = Arc::clone(&inside);
            let acquisitions = Arc::clone(&acquisitions);
            let overlap = Arc::clone(&overlap);
            peers.push(std::thread::spawn(move || {
                // Its own engine over the source's guest memory, the way the
                // runtime gives each guest thread an engine on one arena.
                let mut engine = wie_cpu::IcedCpu::new_standalone_with_mem(mem);
                for _ in 0..ROUNDS {
                    while !acquired(try_acquire_srw_exclusive_fast(
                        &mut engine,
                        tid,
                        LOCK_VA,
                        &waiters,
                    )) {
                        // Exactly the runtime's shape: retry until the word is
                        // free. Yield so the owner gets a host slot instead of
                        // burning a core against it.
                        std::thread::yield_now();
                    }
                    if inside.fetch_add(1, Ordering::AcqRel) != 0 {
                        // Another thread is still inside: the word was won twice.
                        overlap.store(true, Ordering::Release);
                    }
                    acquisitions.fetch_add(1, Ordering::AcqRel);
                    inside.fetch_sub(1, Ordering::AcqRel);
                    assert!(
                        acquired(release_srw_exclusive_fast(
                            &mut engine,
                            tid,
                            LOCK_VA,
                            &waiters
                        )),
                        "the owner's release frees the word"
                    );
                }
            }));
        }
        for peer in peers {
            peer.join().expect("contending peer");
        }

        assert!(
            !overlap.load(Ordering::Acquire),
            "two guest threads held the exclusive lock at once"
        );
        assert_eq!(
            acquisitions.load(Ordering::Acquire),
            2 * ROUNDS,
            "every round acquired the lock exactly once"
        );
    }

    /// Worker 1's hold is the bare owner word — never a reader count.
    ///
    /// The regression: workers were allocated from `0x5679`, whose low bit is
    /// [`SRW_SHARED_BIT`]. Its exclusive hold therefore read back as "shared,
    /// 0x2B3C readers", a peer's shared acquisition took it as a reader and
    /// rewrote the word, and the owner's release then matched nothing — the lock
    /// was corrupted for the rest of the session. The fix is the allocator's
    /// even stride, and this pins the property the word encoding depends on.
    #[test]
    fn worker_one_owns_the_srw_word_without_reading_as_a_reader_count() {
        let mut engine = rw_engine();
        assert_host_span(&mut engine);
        let waiters = SrwWaitersHandle::default();

        assert_eq!(
            crate::FIRST_WORKER_TID % 2,
            0,
            "worker 1 must have an even TID, or its hold reads as shared"
        );
        assert!(acquired(try_acquire_srw_exclusive_fast(
            &mut engine,
            OWNER_B,
            LOCK_VA,
            &waiters
        )));
        assert_eq!(
            read_word(&mut engine),
            u64::from(OWNER_B),
            "worker 1's exclusive hold is the bare owner TID"
        );
        assert_eq!(
            read_word(&mut engine) & SRW_SHARED_BIT,
            0,
            "and it must not set the shared bit"
        );

        // A peer reader is blocked, not counted: the word stays exactly as it is.
        assert!(
            !acquired(try_acquire_srw_shared_fast(
                &mut engine,
                OWNER_A,
                LOCK_VA,
                &waiters
            )),
            "a worker's exclusive hold blocks a reader"
        );
        assert_eq!(
            read_word(&mut engine),
            u64::from(OWNER_B),
            "the blocked reader must not have touched the word"
        );

        // The owner's release matches, which is what the odd TID broke.
        assert!(acquired(release_srw_exclusive_fast(
            &mut engine,
            OWNER_B,
            LOCK_VA,
            &waiters
        )));
        assert_eq!(read_word(&mut engine), 0, "the word is free again");

        // Sharing under worker 1's TID is a reader count, in the same word.
        assert!(acquired(try_acquire_srw_shared_fast(
            &mut engine,
            OWNER_B,
            LOCK_VA,
            &waiters
        )));
        assert_eq!(read_word(&mut engine), SRW_SHARED_BIT | (1_u64 << 1));
    }
}

#[cfg(test)]
mod live_thread_tests {
    use super::*;

    /// A thread with several handles is one live thread: the `CreateThread`
    /// cap refused Chromium's 65th entry with 36 threads alive.
    #[test]
    fn a_thread_counts_once_however_many_handles_name_it() {
        let mut sync = SyncState::new();
        let (_, first) = sync.register_detached_thread(101);
        sync.register_thread_object(Arc::clone(&first));
        sync.register_thread_object(first);
        sync.register_detached_thread(102);
        assert_eq!(sync.live_thread_count(), 2);
    }
}
