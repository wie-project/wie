//! Cross-process `KERNEL32` surface: handle inheritance, anonymous pipes,
//! named sections, and the named sync objects a parent and child share.
//!
//! Everything here is the *handler* half of `crate::ipc` (the process-wide
//! registry of live objects). The handlers only decide which object a call
//! names and how the answer reaches the guest; the object identity lives in
//! the registry so a name or an inherited handle resolves to the same `Arc`
//! in every session.
//!
//! # Blocking
//!
//! A pipe read with nothing queued and a pipe write with no room park the host
//! thread and re-enter the handler with its original arguments, exactly as
//! `kernel32::os_floor`'s named pipes do — the `WinApiState` lock is never held
//! across a blocking wait.

use super::{
    ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_INVALID_HANDLE,
    ERROR_INVALID_PARAMETER, ERROR_NOT_ENOUGH_MEMORY, FAKE_STDERR_HANDLE, FAKE_STDIN_HANDLE,
    FAKE_STDOUT_HANDLE, HandlerContext, INVALID_HANDLE_VALUE, PAGE_READWRITE, Result,
    WinApiHandlerResult, ret_u64, write_guest_u32, write_guest_u64,
};
use crate::guest_string::read_arg_string;
use crate::ipc::{
    BlockedPipeIo, DEFAULT_PIPE_CAPACITY, PipeDirection, PipeObject, PipeRead, SharedSection,
};
use crate::pthread::PtPark;

use anyhow::Context;

/// `HANDLE_FLAG_INHERIT` (handleapi.h) — the child process inherits the handle.
const HANDLE_FLAG_INHERIT: u32 = 0x1;
/// `HANDLE_FLAG_PROTECT_FROM_CLOSE` (handleapi.h) — `CloseHandle` fails on it.
const HANDLE_FLAG_PROTECT_FROM_CLOSE: u32 = 0x2;

/// Win32 `ERROR_BROKEN_PIPE` — the peer closed the other end.
const ERROR_BROKEN_PIPE: u32 = 109;
/// Win32 `ERROR_OPERATION_ABORTED` — `CancelSynchronousIo` ended the call.
pub(crate) const ERROR_OPERATION_ABORTED: u32 = 995;
/// Win32 `ERROR_NOT_FOUND` — the thread had no synchronous I/O to cancel.
const ERROR_NOT_FOUND: u32 = 1168;

/// `bInheritHandle` offset inside Win64 `SECURITY_ATTRIBUTES`.
///
/// `DWORD nLength` @0, pad @4, `LPVOID lpSecurityDescriptor` @8, `BOOL
/// bInheritHandle` @16.
const SECURITY_ATTRIBUTES_INHERIT_OFFSET: u64 = 16;

/// Read `bInheritHandle` out of a guest `SECURITY_ATTRIBUTES*`.
///
/// A null or unreadable structure is the documented "not inheritable" default
/// rather than an error: callers pass `NULL` for the common case.
pub(crate) fn security_attributes_inherit(engine: &mut dyn wie_cpu::CpuEngine, sa_va: u64) -> bool {
    if sa_va == 0 {
        return false;
    }
    let mut raw = [0_u8; 4];
    if engine
        .mem_read(
            sa_va.saturating_add(SECURITY_ATTRIBUTES_INHERIT_OFFSET),
            &mut raw,
        )
        .is_err()
    {
        return false;
    }
    u32::from_le_bytes(raw) != 0
}

fn low_u32(raw: u64, what: &str) -> Result<u32> {
    u32::try_from(raw & 0xffff_ffff).with_context(|| format!("{what} does not fit u32"))
}

fn as_i32(raw: u64) -> i32 {
    i32::from_le_bytes(low_u32(raw, "count").unwrap_or(0).to_le_bytes())
}

