//! Cross-process IPC: the host-side registry that gives two `RuntimeSession`s
//! (a parent and the child it spawned) the same kernel objects.
//!
//! Every other object store in this crate is per-session, because every other
//! object store only ever has to answer handles the same session created. The
//! objects here are the ones Windows makes *nameable* — named events, mutexes,
//! semaphores, file-mapping sections — plus the anonymous pipes `CreatePipe`
//! hands to a child through `bInheritHandles` / `STARTF_USESTDHANDLES`. A name
//! or an inherited handle crossing a session boundary means the identity has to
//! live outside both sessions, so it lives in one process-wide registry
//! ([`lock_registry`]) of `Arc`s: the parent registers an `Arc`, the child
//! registers the same `Arc` under its own handle value, and a `SetEvent` in
//! one process is therefore the same wakeup the other process waits on.
//!
//! # What is shared and what is copied
//!
//! * **Events / semaphores / mutexes**: the `Arc` is shared, so signal and
//!   count state is genuinely common. A mutex is the binary semaphore the
//!   rest of the crate already models.
//! * **Sections**: both halves are shared. The section owns one set of host
//!   pages ([`SharedPages`]) and every view *borrows* them — in this session, in
//!   the session that inherited the handle, and twice in one session — so a
//!   store through one view is what the others read back, live. Guest VAs are
//!   still per session (two address spaces cannot share one VA), which is why
//!   the view is an arena over the section's pages rather than a mapping this
//!   crate makes.
//! * **Pipes**: one ring shared by both ends. Reads and writes are
//!   non-blocking here; the handlers park and re-enter on an empty or full
//!   pipe, the same cooperative scheme `kernel32::os_floor` uses for named
//!   pipes, so nothing ever blocks while the `WinApiState` lock is held.
//!
//! Named objects live for the lifetime of the host process once created. That
//! is the emulator's deliberate simplification: `CloseHandle` on the last
//! reference to a named object does not remove the name, so a re-created
//! object reports `ERROR_ALREADY_EXISTS` instead of a fresh object.

use foldhash::{HashMap, HashMapExt, HashSet, HashSetExt};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use crate::pthread::WakeQueue;
use crate::sync_obj::{EventObject, ProcessObject, SemaphoreObject, SyncState};
use wie_cpu::{CpuError, SharedPages};

/// Ring capacity a `CreatePipe` with `nSize == 0` gets.
///
/// Windows treats the size as a hint and rounds it up; 4 KiB is the historical
/// pipe buffer and enough for a line of child output between two guest
/// quanta.
pub const DEFAULT_PIPE_CAPACITY: usize = 4096;

/// Largest ring `CreatePipe` will honour, so a guest cannot make the host
/// allocate on a bogus size hint.
const MAX_PIPE_CAPACITY: usize = 0x10_0000;

/// Largest named section this host will back. A section is a real host
/// allocation (`Vec<u8>`), so a guest asking for more gets
/// `ERROR_NOT_ENOUGH_MEMORY` rather than an allocation attempt.
pub const MAX_SECTION_BYTES: u64 = 0x1000_0000;

