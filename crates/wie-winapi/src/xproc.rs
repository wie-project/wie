//! Cross-process `DuplicateHandle`: an object described independently of the
//! session that holds it.
//!
//! # Why the description exists at all
//!
//! A handle is per-session state — a key into one session's tables — while the
//! *object* it names may already be process-wide: an event a parent created and
//! a child waits on is one `Arc<EventObject>` in [`crate::ipc`]'s registry, a
//! section is one `Arc<SharedSection>`, a named-pipe end is one namespace
//! instance. `DuplicateHandle(hSourceProcess, …)` with a source or target in
//! *another* session therefore comes down to two steps that never need two
//! session handle tables at once:
//!
//! 1. [`describe`] — read the source session's table and produce a
//!    [`Duplicable`], an owned description of the object (an `Arc` clone and a
//!    few flags). No handle values, no borrows: the description outlives the
//!    lock on the session it came from.
//! 2. [`insert`] — put that description into the target session's table under a
//!    value **that session** allocates.
//!
//! The two calls take two different session locks, one after the other, never
//! nested — which is what keeps a parent and a child that duplicate into each
//! other from deadlocking. The lock discipline itself lives in `wie-runtime`
//! (`session/xproc.rs`), because only the runtime can drop the caller's
//! `WinApiState` lock to reach the peer; this module is deliberately lock-free
//! and takes `&mut WinApiState` like any other handler-shaped primitive.
//!
//! # What can cross a session boundary
//!
//! Named-pipe ends, file-mapping sections, events, semaphores (a mutex is the
//! binary semaphore this crate models), process / thread handles, and open
//! files with a host file behind them. Those are the kinds Chromium's Mojo
//! broker and its sandbox code pass between the browser and its children.
//! Anything else — a console pseudo-handle, a registry key, a completion port —
//! is **not** silently
//! approximated: [`describe`] answers [`ERROR_NOT_SUPPORTED`], the handler
//! turns that into `FALSE`, and the guest sees Windows' own "cannot duplicate
//! that" rather than a handle that resolves to the wrong thing.
//!
//! A duplicated *file* handle meets its source in the host file: the source's
//! buffered bytes are written out and both handles stream from the host from
//! then on, so each sees what the other writes. The file *pointer* is not
//! shared, which Windows does; Chromium passes explicit offsets.

use std::sync::Arc;

use crate::ipc::{PipeEnd, SectionHandle, section_grants};
use crate::kernel32::os_floor::NamedPipeTicket;
use crate::state::{OpenGuestFile, WinApiState};
use crate::sync_obj::{
    EventObject, KernelHandle, KernelObject, ProcessObject, SemaphoreObject, ThreadObject,
};

/// Win32 `ERROR_ACCESS_DENIED` — the handle's granted rights do not cover the
/// requested access.
const ERROR_ACCESS_DENIED: u32 = 5;
/// Win32 `ERROR_NOT_SUPPORTED` — this object kind cannot cross a session
/// boundary in WIE.
pub const ERROR_NOT_SUPPORTED: u32 = 50;

/// One object, described without reference to the handle table it lives in.
///
/// Every variant owns or `Arc`-shares the object itself, so a description
/// survives the release of the lock on the session it was taken from, and
/// inserting it somewhere else shares state rather than copying it — the same
/// rule the inheritance path follows.
#[derive(Debug, Clone)]
pub enum Duplicable {
    /// An anonymous pipe end (`CreatePipe`).
    PipeEnd(PipeEnd),
    /// A named-pipe end (server or client) of a namespace instance.
    NamedPipe(NamedPipeTicket),
    /// A file-mapping section, with the access the source handle granted.
    Section(SectionHandle),
    /// An event (`CreateEvent*` / `OpenEvent*`).
    Event(Arc<EventObject>),
    /// A semaphore or the binary semaphore this crate models a mutex as.
    Semaphore(Arc<SemaphoreObject>),
    /// A child-process object.
    Process(Arc<ProcessObject>),
    /// A thread object.
    Thread(Arc<ThreadObject>),
    /// An open file, already switched to streaming from its host file.
    File(Box<OpenGuestFile>),
}