/// Handles `KERNEL32.dll!CreatePipe`.
///
/// Both ends are registered in this session's IPC table over one shared ring.
/// `SECURITY_ATTRIBUTES.bInheritHandle` marks them inheritable, which is what
/// lets `CreateProcessW(bInheritHandles = TRUE)` hand the child the same ends.
pub fn handle_create_pipe(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let read_out = engine.read_rcx().context("CreatePipe phReadPipe")?;
    let write_out = engine.read_rdx().context("CreatePipe phWritePipe")?;
    let attributes_va = engine.read_r8().context("CreatePipe lpPipeAttributes")?;
    let size_hint = engine.read_r9().context("CreatePipe nSize")?;

    if read_out == 0 || write_out == 0 {
        ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
        return ret_u64(&mut *ctx.engine, 0, "CreatePipe");
    }

    let capacity = match usize::try_from(size_hint) {
        Ok(0) | Err(_) => DEFAULT_PIPE_CAPACITY,
        Ok(requested) => requested,
    };
    let inherit = security_attributes_inherit(engine, attributes_va);
    let pipe = crate::ipc::create_pipe(capacity);

    let state = &mut *ctx.state;
    let read_handle = state
        .kernel
        .sync
        .open_pipe_end(std::sync::Arc::clone(&pipe), PipeDirection::Read);
    let write_handle = state
        .kernel
        .sync
        .open_pipe_end(std::sync::Arc::clone(&pipe), PipeDirection::Write);
    if inherit {
        state.kernel.sync.set_inheritable(read_handle, true);
        state.kernel.sync.set_inheritable(write_handle, true);
    }

    let engine = &mut *ctx.engine;
    write_guest_u64(engine, read_out, read_handle)?;
    write_guest_u64(engine, write_out, write_handle)?;
    state.process.last_error = 0;
    tracing::debug!(read_handle, write_handle, capacity, inherit, "CreatePipe");
    ret_u64(engine, 1, "CreatePipe")
}

/// Whether `handle` names an object this session can report information about.
fn is_known_handle(state: &mut crate::WinApiState, handle: u64) -> bool {
    if handle == 0 || handle == INVALID_HANDLE_VALUE {
        return false;
    }
    if matches!(
        handle,
        FAKE_STDIN_HANDLE | FAKE_STDOUT_HANDLE | FAKE_STDERR_HANDLE
    ) {
        return true;
    }
    state.kernel.sync.object(handle).is_some()
        || crate::kernel32::os_floor::is_guest_handle(state, handle)
        || state.ws2().has_socket(handle)
}

/// Handles `KERNEL32.dll!SetHandleInformation`.
pub fn handle_set_handle_information(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let handle = engine.read_rcx().context("SetHandleInformation handle")?;
    let mask = low_u32(
        engine.read_rdx().context("SetHandleInformation mask")?,
        "SetHandleInformation mask",
    )?;
    let flags = low_u32(
        engine.read_r8().context("SetHandleInformation flags")?,
        "SetHandleInformation flags",
    )?;

    let state = &mut *ctx.state;
    if !is_known_handle(state, handle) {
        state.process.last_error = ERROR_INVALID_HANDLE;
        // A caller that marks its pipe inheritable treats this failure as
        // fatal (Chromium's sandbox broker CHECKs the error), so name the
        // handle the session does not know rather than reporting a silent 0.
        tracing::warn!(
            handle,
            mask,
            flags,
            "SetHandleInformation: handle is not open in this session"
        );
        return ret_u64(engine, 0, "SetHandleInformation");
    }
    if (mask & HANDLE_FLAG_INHERIT) != 0 {
        let inherit = (flags & HANDLE_FLAG_INHERIT) != 0;
        state.kernel.sync.set_inheritable(handle, inherit);
    }
    // HANDLE_FLAG_PROTECT_FROM_CLOSE is accepted: WIE never closes a handle the
    // guest did not ask it to close.
    let _ = HANDLE_FLAG_PROTECT_FROM_CLOSE;
    state.process.last_error = 0;
    ret_u64(engine, 1, "SetHandleInformation")
}

/// Handles `KERNEL32.dll!GetHandleInformation`.
pub fn handle_get_handle_information(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let handle = engine.read_rcx().context("GetHandleInformation handle")?;
    let flags_out = engine
        .read_rdx()
        .context("GetHandleInformation lpdwFlags")?;

    let state = &mut *ctx.state;
    if !is_known_handle(state, handle) {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return ret_u64(engine, 0, "GetHandleInformation");
    }
    let inherit = state.kernel.sync.is_inheritable(handle);
    if flags_out != 0 {
        write_guest_u32(engine, flags_out, u32::from(inherit))?;
    }
    state.process.last_error = 0;
    ret_u64(engine, 1, "GetHandleInformation")
}

// ── Named events, mutexes and semaphores ────────────────────────────────────

/// Read an object name argument, mapping an unreadable pointer to `None`.
fn read_object_name(
    engine: &mut dyn wie_cpu::CpuEngine,
    name_va: u64,
    wide: bool,
) -> Result<Option<String>> {
    if name_va == 0 {
        return Ok(None);
    }
    let name = read_arg_string(engine, name_va, wide)?;
    Ok(Some(name))
}