/// Lock the process-wide IPC registry, recovering a poisoned guard.
///
/// A panic under this lock can only come from guest-driven handler code that
/// already failed; recovering keeps the emulator running instead of turning
/// one fault into a session-wide abort (same rule as `os_floor`'s `tp_lock`).
pub fn lock_registry() -> MutexGuard<'static, IpcRegistry> {
    static REGISTRY: OnceLock<Mutex<IpcRegistry>> = OnceLock::new();
    REGISTRY
        .get_or_init(|| Mutex::new(IpcRegistry::default()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Normalize a Win32 object name for the registry key.
///
/// Object-manager paths are case-insensitive and callers reach the same object
/// as `MyEvent`, `\MyEvent`, `Local\MyEvent` or
/// `\BaseNamedObjects\MyEvent`; WIE has one namespace, so all of those fold to
/// one key.
#[must_use]
pub fn normalize_name(raw: &str) -> String {
    let mut text = raw.trim().trim_matches('"').to_ascii_lowercase();
    // Strip up to three manager-path components; the loop stops as soon as a
    // pass changes nothing, so `event` and `\BaseNamedObjects\Event` both end
    // as `event`.
    for _ in 0..3 {
        let stripped = text
            .strip_prefix("global\\")
            .or_else(|| text.strip_prefix("local\\"))
            .or_else(|| text.strip_prefix("basenamedobjects\\"))
            .or_else(|| text.strip_prefix('\\'))
            .map(str::to_owned);
        match stripped {
            Some(next) if next != text => text = next,
            _ => break,
        }
    }
    text
}

/// A pagefile-backed shared memory section (`CreateFileMappingW`).
///
/// The section *is* its host pages: [`SharedPages`] holds them once, and every
/// view — in this session, in another, or a second view in the same one — maps
/// those same pages for its lifetime. So a store through one view is what every
/// other view reads back, with no copy, no flush and no unmap in between: live
/// visibility is what a section means on Windows, and what Chromium's ipcz
/// `NodeLinkMemory` depends on (a Mojo memory block is an anonymous
/// pagefile-backed section, written by the browser and read out of the child's
/// own view).
///
/// The `Arc` is what crosses a session boundary —
/// `DuplicateHandle`/`bInheritHandles` share this object, so they share its
/// pages.
#[derive(Debug)]
pub struct SharedSection {
    /// The name the section was created under (as the guest spelled it).
    pub name: String,
    /// Size the guest asked for, in bytes.
    size: u64,
    /// The section's physical pages, which every view borrows.
    pages: Arc<SharedPages>,
}

impl SharedSection {
    /// Create a zero-filled section of `size` bytes, clamped to
    /// [`MAX_SECTION_BYTES`].
    ///
    /// # Errors
    /// The host refused the section's backing pages.
    pub fn new(name: impl Into<String>, size: u64) -> Result<Self, CpuError> {
        let clamped = size.min(MAX_SECTION_BYTES);
        let len = usize::try_from(clamped)
            .map_err(|_| CpuError::Message("section size does not fit usize".into()))?;
        Ok(Self {
            name: name.into(),
            size,
            pages: SharedPages::new(len)?,
        })
    }

    /// Size in bytes the guest asked for.
    #[must_use]
    pub fn size(&self) -> u64 {
        self.size
    }

    /// The section's pages, which a view maps instead of copying.
    #[must_use]
    pub fn pages(&self) -> &Arc<SharedPages> {
        &self.pages
    }

    /// Copy `len` bytes at `offset` out of the section (short at the end).
    ///
    /// Host-side access — a test or a diagnostic reading what the guest left
    /// behind. A guest goes through a view, which is live.
    #[must_use]
    pub fn read_range(&self, offset: u64, len: u64) -> Vec<u8> {
        self.pages
            .read(offset, len.min(self.size.saturating_sub(offset)))
    }

    /// Write `data` at `offset`, clipped to the section.
    pub fn write_range(&self, offset: u64, data: &[u8]) {
        let available = usize::try_from(self.size.saturating_sub(offset)).unwrap_or(usize::MAX);
        if let Some(clipped) = data.get(..data.len().min(available)) {
            self.pages.write(offset, clipped);
        }
    }
}

/// Which end of a pipe a handle is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipeDirection {
    /// A `CreatePipe` read end / child stdin.
    Read,
    /// A `CreatePipe` write end / child stdout or stderr.
    Write,
}

/// Outcome of a non-blocking pipe read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipeRead {
    /// Bytes copied out of the ring.
    Data(usize),
    /// Nothing queued yet — the caller parks and re-enters.
    Empty,
    /// Every write end is closed and the ring is drained: end of file
    /// (`ReadFile` fails with `ERROR_BROKEN_PIPE`).
    Closed,
}

/// One anonymous pipe: a byte ring plus the liveness of its two ends.
///
/// Both ends share one `Arc` through the registry, which is what makes a
/// `CreatePipe` handle in the parent and the inherited handle in the child the
/// same pipe.
#[derive(Debug)]
pub struct PipeObject {
    id: u64,
    capacity: usize,
    inner: Mutex<PipeInner>,
    /// Woken on every change a blocked reader or writer could be waiting for.
    wake: Arc<WakeQueue>,
}

#[derive(Debug)]
struct PipeInner {
    data: VecDeque<u8>,
    /// Handles currently open on the read end, across every session.
    ///
    /// A count, not a flag: Windows keeps an end alive until its **last** handle
    /// closes, and two handles over one end are independent references. That is
    /// the shape `DuplicateHandle` + `CloseHandle` has, and the shape a spawn
    /// has — `CreatePipe` + `STARTF_USESTDHANDLES` then closing the parent's own
    /// copy is what every guest that captures a child's output does, and a
    /// boolean turned the parent's close into the child's EOF.
    read_handles: u32,
    /// Handles currently open on the write end, across every session.
    write_handles: u32,
}

impl PipeObject {
    fn new(id: u64, capacity: usize) -> Self {
        Self {
            id,
            capacity: capacity.clamp(1, MAX_PIPE_CAPACITY),
            inner: Mutex::new(PipeInner {
                data: VecDeque::new(),
                read_handles: 0,
                write_handles: 0,
            }),
            wake: WakeQueue::new(),
        }
    }

    /// The queue a thread blocked on this pipe parks on.
    #[must_use]
    pub fn wake_queue(&self) -> &Arc<WakeQueue> {
        &self.wake
    }

    /// Registry id (unique per host process).
    #[must_use]
    pub fn id(&self) -> u64 {
        self.id
    }