/// Describe the object `handle` names in this session.
///
/// The lookup order matches `DuplicateHandle`'s own: the IPC table first (pipe
/// ends and sections), then the OS floor's named-pipe ends, then kernel
/// objects. The tables are disjoint by construction — their allocators start in
/// different ranges — so the order decides nothing but which `Arc` is found.
///
/// # Errors
///
/// [`crate::kernel32::ERROR_INVALID_HANDLE`] when no table knows the value, and
/// [`ERROR_NOT_SUPPORTED`] for a kind that cannot cross a session boundary
/// (std pseudo-handles, files with no host file, completion ports, jobs, …).
pub fn describe(state: &mut WinApiState, handle: u64) -> Result<Duplicable, u32> {
    if let Some(end) = state.ipc().pipe_end(handle) {
        return Ok(Duplicable::PipeEnd(end));
    }
    if let Some(entry) = state.ipc().section_handle(handle).cloned() {
        return Ok(Duplicable::Section(entry));
    }
    if let Some(ticket) = crate::kernel32::os_floor::export_pipe_end(state, handle) {
        return Ok(Duplicable::NamedPipe(ticket));
    }
    match state.kernel.sync.objects.get(&KernelHandle::from(handle)) {
        Some(KernelObject::Event(event)) => Ok(Duplicable::Event(Arc::clone(event))),
        Some(KernelObject::Semaphore(semaphore)) => {
            Ok(Duplicable::Semaphore(Arc::clone(semaphore)))
        }
        Some(KernelObject::Process(process)) => Ok(Duplicable::Process(Arc::clone(process))),
        Some(KernelObject::Thread(thread)) => Ok(Duplicable::Thread(Arc::clone(thread))),
        Some(KernelObject::FileMapping(_)) | Some(KernelObject::DirectoryWatch(_)) => {
            Err(not_supported(handle, "kernel object kind"))
        }
        None => {
            if std_handle(handle) {
                return Err(not_supported(handle, "console std handle"));
            }
            describe_file(state, handle)
        }
    }
}

/// Describe an open file, moving its contents to the host file first so the
/// two handles share them.
fn describe_file(state: &mut WinApiState, handle: u64) -> Result<Duplicable, u32> {
    crate::kernel32::file_io::persist_open_file_to_host(state, handle);
    let Some(file) = state.file_io.open_files.get_mut(&handle) else {
        return Err(crate::kernel32::ERROR_INVALID_HANDLE);
    };
    let has_host_file = file
        .host_path
        .as_deref()
        .is_some_and(std::path::Path::exists);
    if !file.null_device && (!has_host_file || file.host_dirty) {
        return Err(not_supported(handle, "file without a usable host file"));
    }
    // A handle in the in-guest size/cursor table must stay buffered: dropping
    // it from that table needs the source's engine, which is not here.
    if !file.null_device && file.guest_slot_index.is_none() {
        file.bytes = Vec::new();
        file.streaming = true;
    }
    let mut copy = file.clone();
    if !copy.null_device {
        copy.bytes = Vec::new();
        copy.streaming = true;
    }
    copy.guest_slot_index = None;
    // Unlink when the last handle closes: the receiver normally outlives the
    // sender's, so the duty moves with the copy.
    file.delete_on_close = false;
    Ok(Duplicable::File(Box::new(copy)))
}

/// Log and answer [`ERROR_NOT_SUPPORTED`] for a kind that cannot cross.
fn not_supported(handle: u64, kind: &str) -> u32 {
    tracing::debug!(
        handle,
        kind,
        "DuplicateHandle across processes: object kind not supported"
    );
    ERROR_NOT_SUPPORTED
}