/// Shared body of `CreateEventA/W`.
fn create_event(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let manual_reset = ctx.engine.read_rdx()? != 0;
    let initial = ctx.engine.read_r8()? != 0;
    let name_va = ctx.engine.read_r9()?;
    create_event_with(ctx, manual_reset, initial, name_va, wide)
}

/// Handles `KERNEL32.dll!CreateEventExW(attributes, name, flags, access)`.
pub fn handle_create_event_ex_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const CREATE_EVENT_MANUAL_RESET: u64 = 1;
    const CREATE_EVENT_INITIAL_SET: u64 = 2;
    let name_va = ctx.engine.read_rdx()?;
    let flags = ctx.engine.read_r8()?;
    create_event_with(
        ctx,
        flags & CREATE_EVENT_MANUAL_RESET != 0,
        flags & CREATE_EVENT_INITIAL_SET != 0,
        name_va,
        true,
    )
}

fn create_event_with(
    ctx: &mut HandlerContext<'_>,
    manual_reset: bool,
    initial: bool,
    name_va: u64,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let attributes_va = engine.read_rcx()?;
    let inherit = security_attributes_inherit(engine, attributes_va);
    let name = read_object_name(engine, name_va, wide)?;

    let state = &mut *ctx.state;
    let (handle, already_existed) = match name.as_deref().filter(|name| !name.is_empty()) {
        Some(name) => {
            let (object, existed) = crate::ipc::create_named_event(name, manual_reset, initial);
            let (handle, _) = state.kernel.sync.register_event_object(object);
            (handle, existed)
        }
        None => {
            let (handle, _) = state.kernel.sync.register_event(manual_reset, initial);
            (handle, false)
        }
    };
    if inherit {
        state.kernel.sync.set_inheritable(handle, true);
    }
    state.process.last_error = if already_existed {
        ERROR_ALREADY_EXISTS
    } else {
        0
    };
    ret_u64(engine, handle, "CreateEvent")
}

/// Handles `KERNEL32.dll!CreateEventW`.
pub fn handle_create_event_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    create_event(ctx, true)
}

/// Handles `KERNEL32.dll!CreateEventA`.
pub fn handle_create_event_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    create_event(ctx, false)
}

/// Shared body of `OpenEventA/W`.
fn open_event(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _access = engine.read_rcx()?;
    let _inherit = engine.read_rdx()?;
    let name_va = engine.read_r8()?;
    let name = read_object_name(engine, name_va, wide)?;

    let state = &mut *ctx.state;
    let Some(object) = name
        .as_deref()
        .filter(|name| !name.is_empty())
        .and_then(crate::ipc::open_named_event)
    else {
        state.process.last_error = if name.is_some_and(|name| name.is_empty()) {
            ERROR_INVALID_PARAMETER
        } else {
            ERROR_FILE_NOT_FOUND
        };
        return ret_u64(engine, 0, "OpenEvent");
    };
    let (handle, _) = state.kernel.sync.register_event_object(object);
    state.process.last_error = 0;
    ret_u64(engine, handle, "OpenEvent")
}

/// Handles `KERNEL32.dll!OpenEventW`.
pub fn handle_open_event_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    open_event(ctx, true)
}

/// Handles `KERNEL32.dll!OpenEventA`.
pub fn handle_open_event_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    open_event(ctx, false)
}

/// Shared body of `CreateMutexA/W`.
///
/// A mutex is the binary semaphore (`maximum == 1`) the rest of the crate
/// already models: `WaitForSingleObject` acquires, `ReleaseMutex` re-signals.
/// `bInitialOwner == FALSE` therefore starts it signaled (available).
fn create_mutex(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let _initial_owner = ctx.engine.read_rdx()?;
    let name_va = ctx.engine.read_r8()?;
    create_mutex_with(ctx, name_va, wide)
}

/// Handles `KERNEL32.dll!CreateMutexExW(attributes, name, flags, access)`.
pub fn handle_create_mutex_ex_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name_va = ctx.engine.read_rdx()?;
    create_mutex_with(ctx, name_va, true)
}

fn create_mutex_with(
    ctx: &mut HandlerContext<'_>,
    name_va: u64,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let attributes_va = engine.read_rcx()?;
    let inherit = security_attributes_inherit(engine, attributes_va);
    let name = read_object_name(engine, name_va, wide)?;

    let state = &mut *ctx.state;
    let (handle, already_existed) = match name.as_deref().filter(|name| !name.is_empty()) {
        Some(name) => {
            let (object, existed) = crate::ipc::create_named_semaphore(name, 1, 1);
            let (handle, _) = state.kernel.sync.register_semaphore_object(object);
            (handle, existed)
        }
        None => {
            let (handle, _) = state.kernel.sync.register_semaphore(1, 1);
            (handle, false)
        }
    };
    if inherit {
        state.kernel.sync.set_inheritable(handle, true);
    }
    state.process.last_error = if already_existed {
        ERROR_ALREADY_EXISTS
    } else {
        0
    };
    ret_u64(engine, handle, "CreateMutex")
}