    fn lock_inner(&self) -> MutexGuard<'_, PipeInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Append `data` in one atomic push.
    ///
    /// `None` when the ring has no room (the caller parks and retries) or when
    /// every read end is closed (`ERROR_BROKEN_PIPE` at the handler).
    #[must_use]
    pub fn write(&self, data: &[u8]) -> Option<usize> {
        let mut inner = self.lock_inner();
        if inner.read_handles == 0 {
            return None;
        }
        if data.len() > self.capacity.saturating_sub(inner.data.len()) {
            return None;
        }
        inner.data.extend(data.iter().copied());
        drop(inner);
        self.wake.wake();
        Some(data.len())
    }

    /// Pop up to `dst.len()` bytes.
    #[must_use]
    pub fn read(&self, dst: &mut [u8]) -> PipeRead {
        let mut inner = self.lock_inner();
        if inner.data.is_empty() {
            return if inner.write_handles > 0 {
                PipeRead::Empty
            } else {
                PipeRead::Closed
            };
        }
        let take = dst.len().min(inner.data.len());
        for (slot, byte) in dst.iter_mut().zip(inner.data.drain(..take)) {
            *slot = byte;
        }
        drop(inner);
        if take > 0 {
            self.wake.wake();
        }
        PipeRead::Data(take)
    }

    /// Copy up to `limit` queued bytes without consuming them, with the total
    /// queued. `None` at end of file.
    #[must_use]
    pub fn peek(&self, limit: usize) -> Option<(Vec<u8>, usize)> {
        let inner = self.lock_inner();
        if inner.data.is_empty() && inner.write_handles == 0 {
            return None;
        }
        Some((
            inner.data.iter().take(limit).copied().collect(),
            inner.data.len(),
        ))
    }

    /// Ring size, as `GetNamedPipeInfo` reports it.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// One more handle on `direction`'s end — `CreatePipe`, an inherited end, or
    /// a `DuplicateHandle` copy.
    pub fn acquire(&self, direction: PipeDirection) {
        let mut inner = self.lock_inner();
        match direction {
            PipeDirection::Read => {
                inner.read_handles = inner.read_handles.saturating_add(1);
            }
            PipeDirection::Write => {
                inner.write_handles = inner.write_handles.saturating_add(1);
            }
        }
    }

    /// Close ONE handle of `direction`'s end.
    ///
    /// The peer only observes broken pipe / EOF when the last handle of that
    /// end goes, which is what makes a duplicated or inherited copy an
    /// independent reference.
    pub fn close(&self, direction: PipeDirection) {
        let mut inner = self.lock_inner();
        match direction {
            PipeDirection::Read => {
                inner.read_handles = inner.read_handles.saturating_sub(1);
                if inner.read_handles == 0 {
                    // No reader left: the queued bytes are unreachable, as on
                    // Windows.
                    inner.data.clear();
                }
            }
            PipeDirection::Write => {
                inner.write_handles = inner.write_handles.saturating_sub(1);
            }
        }
        drop(inner);
        self.wake.wake();
    }

    /// Whether the peer of `direction` has closed every handle of its end.
    #[must_use]
    pub fn is_peer_closed(&self, direction: PipeDirection) -> bool {
        let inner = self.lock_inner();
        match direction {
            PipeDirection::Read => inner.write_handles == 0,
            PipeDirection::Write => inner.read_handles == 0,
        }
    }

    /// Bytes currently queued and readable.
    #[must_use]
    pub fn available(&self) -> usize {
        self.lock_inner().data.len()
    }
}

/// A named object: the three kinds the SCM/RPC-free IPC surface shares.
#[derive(Debug, Clone)]
pub enum NamedObject {
    /// A named event (`CreateEvent*` / `OpenEvent*`).
    Event(Arc<EventObject>),
    /// A named semaphore, also the model for a named mutex (`maximum == 1`).
    Semaphore(Arc<SemaphoreObject>),
    /// A named section (`CreateFileMapping*` / `OpenFileMapping*`).
    Section(Arc<SharedSection>),
}

/// The process-wide registry of nameable objects and live pipes.
#[derive(Debug, Default)]
pub struct IpcRegistry {
    named: HashMap<String, NamedObject>,
    pipes: HashMap<u64, Arc<PipeObject>>,
    next_pipe: u64,
}

impl IpcRegistry {
    /// Create or find a named event. `true` in the second slot means the name
    /// already existed (the caller reports `ERROR_ALREADY_EXISTS`).
    pub fn create_event(
        &mut self,
        name: &str,
        manual_reset: bool,
        initial: bool,
    ) -> (Arc<EventObject>, bool) {
        let key = normalize_name(name);
        if let Some(NamedObject::Event(existing)) = self.named.get(&key) {
            return (Arc::clone(existing), true);
        }
        let object = Arc::new(EventObject::new(manual_reset, initial));
        self.named
            .insert(key, NamedObject::Event(Arc::clone(&object)));
        (object, false)
    }

    /// Look a named event up (`OpenEvent*`).
    #[must_use]
    pub fn open_event(&self, name: &str) -> Option<Arc<EventObject>> {
        match self.named.get(&normalize_name(name))? {
            NamedObject::Event(event) => Some(Arc::clone(event)),
            NamedObject::Semaphore(_) | NamedObject::Section(_) => None,
        }
    }