/// Whether `handle` is one of this crate's console std handles.
///
/// A std handle is answered by aliasing rather than by a table copy (see
/// `handle_duplicate_handle`), which a second session's table cannot express —
/// the console is one host terminal, not one per session.
fn std_handle(handle: u64) -> bool {
    matches!(
        handle,
        crate::kernel32::FAKE_STDIN_HANDLE
            | crate::kernel32::FAKE_STDOUT_HANDLE
            | crate::kernel32::FAKE_STDERR_HANDLE
    )
}

/// Insert `object` into this session's tables under a value it allocates.
///
/// `desired_access` follows `DuplicateHandle`: `0` (and `DUPLICATE_SAME_ACCESS`)
/// means "what the source granted", and a section that does not grant every
/// requested bit is refused with [`ERROR_ACCESS_DENIED`] rather than carrying
/// narrower rights than the guest asked for. `inherit` marks the new handle
/// `HANDLE_FLAG_INHERIT`, so a child of the *target* receives it too.
///
/// # Errors
///
/// [`ERROR_ACCESS_DENIED`] for a section access the source handle does not
/// grant.
pub fn insert(
    state: &mut WinApiState,
    object: &Duplicable,
    desired_access: u32,
    inherit: bool,
) -> Result<u64, u32> {
    let handle = match object {
        Duplicable::PipeEnd(end) => state
            .ipc()
            .open_pipe_end(Arc::clone(&end.pipe), end.direction),
        Duplicable::NamedPipe(ticket) => crate::kernel32::os_floor::import_pipe_end(state, *ticket),
        Duplicable::Section(entry) => {
            if !section_grants(entry.access, desired_access) {
                return Err(ERROR_ACCESS_DENIED);
            }
            let access = if desired_access == 0 {
                entry.access
            } else {
                desired_access
            };
            state.ipc().open_section(Arc::clone(&entry.section), access)
        }
        Duplicable::Event(event) => state.kernel.sync.register_event_object(Arc::clone(event)).0,
        Duplicable::Semaphore(semaphore) => {
            state
                .kernel
                .sync
                .register_semaphore_object(Arc::clone(semaphore))
                .0
        }
        Duplicable::Process(process) => state
            .kernel
            .sync
            .register_process_object(Arc::clone(process)),
        Duplicable::Thread(thread) => state.kernel.sync.register_thread_object(Arc::clone(thread)),
        Duplicable::File(file) => {
            let handle = state.file_io.next_file_handle.as_u64();
            state.file_io.next_file_handle = crate::FileHandle::from(handle.wrapping_add(1));
            let mut file = OpenGuestFile::clone(file);
            file.handle = handle;
            if desired_access != 0 {
                file.granted_access = crate::kernel32::file_io::granted_file_access(desired_access);
            }
            state.file_io.open_files.insert(handle, file);
            handle
        }
    };
    state.ipc().set_inheritable(handle, inherit);
    Ok(handle)
}

/// Close `handle` in this session (`DUPLICATE_CLOSE_SOURCE`'s source side).
///
/// Runs in the SOURCE session, whichever process that is; `false` when the
/// value named nothing (which the caller reports, but does not fail the
/// duplication over — Windows closes the source regardless of the outcome).
pub fn close_source(state: &mut WinApiState, handle: u64) -> bool {
    if state.ipc().close_pipe_end(handle).is_some() {
        return true;
    }
    if state.ipc().remove_section(handle) {
        return true;
    }
    if crate::kernel32::os_floor::close_pipe_end(state, handle) {
        return true;
    }
    if state.file_io.open_files.remove(&handle).is_some() {
        state.file_io.dir_scans.remove(&handle);
        state.file_io.cached_streams.remove(&handle);
        return true;
    }
    state
        .kernel
        .sync
        .objects
        .remove(&KernelHandle::from(handle))
        .is_some()
}