/// Handles `KERNEL32.dll!CreateMutexW`.
pub fn handle_create_mutex_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    create_mutex(ctx, true)
}

/// Handles `KERNEL32.dll!CreateMutexA`.
pub fn handle_create_mutex_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    create_mutex(ctx, false)
}

/// Shared body of `OpenMutexA/W`.
fn open_mutex(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _access = engine.read_rcx()?;
    let _inherit = engine.read_rdx()?;
    let name_va = engine.read_r8()?;
    let name = read_object_name(engine, name_va, wide)?;

    let state = &mut *ctx.state;
    let Some(object) = name
        .as_deref()
        .filter(|name| !name.is_empty())
        .and_then(crate::ipc::open_named_semaphore)
    else {
        state.process.last_error = ERROR_FILE_NOT_FOUND;
        return ret_u64(engine, 0, "OpenMutex");
    };
    let (handle, _) = state.kernel.sync.register_semaphore_object(object);
    state.process.last_error = 0;
    ret_u64(engine, handle, "OpenMutex")
}

/// Handles `KERNEL32.dll!OpenMutexW`.
pub fn handle_open_mutex_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    open_mutex(ctx, true)
}

/// Handles `KERNEL32.dll!OpenMutexA`.
pub fn handle_open_mutex_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    open_mutex(ctx, false)
}

/// Shared body of `CreateSemaphoreA/W`.
fn create_semaphore(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let attributes_va = engine.read_rcx()?;
    let inherit = security_attributes_inherit(engine, attributes_va);
    let initial_raw = engine.read_rdx()?;
    let maximum_raw = engine.read_r8()?;
    let name_va = engine.read_r9()?;
    let initial = as_i32(initial_raw);
    let maximum = as_i32(maximum_raw);
    let name = read_object_name(engine, name_va, wide)?;

    let state = &mut *ctx.state;
    if maximum <= 0 || initial < 0 || initial > maximum {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        return ret_u64(engine, 0, "CreateSemaphore");
    }
    let (handle, already_existed) = match name.as_deref().filter(|name| !name.is_empty()) {
        Some(name) => {
            let (object, existed) = crate::ipc::create_named_semaphore(name, initial, maximum);
            let (handle, _) = state.kernel.sync.register_semaphore_object(object);
            (handle, existed)
        }
        None => {
            let (handle, _) = state.kernel.sync.register_semaphore(initial, maximum);
            (handle, false)
        }
    };
    if inherit {
        state.kernel.sync.set_inheritable(handle, true);
    }
    state.process.last_error = if already_existed {
        ERROR_ALREADY_EXISTS
    } else {
        0
    };
    ret_u64(engine, handle, "CreateSemaphore")
}

/// Handles `KERNEL32.dll!CreateSemaphoreW`.
pub fn handle_create_semaphore_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    create_semaphore(ctx, true)
}

/// Handles `KERNEL32.dll!CreateSemaphoreA`.
pub fn handle_create_semaphore_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    create_semaphore(ctx, false)
}

/// Shared body of `OpenSemaphoreA/W`.
fn open_semaphore(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _access = engine.read_rcx()?;
    let _inherit = engine.read_rdx()?;
    let name_va = engine.read_r8()?;
    let name = read_object_name(engine, name_va, wide)?;

    let state = &mut *ctx.state;
    let Some(object) = name
        .as_deref()
        .filter(|name| !name.is_empty())
        .and_then(crate::ipc::open_named_semaphore)
    else {
        state.process.last_error = ERROR_FILE_NOT_FOUND;
        return ret_u64(engine, 0, "OpenSemaphore");
    };
    let (handle, _) = state.kernel.sync.register_semaphore_object(object);
    state.process.last_error = 0;
    ret_u64(engine, handle, "OpenSemaphore")
}

/// Handles `KERNEL32.dll!OpenSemaphoreW`.
pub fn handle_open_semaphore_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    open_semaphore(ctx, true)
}

/// Handles `KERNEL32.dll!OpenSemaphoreA`.
pub fn handle_open_semaphore_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    open_semaphore(ctx, false)
}