    /// Create or find a named semaphore (and, with `maximum == 1`, a mutex).
    pub fn create_semaphore(
        &mut self,
        name: &str,
        initial: i32,
        maximum: i32,
    ) -> (Arc<SemaphoreObject>, bool) {
        let key = normalize_name(name);
        if let Some(NamedObject::Semaphore(existing)) = self.named.get(&key) {
            return (Arc::clone(existing), true);
        }
        let object = Arc::new(SemaphoreObject::new(initial, maximum));
        self.named
            .insert(key, NamedObject::Semaphore(Arc::clone(&object)));
        (object, false)
    }

    /// Look a named semaphore (or named mutex) up.
    #[must_use]
    pub fn open_semaphore(&self, name: &str) -> Option<Arc<SemaphoreObject>> {
        match self.named.get(&normalize_name(name))? {
            NamedObject::Semaphore(semaphore) => Some(Arc::clone(semaphore)),
            NamedObject::Event(_) | NamedObject::Section(_) => None,
        }
    }

    /// Create or find a named section.
    ///
    /// # Errors
    /// The host refused a new section's backing pages.
    pub fn create_section(
        &mut self,
        name: &str,
        size: u64,
    ) -> Result<(Arc<SharedSection>, bool), CpuError> {
        let key = normalize_name(name);
        if let Some(NamedObject::Section(existing)) = self.named.get(&key) {
            return Ok((Arc::clone(existing), true));
        }
        let object = Arc::new(SharedSection::new(name, size)?);
        self.named
            .insert(key, NamedObject::Section(Arc::clone(&object)));
        Ok((object, false))
    }

    /// Look a named section up (`OpenFileMapping*`).
    #[must_use]
    pub fn open_section(&self, name: &str) -> Option<Arc<SharedSection>> {
        match self.named.get(&normalize_name(name))? {
            NamedObject::Section(section) => Some(Arc::clone(section)),
            NamedObject::Event(_) | NamedObject::Semaphore(_) => None,
        }
    }

    /// Create an anonymous pipe and return the shared ring.
    pub fn create_pipe(&mut self, capacity: usize) -> Arc<PipeObject> {
        self.next_pipe = self.next_pipe.saturating_add(1);
        let pipe = Arc::new(PipeObject::new(self.next_pipe, capacity));
        self.pipes.insert(self.next_pipe, Arc::clone(&pipe));
        pipe
    }

    /// Resolve a pipe by registry id — how an inherited handle travels.
    #[must_use]
    pub fn pipe(&self, id: u64) -> Option<Arc<PipeObject>> {
        self.pipes.get(&id).cloned()
    }
}

// ── Registry façades for the handlers ───────────────────────────────────────

/// Create or find a named event (see [`IpcRegistry::create_event`]).
pub fn create_named_event(
    name: &str,
    manual_reset: bool,
    initial: bool,
) -> (Arc<EventObject>, bool) {
    lock_registry().create_event(name, manual_reset, initial)
}

/// Open a named event by name.
#[must_use]
pub fn open_named_event(name: &str) -> Option<Arc<EventObject>> {
    lock_registry().open_event(name)
}

/// Create or find a named semaphore.
pub fn create_named_semaphore(
    name: &str,
    initial: i32,
    maximum: i32,
) -> (Arc<SemaphoreObject>, bool) {
    lock_registry().create_semaphore(name, initial, maximum)
}

/// Open a named semaphore by name.
#[must_use]
pub fn open_named_semaphore(name: &str) -> Option<Arc<SemaphoreObject>> {
    lock_registry().open_semaphore(name)
}

/// Create or find a named section.
///
/// # Errors
/// The host refused a new section's backing pages.
pub fn create_named_section(name: &str, size: u64) -> Result<(Arc<SharedSection>, bool), CpuError> {
    lock_registry().create_section(name, size)
}

/// Open a named section by name.
#[must_use]
pub fn open_named_section(name: &str) -> Option<Arc<SharedSection>> {
    lock_registry().open_section(name)
}

/// Create an anonymous pipe of `capacity` bytes.
pub fn create_pipe(capacity: usize) -> Arc<PipeObject> {
    lock_registry().create_pipe(capacity)
}

/// Resolve a pipe by registry id.
#[must_use]
pub fn pipe_by_id(id: u64) -> Option<Arc<PipeObject>> {
    lock_registry().pipe(id)
}

// ── Session-side handles ────────────────────────────────────────────────────

/// First handle value this session hands out for a pipe end / section.
///
/// Between the file-handle range (`0x6700_0001`) and the kernel-object range
/// (`0x7400_0004`), so the three tables stay disjoint by construction.
const FIRST_IPC_HANDLE: u64 = 0x0000_0000_6800_0001;

/// One end of a pipe, as this session's handle table sees it.
#[derive(Debug, Clone)]
pub struct PipeEnd {
    /// The shared ring both ends read/write.
    pub pipe: Arc<PipeObject>,
    /// Which end this handle is.
    pub direction: PipeDirection,
}

