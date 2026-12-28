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
//!    [`KernelObject`] of its own (an `Arc` clone and a few flags). No handle values, no borrows: the description outlives the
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

use crate::ipc::section_grants;
use crate::state::WinApiState;
use crate::sync_obj::KernelObject;

/// Win32 `ERROR_ACCESS_DENIED` — the handle's granted rights do not cover the
/// requested access.
const ERROR_ACCESS_DENIED: u32 = 5;
/// Win32 `ERROR_NOT_SUPPORTED` — this object kind cannot cross a session
/// boundary in WIE.
pub const ERROR_NOT_SUPPORTED: u32 = 50;

/// The object `handle` names in this session, for a handle in another one.
///
/// # Errors
///
/// [`crate::kernel32::ERROR_INVALID_HANDLE`] when the table does not know the
/// value, and [`ERROR_NOT_SUPPORTED`] for a kind that cannot cross a session
/// boundary (std pseudo-handles, files with no host file, completion ports, …).
pub fn describe(state: &mut WinApiState, handle: u64) -> Result<KernelObject, u32> {
    let Some(object) = state.kernel.sync.object(handle) else {
        return Err(if std_handle(handle) {
            not_supported(handle)
        } else {
            crate::kernel32::ERROR_INVALID_HANDLE
        });
    };
    let mut copy = object
        .for_other_process()
        .ok_or_else(|| not_supported(handle))?;
    move_delete_on_close(state, handle, &mut copy);
    Ok(copy)
}

/// The object `handle` names, for a second handle in the same session.
pub(crate) fn describe_here(state: &mut WinApiState, handle: u64) -> Result<KernelObject, u32> {
    let mut copy = match state.kernel.sync.object(handle) {
        // A file is associated with a port by the port's handle value.
        Some(KernelObject::Port(_)) => return Err(not_supported(handle)),
        Some(object) => object.for_new_handle(),
        None => return Err(crate::kernel32::ERROR_INVALID_HANDLE),
    };
    move_delete_on_close(state, handle, &mut copy);
    Ok(copy)
}

/// The file goes when its last handle closes. The copy normally outlives its
/// source, so the duty moves with it.
fn move_delete_on_close(state: &mut WinApiState, handle: u64, copy: &mut KernelObject) {
    if let KernelObject::File(copy) = copy
        && let Some(source) = state.kernel.sync.file_mut(handle)
    {
        copy.delete_on_close = std::mem::take(&mut source.delete_on_close);
    }
}

/// Log and answer [`ERROR_NOT_SUPPORTED`] for a kind that cannot cross.
fn not_supported(handle: u64) -> u32 {
    tracing::debug!(handle, "DuplicateHandle: object kind not supported");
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

/// Insert `object` into this session's table under a value it allocates.
///
/// `desired_access` follows `DuplicateHandle`: `0` (and `DUPLICATE_SAME_ACCESS`)
/// means "what the source granted", and a section that does not grant every
/// requested bit is refused with [`ERROR_ACCESS_DENIED`] rather than carrying
/// narrower rights than the guest asked for. That refusal is how Chromium tells
/// a read-only shared-memory region from a writable one. `inherit` marks the new
/// handle `HANDLE_FLAG_INHERIT`, so a child of the *target* receives it too.
///
/// # Errors
///
/// [`ERROR_ACCESS_DENIED`] for a section access the source handle does not
/// grant.
pub fn insert(
    state: &mut WinApiState,
    mut object: KernelObject,
    desired_access: u32,
    inherit: bool,
) -> Result<u64, u32> {
    if desired_access != 0 {
        match &mut object {
            KernelObject::Section(entry) => {
                let desired_access = crate::ipc::map_generic_section_access(desired_access);
                if !section_grants(entry.access, desired_access) {
                    return Err(ERROR_ACCESS_DENIED);
                }
                entry.access = desired_access;
            }
            KernelObject::File(file) => {
                file.granted_access = crate::kernel32::file_io::granted_file_access(desired_access);
            }
            _ => {}
        }
    }
    let handle = state.kernel.sync.insert(object);
    state.kernel.sync.set_inheritable(handle, inherit);
    Ok(handle)
}

/// Close `handle` in this session (`DUPLICATE_CLOSE_SOURCE`'s source side).
///
/// Runs in the SOURCE session, whichever process that is; `false` when the
/// value named nothing (which the caller reports, but does not fail the
/// duplication over — Windows closes the source regardless of the outcome).
pub fn close_source(state: &mut WinApiState, handle: u64) -> bool {
    crate::handle_table::close(None, state, handle)
}