// ── Named file-mapping sections ─────────────────────────────────────────────

/// Create a named section for `CreateFileMappingA/W`.
///
/// Called by the mapping handler in `kernel32::memory` once it sees a name (or
/// the `INVALID_HANDLE_VALUE` file handle that means "pagefile-backed"): a
/// named section is registry-backed, not a snapshot of a file, so it takes the
/// IPC path instead of `KernelObject::FileMapping`.
///
/// A pagefile-backed section with **no** name is the third shape, and it is
/// not the file path's business either: it is a private anonymous allocation
/// whose only handle is the return value (Chromium creates its shared-memory
/// regions and its `FieldTrialAllocator` this way on every startup, and treats
/// a NULL return as fatal). It joins no registry, so it needs no name — the
/// process handle table *is* its namespace.
pub(crate) fn create_named_section_mapping(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    fl_protect: u32,
    size_high: u64,
    size_low: u64,
    name_va: u64,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let name = read_object_name(engine, name_va, wide)?;
    let request = (size_high << 32) | (size_low & 0xffff_ffff);
    // `flProtect` decides whether the handle can map the section writable, and
    // that bit is observable: Chromium tells a read-only shared-memory region
    // from a writable one by duplicating the handle for `SECTION_MAP_WRITE`.
    let access = crate::ipc::section_access_for_protect(fl_protect);
    let state = &mut *ctx.state;
    let Some(name) = name.filter(|name| !name.is_empty()) else {
        if request == 0 {
            // A pagefile-backed section has no file to take a size from.
            state.process.last_error = ERROR_INVALID_PARAMETER;
            tracing::warn!("CreateFileMappingW: zero-size anonymous section refused");
            return ret_u64(engine, 0, "CreateFileMapping");
        }
        if request > crate::ipc::MAX_SECTION_BYTES {
            state.process.last_error = ERROR_NOT_ENOUGH_MEMORY;
            tracing::warn!(size = request, "CreateFileMappingW: section too large");
            return ret_u64(engine, 0, "CreateFileMapping");
        }
        let Ok(section) = crate::ipc::SharedSection::new(String::new(), request) else {
            state.process.last_error = ERROR_NOT_ENOUGH_MEMORY;
            tracing::warn!(size = request, "CreateFileMappingW: section pages refused");
            return ret_u64(engine, 0, "CreateFileMapping");
        };
        let handle = state
            .kernel
            .sync
            .open_section(std::sync::Arc::new(section), access);
        state.process.last_error = 0;
        tracing::debug!(
            handle,
            size = request,
            access,
            "CreateFileMappingW anonymous pagefile section"
        );
        return ret_u64(engine, handle, "CreateFileMapping");
    };
    if request == 0 {
        // A pagefile-backed section has no file to take a size from.
        state.process.last_error = ERROR_INVALID_PARAMETER;
        tracing::warn!(%name, "CreateFileMappingW: zero-size section refused");
        return ret_u64(engine, 0, "CreateFileMapping");
    }
    if request > crate::ipc::MAX_SECTION_BYTES {
        state.process.last_error = ERROR_NOT_ENOUGH_MEMORY;
        tracing::warn!(%name, size = request, "CreateFileMappingW: section too large");
        return ret_u64(engine, 0, "CreateFileMapping");
    }
    let Ok((section, already_existed)) = crate::ipc::create_named_section(&name, request) else {
        state.process.last_error = ERROR_NOT_ENOUGH_MEMORY;
        tracing::warn!(%name, size = request, "CreateFileMappingW: section pages refused");
        return ret_u64(engine, 0, "CreateFileMapping");
    };
    let handle = state.kernel.sync.open_section(section, access);
    state.process.last_error = if already_existed {
        ERROR_ALREADY_EXISTS
    } else {
        0
    };
    tracing::debug!(handle, name = %name, size = request, access, "CreateFileMappingW named section");
    ret_u64(engine, handle, "CreateFileMapping")
}

/// Shared body of `OpenFileMappingA/W`.
fn open_file_mapping(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let desired_access = engine.read_rcx()?;
    let _inherit = engine.read_rdx()?;
    let name_va = engine.read_r8()?;
    let name = read_object_name(engine, name_va, wide)?;

    let state = &mut *ctx.state;
    let Some(section) = name
        .as_deref()
        .filter(|name| !name.is_empty())
        .and_then(crate::ipc::open_named_section)
    else {
        state.process.last_error = ERROR_FILE_NOT_FOUND;
        return ret_u64(engine, 0, "OpenFileMapping");
    };
    // The caller's `dwDesiredAccess` is what the handle grants; a zero asks for
    // no particular rights, which WIE answers with the full set.
    let access = u32::try_from(desired_access & 0xffff_ffff)
        .ok()
        .filter(|access| *access != 0)
        .unwrap_or(crate::ipc::SECTION_ALL_ACCESS);
    let handle = state.kernel.sync.open_section(section, access);
    state.process.last_error = 0;
    ret_u64(engine, handle, "OpenFileMapping")
}