/// Access bits a section handle grants, and the two masks WIE models.
///
/// `SECTION_ALL_ACCESS` is what a writable section's `CreateFileMapping*`
/// handle carries; a read-only section (or a handle narrowed by
/// `DuplicateHandle`) carries the same set minus the two that can change the
/// section — `SECTION_MAP_WRITE` and `SECTION_EXTEND_SIZE`.
pub const SECTION_ALL_ACCESS: u32 = 0x000F_001F;
/// `SECTION_MAP_WRITE` — grants writable views.
pub const SECTION_MAP_WRITE: u32 = 0x0002;
/// `SECTION_EXTEND_SIZE` — grants growing the section.
pub const SECTION_EXTEND_SIZE: u32 = 0x0010;
/// What a handle to a read-only section grants.
pub const SECTION_READ_ACCESS: u32 =
    SECTION_ALL_ACCESS & !(SECTION_MAP_WRITE | SECTION_EXTEND_SIZE);

/// The access bits a `CreateFileMappingA/W` handle grants, from `flProtect`.
///
/// The page protection is the only thing that decides whether the resulting
/// handle can map the section writable, which is how a guest (and Chromium in
/// particular) tells a read-only shared-memory region from a writable one.
#[must_use]
pub fn section_access_for_protect(fl_protect: u32) -> u32 {
    // PAGE_READWRITE, PAGE_WRITECOPY, PAGE_EXECUTE_READWRITE,
    // PAGE_EXECUTE_WRITECOPY.
    const WRITABLE: [u32; 4] = [0x04, 0x08, 0x40, 0x80];
    if WRITABLE.contains(&(fl_protect & 0xFF)) {
        SECTION_ALL_ACCESS
    } else {
        SECTION_READ_ACCESS
    }
}

/// Whether a handle granting `granted` may be duplicated for `desired`.
///
/// `DuplicateHandle` treats a zero `dwDesiredAccess` as "same access" and
/// fails with `ERROR_ACCESS_DENIED` when any requested bit is not granted.
#[must_use]
pub fn section_grants(granted: u32, desired: u32) -> bool {
    desired == 0 || (desired & !granted) == 0
}

/// A section handle: the shared section plus the access bits it grants.
#[derive(Debug, Clone)]
pub struct SectionHandle {
    /// The section the handle names.
    pub section: Arc<SharedSection>,
    /// Access bits this handle grants (`SECTION_*`).
    pub access: u32,
}

/// An object a parent hands to a child through `bInheritHandles`.
///
/// The handle value travels with it: Windows keeps the parent's handle value
/// valid in the child, and guests depend on that (a child's argv often carries
/// the number). Applying the list in the child re-creates the entry under that
/// exact value and bumps the child's allocator past it.
#[derive(Debug, Clone)]
pub enum InheritedHandle {
    /// A pipe end (`CreatePipe`).
    PipeEnd {
        /// Handle value the parent used and the child must keep.
        handle: u64,
        /// Shared ring.
        pipe: Arc<PipeObject>,
        /// Which end.
        direction: PipeDirection,
    },
    /// A named or anonymous event.
    Event {
        /// Handle value to preserve.
        handle: u64,
        /// Shared event object.
        object: Arc<EventObject>,
    },
    /// A semaphore or mutex.
    Semaphore {
        /// Handle value to preserve.
        handle: u64,
        /// Shared semaphore object.
        object: Arc<SemaphoreObject>,
    },
    /// A file-mapping section.
    Section {
        /// Handle value to preserve.
        handle: u64,
        /// Shared section.
        section: Arc<SharedSection>,
        /// Access bits the parent's handle granted, kept so the child's handle
        /// answers `DuplicateHandle` the way the parent's did.
        access: u32,
    },
    /// A process object (`OpenProcess`, `DuplicateHandle`). Crashpad hands its
    /// handler the client's own process handle this way.
    Process {
        /// Handle value to preserve.
        handle: u64,
        /// Shared process object.
        object: Arc<ProcessObject>,
    },
    /// One end of a named pipe.
    ///
    /// Named-pipe instances live in the process-wide namespace
    /// ([`crate::kernel32::os_floor`]), so only the instance id travels: the
    /// child's handle and the parent's reach one pipe because both resolve the
    /// id in the same table, which is what makes a Mojo channel's two ends one
    /// conversation across two sessions.
    NamedPipe {
        /// Handle value to preserve.
        handle: u64,
        /// Namespace-wide instance id.
        instance: u64,
        /// Whether this is the `CreateNamedPipeW` end (`false` = the
        /// `CreateFileW` client end).
        server_end: bool,
        /// `PIPE_NOWAIT` as the parent had it.
        nowait: bool,
        /// `PIPE_READMODE_*` as the parent had it.
        read_mode_byte: bool,
    },
}

impl InheritedHandle {
    /// The handle value the child has to use.
    #[must_use]
    pub fn handle(&self) -> u64 {
        match self {
            Self::PipeEnd { handle, .. }
            | Self::Event { handle, .. }
            | Self::Semaphore { handle, .. }
            | Self::Section { handle, .. }
            | Self::Process { handle, .. }
            | Self::NamedPipe { handle, .. } => *handle,
        }
    }
}

/// Per-session IPC handle table: the pipe ends, section handles, the
/// inheritable set, and the `STARTF_USESTDHANDLES` override.
/// What `STARTUPINFO` carries for the child's standard and CRT files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpawnStdio {
    /// `hStdInput`/`hStdOutput`/`hStdError` when `STARTF_USESTDHANDLES` is set.
    pub std_handles: Option<[u64; 3]>,
    /// The `lpReserved2` block, by which one CRT hands its open file
    /// descriptors to the next: node's IPC channel is descriptor 3 of a child.
    pub crt_files: Vec<u8>,
}

#[derive(Debug)]
pub struct IpcState {
    /// Pipe ends this session owns, by handle.
    pub pipe_ends: HashMap<u64, PipeEnd>,
    /// Section handles this session owns (named sections only).
    pub sections: HashMap<u64, SectionHandle>,
    /// Handles marked `HANDLE_FLAG_INHERIT`.
    pub inheritable: HashSet<u64>,
    /// Std handles redirected by `SetStdHandle` / inherited through
    /// `STARTUPINFO.hStdInput`/`hStdOutput`/`hStdError`; index 0/1/2.
    pub std_handles: [Option<u64>; 3],
    /// [`SpawnStdio::crt_files`] this process was started with.
    pub(crate) crt_files: Vec<u8>,
    /// Guest copy of `crt_files`, made by the first `GetStartupInfo`.
    pub(crate) crt_files_va: Option<u64>,
    /// Threads blocked in a synchronous pipe read or write, by TID, which is
    /// what `CancelSynchronousIo` looks through.
    pub blocked_io: HashMap<u32, BlockedPipeIo>,
    next_handle: u64,
}

/// A synchronous pipe operation a guest thread is blocked in.
#[derive(Debug)]
pub struct BlockedPipeIo {
    /// The pipe whose queue the thread is parked on.
    pub pipe: Arc<PipeObject>,
    /// `CancelSynchronousIo` asked for the operation to end.
    pub cancelled: bool,
}

impl Default for IpcState {
    fn default() -> Self {
        Self {
            pipe_ends: HashMap::new(),
            sections: HashMap::new(),
            inheritable: HashSet::new(),
            std_handles: [None; 3],
            crt_files: Vec::new(),
            crt_files_va: None,
            blocked_io: HashMap::new(),
            next_handle: FIRST_IPC_HANDLE,
        }
    }
}

impl IpcState {
    fn alloc_handle(&mut self) -> u64 {
        let handle = self.next_handle;
        self.next_handle = handle.saturating_add(1);
        handle
    }

    /// Register a pipe end under a fresh handle.
    pub fn open_pipe_end(&mut self, pipe: Arc<PipeObject>, direction: PipeDirection) -> u64 {
        let handle = self.alloc_handle();
        // Every handle counts on its end: a `DuplicateHandle` copy or an
        // inherited end is one more reference, and the peer only sees EOF /
        // broken pipe when the last one closes.
        pipe.acquire(direction);
        self.pipe_ends.insert(handle, PipeEnd { pipe, direction });
        handle
    }

    /// Register a pipe end under a chosen handle (inheritance keeps values).
    pub fn insert_pipe_end(&mut self, handle: u64, end: PipeEnd) {
        if handle >= self.next_handle {
            self.next_handle = handle.saturating_add(1);
        }
        end.pipe.acquire(end.direction);
        self.pipe_ends.insert(handle, end);
    }

    /// The pipe end a handle names, if any.
    #[must_use]
    pub fn pipe_end(&self, handle: u64) -> Option<PipeEnd> {
        self.pipe_ends.get(&handle).cloned()
    }

    /// Whether `handle` is a pipe end this session owns.
    #[must_use]
    pub fn is_pipe_handle(&self, handle: u64) -> bool {
        self.pipe_ends.contains_key(&handle)
    }

    /// Close a pipe end, telling the shared ring which side went away.
    pub fn close_pipe_end(&mut self, handle: u64) -> Option<PipeEnd> {
        let end = self.pipe_ends.remove(&handle)?;
        end.pipe.close(end.direction);
        Some(end)
    }

    /// Close every pipe end this session owns.
    pub(crate) fn close_all_pipe_ends(&mut self) {
        for (_, end) in self.pipe_ends.drain() {
            end.pipe.close(end.direction);
        }
    }

    /// Register a section under a fresh handle, granting `access`.
    pub fn open_section(&mut self, section: Arc<SharedSection>, access: u32) -> u64 {
        let handle = self.alloc_handle();
        self.sections
            .insert(handle, SectionHandle { section, access });
        handle
    }