/// Handles `KERNEL32.dll!OpenFileMappingW`.
pub fn handle_open_file_mapping_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    open_file_mapping(ctx, true)
}

/// Handles `KERNEL32.dll!OpenFileMappingA`.
pub fn handle_open_file_mapping_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    open_file_mapping(ctx, false)
}

/// Map a view of a pagefile-backed section, if `mapping_handle` is one.
///
/// `Ok(None)` means "not a section" and lets the file-mapping path in
/// `kernel32::memory` continue; `Ok(Some(va))` is the value `MapViewOfFile`
/// returns (0 on the error paths, with `last_error` set).
///
/// The view is **live**: it borrows the section's own host pages
/// (`wie_cpu::SharedPages`), so the bytes the guest reads are the bytes every
/// other view of the section — in this session or another — has written and will
/// read. `UnmapViewOfFile` releases the view and nothing else.
///
/// It does not return from the API itself: one `ret_u64` per guest call belongs
/// to the caller, and a second pop there re-reads a guest stack slot it has
/// already consumed — the guest then resumes at whatever that slot held.
pub(crate) fn try_map_section_view(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut crate::WinApiState,
    mapping_handle: u64,
    offset: u64,
    num_bytes: u64,
    base: u64,
) -> Result<Option<u64>> {
    let Some(section) = state.kernel.sync.section(mapping_handle) else {
        return Ok(None);
    };
    let section_size = section.size();
    if offset > section_size {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        return Ok(Some(0));
    }
    let view_len = if num_bytes == 0 {
        section_size - offset
    } else {
        num_bytes.min(section_size.saturating_sub(offset))
    };
    let Ok(view_len_usize) = usize::try_from(view_len) else {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        return Ok(Some(0));
    };
    if view_len_usize == 0 {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        return Ok(Some(0));
    }
    // The section's own pages, borrowed for the life of the view: no copy, so a
    // store either side makes is visible to the other while both are mapped.
    let base = match engine.map_shared(
        base,
        section.pages(),
        offset,
        view_len_usize,
        PAGE_READWRITE,
    ) {
        Ok(base) => base,
        Err(error) => {
            tracing::debug!(base, view_len, offset, %error, "MapViewOfFile section view");
            state.process.last_error = crate::kernel32::memory::memory_error(&error);
            return Ok(Some(0));
        }
    };
    state.process.last_error = 0;
    tracing::debug!(
        base,
        view_len,
        offset,
        size = section_size,
        "MapViewOfFile section view"
    );
    Ok(Some(base))
}

// ── Anonymous pipe I/O ──────────────────────────────────────────────────────

/// Park the host thread on `pipe` so the peer can run, then re-enter this
/// handler — or fail the call when `CancelSynchronousIo` got there first.
///
/// `observed` must be sampled before the caller looked at the ring: a peer that
/// moved in between then ends the park at once.
fn block_on_pipe(
    ctx: &mut HandlerContext<'_>,
    pipe: std::sync::Arc<PipeObject>,
    observed: u64,
    api: &'static str,
) -> Result<WinApiHandlerResult> {
    let state = &mut *ctx.state;
    let tid = state.kernel.threads.current_tid();
    let blocked = state.ipc().blocked_io.remove(&tid);
    if blocked.is_some_and(|blocked| blocked.cancelled) {
        state.process.last_error = ERROR_OPERATION_ABORTED;
        return ret_u64(&mut *ctx.engine, 0, api);
    }
    let queue = std::sync::Arc::clone(pipe.wake_queue());
    state.ipc().blocked_io.insert(
        tid,
        BlockedPipeIo {
            pipe,
            cancelled: false,
        },
    );
    state.pthread().parks.insert(
        tid,
        PtPark {
            queue,
            observed,
            deadline: None,
        },
    );
    Err(crate::WinApiControlSignal::HostPark {
        reason: crate::HostParkReason::PthreadWait,
    }
    .into())
}

/// The calling thread's pipe call is over: nothing left to cancel.
fn unblock_pipe_io(state: &mut crate::WinApiState) {
    let tid = state.kernel.threads.current_tid();
    drop(state.ipc().blocked_io.remove(&tid));
}