    /// Register a section handle under a chosen handle (inheritance).
    pub fn insert_section(&mut self, handle: u64, entry: SectionHandle) {
        if handle >= self.next_handle {
            self.next_handle = handle.saturating_add(1);
        }
        self.sections.insert(handle, entry);
    }

    /// The section a handle names, if any.
    #[must_use]
    pub fn section(&self, handle: u64) -> Option<Arc<SharedSection>> {
        self.sections
            .get(&handle)
            .map(|entry| Arc::clone(&entry.section))
    }

    /// The section handle a handle value names, with the access it grants.
    #[must_use]
    pub fn section_handle(&self, handle: u64) -> Option<&SectionHandle> {
        self.sections.get(&handle)
    }

    /// Close a section handle; `false` if the value named no section.
    pub fn remove_section(&mut self, handle: u64) -> bool {
        self.sections.remove(&handle).is_some()
    }

    /// Set or clear `HANDLE_FLAG_INHERIT` for a handle.
    pub fn set_inheritable(&mut self, handle: u64, inherit: bool) {
        if inherit {
            self.inheritable.insert(handle);
        } else {
            self.inheritable.remove(&handle);
        }
    }

    /// Whether a handle may be inherited by a child process.
    #[must_use]
    pub fn is_inheritable(&self, handle: u64) -> bool {
        self.inheritable.contains(&handle)
    }

    /// Std handle override for `id` (`0` stdin, `1` stdout, `2` stderr).
    #[must_use]
    pub fn std_handle(&self, id: u32) -> Option<u64> {
        let index = match id {
            crate::kernel32::STD_INPUT_HANDLE_ID => 0,
            crate::kernel32::STD_OUTPUT_HANDLE_ID => 1,
            crate::kernel32::STD_ERROR_HANDLE_ID => 2,
            _ => return None,
        };
        self.std_handles.get(index).copied().flatten()
    }

    /// Redirect a std handle (`SetStdHandle`); `None` restores the console.
    pub fn set_std_handle(&mut self, id: u32, handle: Option<u64>) {
        let index = match id {
            crate::kernel32::STD_INPUT_HANDLE_ID => 0,
            crate::kernel32::STD_OUTPUT_HANDLE_ID => 1,
            crate::kernel32::STD_ERROR_HANDLE_ID => 2,
            _ => return,
        };
        if let Some(slot) = self.std_handles.get_mut(index) {
            *slot = handle;
        }
    }

    /// Inheritable objects as the child needs them, in handle order.
    #[must_use]
    pub fn inherited_handles(&self, sync: &SyncState) -> Vec<InheritedHandle> {
        let mut inherited: Vec<InheritedHandle> = Vec::new();
        for (&handle, end) in &self.pipe_ends {
            if !self.is_inheritable(handle) {
                continue;
            }
            inherited.push(InheritedHandle::PipeEnd {
                handle,
                pipe: Arc::clone(&end.pipe),
                direction: end.direction,
            });
        }
        for (&handle, entry) in &self.sections {
            if !self.is_inheritable(handle) {
                continue;
            }
            inherited.push(InheritedHandle::Section {
                handle,
                section: Arc::clone(&entry.section),
                access: entry.access,
            });
        }
        for handle in &self.inheritable {
            match sync.object(*handle) {
                Some(crate::KernelObject::Event(event)) => {
                    inherited.push(InheritedHandle::Event {
                        handle: *handle,
                        object: Arc::clone(event),
                    });
                }
                Some(crate::KernelObject::Semaphore(semaphore)) => {
                    inherited.push(InheritedHandle::Semaphore {
                        handle: *handle,
                        object: Arc::clone(semaphore),
                    });
                }
                Some(crate::KernelObject::Process(process)) => {
                    inherited.push(InheritedHandle::Process {
                        handle: *handle,
                        object: Arc::clone(process),
                    });
                }
                _ => {}
            }
        }
        inherited.sort_by_key(InheritedHandle::handle);
        inherited
    }

    /// Apply an inherited list in a child session: same objects, same handle
    /// values.
    pub fn apply_inherited(&mut self, sync: &mut SyncState, inherited: &[InheritedHandle]) {
        for entry in inherited {
            match entry {
                InheritedHandle::PipeEnd {
                    handle,
                    pipe,
                    direction,
                } => self.insert_pipe_end(
                    *handle,
                    PipeEnd {
                        pipe: Arc::clone(pipe),
                        direction: *direction,
                    },
                ),
                InheritedHandle::Event { handle, object } => {
                    sync.insert_event(*handle, Arc::clone(object));
                    self.inheritable.insert(*handle);
                }
                InheritedHandle::Semaphore { handle, object } => {
                    sync.insert_semaphore(*handle, Arc::clone(object));
                    self.inheritable.insert(*handle);
                }
                InheritedHandle::Process { handle, object } => {
                    sync.insert_process(*handle, Arc::clone(object));
                    self.inheritable.insert(*handle);
                }
                InheritedHandle::Section {
                    handle,
                    section,
                    access,
                } => {
                    self.insert_section(
                        *handle,
                        SectionHandle {
                            section: Arc::clone(section),
                            access: *access,
                        },
                    );
                    self.inheritable.insert(*handle);
                }
                // Named-pipe ends belong to the other IPC table: the instance
                // is in the process-wide pipe namespace, so
                // `OsFloorState::apply_inherited_pipe_ends` re-registers them
                // (both are called from `port::apply_inherited_spawn`).
                InheritedHandle::NamedPipe { .. } => {}
            }
        }
    }