/// `BOOL CancelSynchronousIo(HANDLE hThread)`.
///
/// The synchronous calls that block in WIE are the anonymous-pipe ones; a
/// thread blocked in none of them has nothing to cancel (`ERROR_NOT_FOUND`).
pub(crate) fn handle_cancel_synchronous_io(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    const API: &str = "CancelSynchronousIo";
    let handle = ctx.engine.read_rcx().context(API)?;
    let state = &mut *ctx.state;
    let Some(thread) = super::process_thread::thread_object_for_handle(state, handle) else {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return ret_u64(&mut *ctx.engine, 0, API);
    };
    let Some(blocked) = state.ipc().blocked_io.get_mut(&thread.tid) else {
        state.process.last_error = ERROR_NOT_FOUND;
        return ret_u64(&mut *ctx.engine, 0, API);
    };
    blocked.cancelled = true;
    let pipe = std::sync::Arc::clone(&blocked.pipe);
    pipe.wake_queue().wake();
    state.process.last_error = 0;
    ret_u64(&mut *ctx.engine, 1, API)
}

/// `ReadFile` on a `CreatePipe` read end.
///
/// A zero-byte read blocks until there is something to read and consumes
/// nothing: libuv waits for data on a synchronous pipe that way.
pub(crate) fn handle_anonymous_pipe_read(
    ctx: &mut HandlerContext<'_>,
    handle: u64,
    buffer_va: u64,
    to_read: u64,
    read_out: u64,
) -> Result<WinApiHandlerResult> {
    let requested = usize::try_from(to_read).unwrap_or(0);
    if requested != 0 && buffer_va == 0 {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ret_u64(&mut *ctx.engine, 0, "ReadFile");
    }
    let state = &mut *ctx.state;
    let Some(end) = state.kernel.sync.pipe_end(handle).cloned() else {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return ret_u64(&mut *ctx.engine, 0, "ReadFile");
    };
    if end.direction != PipeDirection::Read {
        state.process.last_error = ERROR_ACCESS_DENIED;
        return ret_u64(&mut *ctx.engine, 0, "ReadFile");
    }
    let observed = end.pipe.wake_queue().observe();
    // Never larger than the ring: the length is the guest's word.
    let mut data = vec![0_u8; requested.min(end.pipe.capacity())];
    match end.pipe.read(&mut data) {
        PipeRead::Data(read) => {
            unblock_pipe_io(ctx.state);
            if read > 0 {
                ctx.engine
                    .mem_write(buffer_va, &data[..read])
                    .context("failed to write pipe bytes into guest memory")?;
            }
            if read_out != 0 {
                write_guest_u32(ctx.engine, read_out, u32::try_from(read).unwrap_or(0))?;
            }
            ctx.last_error().set_process_last_error(0);
            ret_u64(ctx.engine, 1, "ReadFile")
        }
        PipeRead::Closed => {
            // "If an anonymous pipe is being used and the write handle has been
            // closed, when ReadFile attempts to read using the pipe's
            // corresponding read handle, the function returns FALSE and
            // GetLastError returns ERROR_BROKEN_PIPE."
            unblock_pipe_io(ctx.state);
            if read_out != 0 {
                write_guest_u32(ctx.engine, read_out, 0)?;
            }
            ctx.last_error().set_process_last_error(ERROR_BROKEN_PIPE);
            ret_u64(ctx.engine, 0, "ReadFile")
        }
        PipeRead::Empty => block_on_pipe(ctx, end.pipe, observed, "ReadFile"),
    }
}

/// `WriteFile` on a `CreatePipe` write end.
pub(crate) fn handle_anonymous_pipe_write(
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
            ctx.last_error()
                .set_process_last_error(ERROR_INVALID_PARAMETER);
            return ret_u64(&mut *ctx.engine, 0, "WriteFile");
        }
        ctx.engine
            .mem_read(buffer_va, &mut data)
            .context("failed to read pipe write buffer")?;
    }
    let state = &mut *ctx.state;
    let Some(end) = state.kernel.sync.pipe_end(handle).cloned() else {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return ret_u64(&mut *ctx.engine, 0, "WriteFile");
    };
    if end.direction != PipeDirection::Write {
        state.process.last_error = ERROR_ACCESS_DENIED;
        return ret_u64(&mut *ctx.engine, 0, "WriteFile");
    }
    let observed = end.pipe.wake_queue().observe();
    match end.pipe.write(&data) {
        Some(written) => {
            unblock_pipe_io(ctx.state);
            if written_out != 0 {
                write_guest_u32(ctx.engine, written_out, u32::try_from(written).unwrap_or(0))?;
            }
            ctx.last_error().set_process_last_error(0);
            ret_u64(ctx.engine, 1, "WriteFile")
        }
        None if end.pipe.is_peer_closed(end.direction) => {
            unblock_pipe_io(ctx.state);
            ctx.last_error().set_process_last_error(ERROR_BROKEN_PIPE);
            ret_u64(ctx.engine, 0, "WriteFile")
        }
        // Full ring: wait for the reader to drain, then re-enter and write it
        // all (a blocking pipe write is all-or-nothing).
        None => block_on_pipe(ctx, end.pipe, observed, "WriteFile"),
    }
}

/// The section a handle names, for handlers that need it without the view.
pub(crate) fn section_for_handle(
    state: &mut crate::WinApiState,
    handle: u64,
) -> Option<std::sync::Arc<SharedSection>> {
    state.kernel.sync.section(handle)
}

/// `STARTF_USESTDHANDLES` — `STARTUPINFO` std handles are real handles.
const STARTF_USESTDHANDLES: u32 = 0x0000_0100;

/// Read the `STARTUPINFO` std handles, when `STARTF_USESTDHANDLES` is set, and
/// its `lpReserved2` block.
pub(crate) fn startup_info_stdio(
    engine: &mut dyn wie_cpu::CpuEngine,
    startup_info_va: u64,
) -> Result<crate::ipc::SpawnStdio> {
    if startup_info_va == 0 {
        return Ok(crate::ipc::SpawnStdio::default());
    }
    let Ok(info) = crate::guest_memory::read_typed_copy::<crate::guest_layout::StartupInfo>(
        engine,
        startup_info_va,
    ) else {
        return Ok(crate::ipc::SpawnStdio::default());
    };
    let std_handles = (info.dw_flags & STARTF_USESTDHANDLES != 0).then_some([
        info.h_std_input,
        info.h_std_output,
        info.h_std_error,
    ]);
    let mut crt_files = Vec::new();
    if info.lp_reserved2 != 0 && info.cb_reserved2 != 0 {
        crt_files.resize(usize::from(info.cb_reserved2), 0);
        engine
            .mem_read(info.lp_reserved2, &mut crt_files)
            .context("failed to read STARTUPINFO.lpReserved2")?;
    }
    Ok(crate::ipc::SpawnStdio {
        std_handles,
        crt_files,
        ..crate::ipc::SpawnStdio::default()
    })
}

/// The `InheritedHandle` list plus the `STARTUPINFO` files a spawn carries, in
/// one value so the control signal stays a single field.
#[derive(Debug, Clone, Default)]
pub struct InheritedSpawnState {
    /// Objects the child re-registers under the parent's handle values.
    pub handles: Vec<crate::handle_table::InheritedHandle>,
    /// The child's std handles and CRT files.
    pub stdio: crate::ipc::SpawnStdio,
}

impl InheritedSpawnState {
    /// Collect `bInheritHandles` objects and the `STARTUPINFO` overrides.
    ///
    /// `handle_list` is a `STARTUPINFOEXW` list's `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`,
    /// which narrows inheritance from "every inheritable handle" to exactly the
    /// handles named there (Microsoft Learn, `UpdateProcThreadAttribute`). It is
    /// applied as a filter rather than as an addition, so a listed handle that
    /// is not inheritable — or not in this process at all — is dropped, which is
    /// the documented failure mode of the list rather than a spawn failure.
    pub fn collect(
        state: &mut crate::WinApiState,
        engine: &mut dyn wie_cpu::CpuEngine,
        inherit_handles: bool,
        startup_info_va: u64,
        handle_list: Option<&[u64]>,
    ) -> Result<Self> {
        if !inherit_handles {
            return Ok(Self::default());
        }
        let mut handles = state.kernel.sync.inherited_handles();
        if let Some(listed) = handle_list {
            handles.retain(|handle| listed.contains(&handle.handle));
        }
        let mut stdio = startup_info_stdio(engine, startup_info_va)?;
        if stdio.std_handles.is_none() {
            // The parent's own, which `SetStdHandle` may have changed: a shell
            // starts the programs of a pipe line this way.
            let own = state.ipc().std_handles;
            stdio.std_handles = own
                .iter()
                .any(Option::is_some)
                .then(|| own.map(Option::unwrap_or_default));
        }
        Ok(Self { handles, stdio })
    }
}