    /// Redirect stdin/stdout/stderr to the handles `STARTUPINFO` carried.
    pub fn apply_std_handles(&mut self, handles: [u64; 3]) {
        for (index, handle) in handles.iter().enumerate() {
            if let Some(slot) = self.std_handles.get_mut(index) {
                *slot = if *handle == 0 { None } else { Some(*handle) };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique(prefix: &str) -> String {
        format!("wie-ipc-test-{prefix}-{}", std::process::id())
    }

    /// Two sessions naming one object must reach one object, and signal state
    /// must be common — that is the whole point of the registry.
    #[test]
    fn ipc_named_event_is_shared_between_sessions() {
        let name = unique("event");
        let (parent_event, existed) = create_named_event(&name, true, false);
        assert!(!existed, "first creation is fresh");
        let (child_event, existed_again) = create_named_event(&name, true, false);
        assert!(
            existed_again,
            "second creation reports ERROR_ALREADY_EXISTS"
        );
        assert!(!child_event.is_signaled(), "starts un-signaled");
        parent_event.set();
        assert!(
            child_event.is_signaled(),
            "the child's handle is the parent's object"
        );
    }

    /// A name reached through a manager path prefix is the same name.
    #[test]
    fn ipc_name_normalization_folds_manager_prefixes() {
        assert_eq!(normalize_name(r"\BaseNamedObjects\MyEvent"), "myevent");
        assert_eq!(normalize_name(r"Global\MyEvent"), "myevent");
        assert_eq!(normalize_name(r"Local\MYEVENT"), "myevent");
        assert_eq!(normalize_name(r"\MyEvent"), "myevent");
    }

    /// A pipe carries bytes from the write end to the read end, and closing the
    /// LAST write-end handle turns the read end into EOF.
    #[test]
    fn ipc_pipe_ring_carries_bytes_and_reports_eof() {
        let pipe = create_pipe(64);
        pipe.acquire(PipeDirection::Read);
        pipe.acquire(PipeDirection::Write);
        assert_eq!(pipe.write(b"hello child"), Some(11));
        let mut buffer = [0_u8; 16];
        assert_eq!(pipe.read(&mut buffer), PipeRead::Data(11));
        assert_eq!(&buffer[..11], b"hello child");
        assert_eq!(pipe.read(&mut buffer), PipeRead::Empty);
        pipe.close(PipeDirection::Write);
        assert_eq!(pipe.read(&mut buffer), PipeRead::Closed);
    }

    /// A second handle over one end keeps the pipe alive when the first closes:
    /// that is `DuplicateHandle` on a pipe end, and every guest that captures a
    /// child's output and then closes its own copy of the write end.
    #[test]
    fn a_duplicated_pipe_end_survives_the_original_close() {
        let pipe = create_pipe(64);
        pipe.acquire(PipeDirection::Read);
        pipe.acquire(PipeDirection::Write);
        // The copy: one more handle on the same end.
        pipe.acquire(PipeDirection::Write);
        pipe.close(PipeDirection::Write);
        assert!(
            !pipe.is_peer_closed(PipeDirection::Write),
            "the surviving copy still counts"
        );
        assert_eq!(pipe.write(b"still here"), Some(10));
        let mut buffer = [0_u8; 16];
        assert_eq!(pipe.read(&mut buffer), PipeRead::Data(10));
        pipe.close(PipeDirection::Write);
        assert_eq!(
            pipe.read(&mut buffer),
            PipeRead::Closed,
            "the last handle closing is what the reader sees"
        );
    }

    /// A section's bytes are visible to another session's read.
    #[test]
    fn ipc_section_round_trips_bytes() {
        let (section, existed) = create_named_section(&unique("section"), 32).expect("section");
        assert!(!existed);
        section.write_range(4, b"shared");
        assert_eq!(section.read_range(4, 6), b"shared".to_vec());
        assert_eq!(section.size(), 32);
    }

    /// Host access to the section is clipped to its own size, not to the whole
    /// host allocation (which is rounded up to the 64 KiB view granularity).
    #[test]
    fn section_ranges_stop_at_the_guest_size() {
        let (section, _) = create_named_section(&unique("clipped"), 32).expect("section");
        assert_eq!(section.read_range(30, 8), vec![0_u8; 2]);
        section.write_range(31, &[0xAB; 8]);
        assert_eq!(section.read_range(31, 1), vec![0xAB]);
        assert!(section.read_range(32, 4).is_empty());
    }
}
