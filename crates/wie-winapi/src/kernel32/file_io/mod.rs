use super::{
    CREATE_ALWAYS, CREATE_NEW, Context, DUPLICATE_CLOSE_SOURCE, ERROR_ACCESS_DENIED,
    ERROR_ALREADY_EXISTS, ERROR_DIR_NOT_EMPTY, ERROR_FILE_EXISTS, ERROR_FILE_NOT_FOUND,
    ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_DRIVE, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER,
    ERROR_NO_MORE_FILES, ERROR_PATH_NOT_FOUND, ERROR_READ_FAULT, ERROR_SHARING_VIOLATION,
    FAKE_DISK_CLUSTERS, FAKE_DISK_GIB, FAKE_STDERR_HANDLE, FAKE_STDIN_HANDLE, FAKE_STDOUT_HANDLE,
    FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_DIRECTORY, FILE_BEGIN, FILE_CURRENT, FILE_END,
    FILE_TYPE_CHAR, FILE_TYPE_DISK, FILE_TYPE_PIPE, FILE_TYPE_UNKNOWN, FindHandle, HandlerContext,
    INVALID_FILE_ATTRIBUTES, INVALID_HANDLE_VALUE, INVALID_SET_FILE_POINTER, LOGICAL_DRIVE_TCHARS,
    OPEN_ALWAYS, OPEN_EXISTING, OpenGuestFile, Path, Result, TRUNCATE_EXISTING,
    WinApiHandlerResult, WinApiState, checked_address, get_user_profile_dir, is_loaded_image_path,
    is_main_module_path, low_u32, read_ansi_string_from_cpu, read_guest_utf16_lossy, read_u16,
    read_u64, read_wide_string_from_cpu, ret_bool_true, ret_u64, write_guest_u16, write_guest_u32,
    write_guest_u64, write_guest_utf16_units,
};
use crate::guest_layout::{
    ByHandleFileInformation, FIND_DATA_A_ALT_NAME_OFFSET, FIND_DATA_FILE_NAME_OFFSET,
    FIND_DATA_W_ALT_NAME_OFFSET, FindDataHeader,
};
use crate::guest_memory::with_typed_write;
use crate::win64_args::arg;

/// `CreateFileW` flag that lets a directory be opened as a handle.
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

pub use dir::*;
pub use open::*;
pub use path::*;
pub use rw::*;
pub use time::*;
pub use vol::*;
pub use watch::*;

pub(crate) mod coherence;
mod dir;
pub(crate) mod open;
mod path;
mod rw;
mod time;
mod vol;
mod watch;

/// Handles `KERNEL32.dll!GetFileType`.
pub fn handle_get_file_type(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine
        .read_rcx()
        .context("failed to read RCX for GetFileType")?;

    let return_value = match handle {
        FAKE_STDIN_HANDLE | FAKE_STDOUT_HANDLE | FAKE_STDERR_HANDLE => FILE_TYPE_CHAR,
        // `NUL` is a character device, not a disk file: the CRT branches on
        // this to decide whether a handle can be sized and seeked, and the
        // disk answer sends its open path down a seek probe a device cannot
        // satisfy.
        _ if find_open_file(state, handle).is_some_and(|file| file.null_device) => FILE_TYPE_CHAR,
        // A pipe is its own file type on Windows, and a guest that asks is
        // deciding whether the handle can be seeked: answering UNKNOWN sends
        // Chromium's channel setup down a `GetFileInformationByHandle` probe
        // that a pipe cannot satisfy.
        _ if crate::kernel32::os_floor::is_pipe_handle(state, handle)
            || state.ipc().is_pipe_handle(handle) =>
        {
            state.process.last_error = 0;
            FILE_TYPE_PIPE
        }
        _ if is_open_file_handle(state, handle) => FILE_TYPE_DISK,
        _ => FILE_TYPE_UNKNOWN,
    };

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!GetFileAttributesA`.
pub fn handle_get_file_attributes_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let path_va = engine
        .read_rcx()
        .context("failed to read RCX for GetFileAttributesA")?;

    let path = read_ansi_string_from_cpu(engine, path_va, 1024)?;
    let cwd = state.file_io.cwd_utf8();
    // An empty name never resolves (kernelbase fails it in
    // `RtlDosPathNameToNtPathName_U`); it must not become the working
    // directory, or wx's `wxDir::Exists("")` holds and Audacity enumerates `\*.*`.
    if path.is_empty() {
        state.process.last_error = ERROR_PATH_NOT_FOUND;
        return ctx.finish(INVALID_FILE_ATTRIBUTES);
    }
    let full_path = resolve_full_windows_path(&cwd, &path);
    let return_value = file_attributes_for_path(state, &full_path);
    if return_value == INVALID_FILE_ATTRIBUTES {
        state.process.last_error = ERROR_FILE_NOT_FOUND;
    } else {
        state.process.last_error = 0;
    }

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!GetFileAttributesW`.
pub fn handle_get_file_attributes_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let path_va = engine
        .read_rcx()
        .context("failed to read RCX for GetFileAttributesW")?;

    let path = read_wide_string_from_cpu(engine, path_va, 1024)?;
    let cwd = state.file_io.cwd_utf8();
    // Empty names fail; see GetFileAttributesA.
    if path.is_empty() {
        state.process.last_error = ERROR_PATH_NOT_FOUND;
        return ctx.finish(INVALID_FILE_ATTRIBUTES);
    }
    let full_path = resolve_full_windows_path(&cwd, &path);
    let return_value = file_attributes_for_path(state, &full_path);
    if return_value == INVALID_FILE_ATTRIBUTES {
        state.process.last_error = ERROR_FILE_NOT_FOUND;
    } else {
        state.process.last_error = 0;
    }

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!FindFirstFileW`.
pub fn handle_find_first_file_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let pattern_va = engine
        .read_rcx()
        .context("failed to read RCX for FindFirstFileW")?;

    let find_data_va = engine
        .read_rdx()
        .context("failed to read RDX for FindFirstFileW")?;

    let pattern = read_wide_string_from_cpu(engine, pattern_va, 1024)?;
    let return_value = finish_find_first(engine, state, &pattern, find_data_va, true)?;

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!FindFirstFileA`.
pub fn handle_find_first_file_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let pattern_va = engine
        .read_rcx()
        .context("failed to read RCX for FindFirstFileA")?;

    let find_data_va = engine
        .read_rdx()
        .context("failed to read RDX for FindFirstFileA")?;

    let pattern = read_ansi_string_from_cpu(engine, pattern_va, 1024)?;
    let return_value = finish_find_first(engine, state, &pattern, find_data_va, false)?;

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!FindNextFileW`.
pub fn handle_find_next_file_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let find_handle = engine
        .read_rcx()
        .context("failed to read RCX for FindNextFileW")?;

    let find_data_va = engine
        .read_rdx()
        .context("failed to read RDX for FindNextFileW")?;

    let return_value = finish_find_next(engine, state, find_handle, find_data_va, true)?;

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!FindNextFileA`.
pub fn handle_find_next_file_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let find_handle = engine
        .read_rcx()
        .context("failed to read RCX for FindNextFileA")?;

    let find_data_va = engine
        .read_rdx()
        .context("failed to read RDX for FindNextFileA")?;

    let return_value = finish_find_next(engine, state, find_handle, find_data_va, false)?;

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!FindClose`.
pub fn handle_find_close(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let find_handle = engine
        .read_rcx()
        .context("failed to read RCX for FindClose")?;

    state
        .file_io
        .find_handles
        .retain(|handle| handle.handle != find_handle);

    ctx.finish(1)
}
/// Cap for a guest path-argument read (bytes for the A path, UTF-16 units for
/// the W path) — the Win32 max long-path window.
pub(crate) const PATH_ARG_MAX: usize = 32_768;

/// Shared body of `CreateFileA` / `CreateFileW`.
fn create_file(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let api = if wide { "CreateFileW" } else { "CreateFileA" };
    let file_name_va = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for CreateFile")?;
    let desired_access = ctx
        .engine
        .read_rdx()
        .context("failed to read RDX for CreateFile")?;
    let _share_mode = ctx
        .engine
        .read_r8()
        .context("failed to read R8 for CreateFile")?;
    let _security_attributes = ctx
        .engine
        .read_r9()
        .context("failed to read R9 for CreateFile")?;

    let file_name = if wide {
        read_wide_string_from_cpu(ctx.engine, file_name_va, PATH_ARG_MAX)
            .context("failed to read CreateFile file name")?
    } else {
        read_ansi_string_from_cpu(ctx.engine, file_name_va, PATH_ARG_MAX)
            .context("failed to read CreateFile file name")?
    };

    // 5th argument is CreationDisposition, 6th is FlagsAndAttributes; an
    // unreadable slot degrades to the documented default.
    let creation_disposition = arg(ctx.engine, 4).map_or(OPEN_EXISTING, |raw| {
        u64::from(u32::try_from(raw & 0xffff_ffff).unwrap_or(0))
    });
    let flags_and_attributes =
        arg(ctx.engine, 5).map_or(0, |raw| u32::try_from(raw & 0xffff_ffff).unwrap_or(0));

    // The console devices are the standard handles; Wine's `_getch` and
    // `_kbhit` open `CONIN$` by name.
    if file_name.eq_ignore_ascii_case("CONIN$") {
        return ctx.finish(FAKE_STDIN_HANDLE);
    }
    if file_name.eq_ignore_ascii_case("CONOUT$") {
        return ctx.finish(FAKE_STDOUT_HANDLE);
    }

    // `\\.\pipe\…` is a named-pipe client end, not a file: the pipe table owns
    // it, and the read/write/close handlers route back to it by handle.
    if crate::kernel32::os_floor::is_pipe_path(&file_name) {
        return crate::kernel32::os_floor::handle_create_pipe_client(ctx, &file_name);
    }

    let return_value = finish_create_file(
        ctx.engine,
        &mut *ctx.state,
        &file_name,
        desired_access,
        creation_disposition,
        flags_and_attributes,
        api,
    );

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!CreateFileW`.
pub fn handle_create_file_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    create_file(ctx, true)
}
/// Handles `KERNEL32.dll!CreateFileA`.
pub fn handle_create_file_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    create_file(ctx, false)
}
/// Handles `KERNEL32.dll!CloseHandle`.
pub fn handle_close_handle(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine
        .read_rcx()
        .context("failed to read RCX for CloseHandle")?;

    let return_value = if handle == 0 || handle == INVALID_HANDLE_VALUE {
        state.process.last_error = ERROR_INVALID_HANDLE;
        0
    } else if crate::kernel32::ipc::close_anonymous_pipe(state, handle).is_some() {
        // A `CreatePipe` end: closing it tells the shared ring which side went
        // away, so the peer's next read is EOF (or its write is broken pipe).
        state.process.last_error = 0;
        1
    } else if crate::kernel32::os_floor::is_pipe_handle(state, handle) {
        return crate::kernel32::os_floor::handle_pipe_close(ctx, handle);
    } else if is_open_file_handle(state, handle) {
        // `FILE_FLAG_DELETE_ON_CLOSE` is resolved after the last write is
        // persisted, or the write-back would recreate the file we just unlinked.
        let close_path = find_open_file(state, handle)
            .filter(|open_file| open_file.delete_on_close)
            .map(|open_file| (open_file.path.clone(), open_file.is_directory()));
        // Flush written bytes to virtual store and/or bottle host path.
        if let Some(open_file) = find_open_file(state, handle) {
            let path = open_file.path.clone();
            crate::kernel32::file_stages::timed_close_sync_virtual(|| {
                sync_open_bytes_to_virtual(state, &path, handle);
            });
        }
        crate::kernel32::file_stages::timed_close_persist(|| {
            persist_open_file_to_host(state, handle);
        });
        // Best-effort teardown: failure to sync is not fatal.
        let _ = crate::kernel32::file_stages::timed_close_unregister(|| {
            crate::guest_io_host::unregister_open_file(engine, state, handle).ok()
        });
        state.file_io.open_files.remove(&handle);
        // Drop the NT directory-enumeration cursor: the scan belongs to the
        // handle, and a handle value must not resume another directory's walk.
        state.file_io.dir_scans.remove(&handle);
        // Drop any directory-watch anchor for this handle (stops the watcher).
        // An overlapped `ReadDirectoryChangesW` still in flight on it completes
        // first, with `ERROR_OPERATION_ABORTED`, so a thread blocked in
        // `GetQueuedCompletionStatus` sees the close instead of hanging.
        crate::kernel32::os_floor::abort_pending_read(engine, state, handle);
        if let Some(watch) = state.kernel.sync.watch_handles.remove(&handle) {
            watch.deactivate();
        }
        // Drop the cached streaming `File` (if any) so the host fd is released.
        state.file_io.cached_streams.remove(&handle);
        if let Some((path, directory)) = close_path {
            // The delete sets last-error; the close below clears it.
            let _ = finish_delete_on_close(state, &path, directory);
        }
        state.process.last_error = 0;
        1
    } else if state.kernel.sync.remove_object(handle) {
        // Thread / event / process kernel handles (object may still be live via
        // Arc). Through `remove_object` rather than a raw map removal: closing
        // the last handle to a child process also drops its pid, so
        // `OpenProcess` and `K32EnumProcesses` stop naming it.
        state.process.last_error = 0;
        1
    } else {
        // Console / module / other fake kernel objects: accept and no-op so
        // CRT and UI stubs that close non-file handles keep working.
        state.process.last_error = 0;
        1
    };

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!GetFileInformationByHandleEx(HANDLE, FILE_INFO_BY_HANDLE_CLASS,
/// LPVOID, DWORD)`.
///
/// The classes Chromium and libuv ask for — `FileBasicInfo`, `FileStandardInfo`,
/// `FileNameInfo`, `FileAttributeTagInfo` — share their layouts with the NT
/// information classes, so they are answered by `NtQueryInformationFile`'s
/// body. Any other class is `ERROR_INVALID_PARAMETER`.
pub fn handle_get_file_information_by_handle_ex(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    /// `ERROR_BAD_LENGTH`: the buffer is smaller than the class's fixed part.
    const ERROR_BAD_LENGTH: u32 = 24;
    /// `ERROR_MORE_DATA`: a name class was truncated to the buffer.
    const ERROR_MORE_DATA: u32 = 234;
    let handle = ctx.engine.read_rcx()?;
    let class = ctx.engine.read_rdx()? & u64::from(u32::MAX);
    let info_va = ctx.engine.read_r8()?;
    let info_len = usize::try_from(ctx.engine.read_r9()? & u64::from(u32::MAX)).unwrap_or(0);
    // FILE_INFO_BY_HANDLE_CLASS → FILE_INFORMATION_CLASS.
    let nt_class = match class {
        0 => 4,  // FileBasicInfo → FileBasicInformation
        1 => 5,  // FileStandardInfo → FileStandardInformation
        2 => 9,  // FileNameInfo → FileNameInformation
        9 => 35, // FileAttributeTagInfo → FileAttributeTagInformation
        _ => {
            tracing::debug!(
                handle,
                class,
                "GetFileInformationByHandleEx: unsupported class"
            );
            ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
            return ctx.finish(0);
        }
    };
    // A named-pipe end has no open file behind it, but its name is real:
    // Crashpad's handler recovers its pipe's name this way.
    if class == 2
        && let Some(name) = crate::kernel32::os_floor::pipe_file_name(ctx.state, handle)
    {
        let name_bytes: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        if info_len < 4 {
            ctx.state.process.last_error = ERROR_BAD_LENGTH;
            return ctx.finish(0);
        }
        let room = info_len - 4;
        let length = u32::try_from(name_bytes.len()).unwrap_or(u32::MAX);
        let mut out = length.to_le_bytes().to_vec();
        out.extend(name_bytes.iter().take(room));
        ctx.engine.mem_write(info_va, &out)?;
        let error = if name_bytes.len() > room {
            ERROR_MORE_DATA
        } else {
            0
        };
        ctx.state.process.last_error = error;
        return ctx.finish(u64::from(error == 0));
    }
    let (status, _written) = crate::ntdll::query_information_file(
        &mut *ctx.engine,
        ctx.state,
        handle,
        info_va,
        info_len,
        nt_class,
    )?;
    let error = match status {
        0 => 0,
        0x8000_0005 => ERROR_MORE_DATA,      // STATUS_BUFFER_OVERFLOW
        0xC000_0004 => ERROR_BAD_LENGTH,     // STATUS_INFO_LENGTH_MISMATCH
        0xC000_0008 => ERROR_INVALID_HANDLE, // STATUS_INVALID_HANDLE
        _ => ERROR_INVALID_PARAMETER,
    };
    ctx.state.process.last_error = error;
    ctx.finish(u64::from(error == 0))
}
/// Handles `KERNEL32.dll!GetFileInformationByHandle`.
pub fn handle_get_file_information_by_handle(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine
        .read_rcx()
        .context("failed to read RCX for GetFileInformationByHandle")?;

    let info_va = engine
        .read_rdx()
        .context("failed to read RDX for GetFileInformationByHandle")?;

    let open_file = find_open_file(state, handle);
    let success = open_file.is_some() && info_va != 0;

    if let Some(open_file) = open_file.filter(|_| info_va != 0) {
        let file_size = open_file.size();
        let attributes = open_file.attributes();
        let times = open_file.times();
        let file_id = open_file.file_id();
        // One shared-lock borrow instead of ten per-field writes. The view
        // starts zeroed, which covers the (empty) struct tail; every field
        // the old handler wrote is set explicitly below.
        with_typed_write::<ByHandleFileInformation, _, _>(engine, info_va, |info| {
            info.dw_file_attributes = attributes;
            (info.ft_creation_time_low, info.ft_creation_time_high) =
                filetime_parts(times.creation);
            (info.ft_last_access_time_low, info.ft_last_access_time_high) =
                filetime_parts(times.access);
            (info.ft_last_write_time_low, info.ft_last_write_time_high) =
                filetime_parts(times.write);
            info.dw_volume_serial_number = 0x1234_abcd;
            info.n_file_size_high =
                u32::try_from(file_size >> 32).context("open file size high does not fit u32")?;
            info.n_file_size_low = u32::try_from(file_size & 0xffff_ffff)
                .context("open file size low does not fit u32")?;
            info.n_number_of_links = 1;
            info.n_file_index_high = u32::try_from(file_id >> 32).unwrap_or(0);
            info.n_file_index_low = u32::try_from(file_id & 0xffff_ffff).unwrap_or(0);
            Ok(())
        })
        .context("failed to write BY_HANDLE_FILE_INFORMATION")?;

        state.process.last_error = 0;
    } else {
        state.process.last_error = ERROR_INVALID_HANDLE;
    }

    let return_value = u64::from(success);

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!GetFileSizeEx`.
pub fn handle_get_file_size_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine.read_rcx()?;
    let size_va = engine.read_rdx()?;
    let return_value = if let Some(open_file) = find_open_file(state, handle) {
        if size_va != 0 {
            write_guest_u64(engine, size_va, open_file.size())?;
        }
        state.process.last_error = 0;
        1
    } else {
        state.process.last_error = ERROR_INVALID_HANDLE;
        0
    };
    ctx.finish(return_value)
}
/// Byte offset of the `cursor` field inside a guest I/O table slot.
///
/// Slot layout (matches `crate::guest_io_host` and the runtime guest helper):
/// handle `+0`, data_va `+8`, size `+16`, cursor `+24`, flags `+32`.
const GUEST_IO_SLOT_CURSOR_OFFSET: u64 = 24;

/// Push an open file's cursor into its guest I/O table slot.
///
/// `SetFilePointerEx` moves the host-side cursor, but the next host-side
/// `ReadFile` pulls the cursor back from the guest table first
/// (`guest_io_host::sync_host_cursor_from_guest`). Without this push a host
/// seek is silently clobbered by the stale pre-seek table value and the
/// following read lands at the wrong offset — the DOOM Retro WAD-directory
/// read regression. Files without a guest slot are no-ops.
fn sync_cursor_to_guest_table(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &WinApiState,
    handle: u64,
) -> Result<()> {
    let Some(cfg) = state.file_io.guest_io.as_ref() else {
        return Ok(());
    };
    let Some(file) = find_open_file(state, handle) else {
        return Ok(());
    };
    let Some(slot_index) = file.guest_slot_index else {
        return Ok(());
    };
    let slot_index =
        usize::try_from(slot_index).context("guest I/O slot index does not fit usize")?;
    let slot_offset = slot_index
        .checked_mul(crate::guest_io_host::GUEST_IO_SLOT_SIZE)
        .context("guest I/O slot offset overflow")?;
    let slot_offset =
        u64::try_from(slot_offset).context("guest I/O slot offset does not fit u64")?;
    let cursor_va = cfg
        .table_va
        .checked_add(slot_offset)
        .context("guest I/O slot cursor address overflow")?
        .checked_add(GUEST_IO_SLOT_CURSOR_OFFSET)
        .context("guest I/O slot cursor field overflow")?;
    write_guest_u64(engine, cursor_va, file.cursor)
}

/// Handles `KERNEL32.dll!SetFilePointerEx`.
pub fn handle_set_file_pointer_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine.read_rcx()?;
    // Win64: DistanceToMove is LARGE_INTEGER by value in RDX (signed 64-bit).
    let distance_raw = engine.read_rdx()?;
    let distance = i64::from_le_bytes(distance_raw.to_le_bytes());
    // SetFilePointerEx(hFile, liDistanceToMove, lpNewFilePointer, dwMoveMethod):
    // R8 = lpNewFilePointer (output pointer), R9 = dwMoveMethod.
    let new_pos_va = engine.read_r8()?;
    let move_method = engine.read_r9()?;

    let valid_method =
        move_method == FILE_BEGIN || move_method == FILE_CURRENT || move_method == FILE_END;
    let return_value = if !is_open_file_handle(state, handle) {
        state.process.last_error = ERROR_INVALID_HANDLE;
        0
    } else if !valid_method {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        0
    } else {
        let open_file = find_open_file_mut(state, handle)
            .context("open file vanished during SetFilePointerEx")?;
        let file_size = open_file.size();
        let base = if move_method == FILE_BEGIN {
            0_i64
        } else if move_method == FILE_CURRENT {
            i64::try_from(open_file.cursor).unwrap_or(0)
        } else {
            i64::try_from(file_size).unwrap_or(0)
        };
        let new_position = base.saturating_add(distance);
        if new_position < 0 {
            state.process.last_error = ERROR_INVALID_PARAMETER;
            0
        } else {
            let new_cursor = u64::try_from(new_position).unwrap_or(0);
            open_file.cursor = new_cursor;
            if new_pos_va != 0 {
                write_guest_u64(engine, new_pos_va, new_cursor)?;
            }
            // Keep the guest I/O table cursor in sync with this host-side seek
            // so a subsequent host-side ReadFile (which pulls the table cursor
            // first) does not clobber the seek. Best-effort: no guest slot is
            // a no-op.
            let _ = sync_cursor_to_guest_table(engine, state, handle).ok();
            state.process.last_error = 0;
            1
        }
    };
    ctx.finish(return_value)
}
/// `FILE_INFO_BY_HANDLE_CLASS` values `SetFileInformationByHandle` answers.
/// Only the ones a caller cannot learn another way are listed: the file-id and
/// link classes are handled by `GetFileInformationByHandleEx`-style queries
/// nowhere in WIE, and an unknown class must fail, not be guessed.
const FILE_BASIC_INFO_CLASS: u64 = 0;
const FILE_RENAME_INFO_CLASS: u64 = 3;
const FILE_DISPOSITION_INFO_CLASS: u64 = 4;
const FILE_ALLOCATION_INFO_CLASS: u64 = 5;
const FILE_END_OF_FILE_INFO_CLASS: u64 = 6;
const FILE_DISPOSITION_INFO_EX_CLASS: u64 = 21;

/// Byte width of `FILE_BASIC_INFO` (winbase.h, x64): four `LARGE_INTEGER`
/// timestamps then `FileAttributes`.
const FILE_BASIC_INFO_SIZE: u64 = 40;
/// `FILE_DISPOSITION_INFO_EX` flag: the file is deleted when it is closed.
const FILE_DISPOSITION_FLAG_DELETE: u32 = 0x1;
/// `FILE_DISPOSITION_INFO_EX` flag: the delete is POSIX-style (the handle
/// keeps working on the unlinked file).
const FILE_DISPOSITION_FLAG_POSIX_SEMANTICS: u32 = 0x2;
/// `FILE_DISPOSITION_INFO_EX` flag: delete at handle close rather than now.
const FILE_DISPOSITION_FLAG_ON_CLOSE: u32 = 0x8;

/// Handles `KERNEL32.dll!SetFileInformationByHandle`.
///
/// The classes a caller reaches through a handle it already holds — and which
/// therefore have no other Win32 spelling — are answered here: `FileBasicInfo`
/// (sets the times; attributes follow the host file), `FileRenameInfo` (renames through the VFS, like `MoveFileEx`, and
/// re-points the open handle at the new path), `FileDispositionInfo` /
/// `FileDispositionInfoEx` (mark the handle's file for deletion at close, the
/// same flag `FILE_FLAG_DELETE_ON_CLOSE` sets), `FileAllocationInfo` (accepted:
/// no allocation is reserved) and `FileEndOfFileInfo` (`SetEndOfFile` with an
/// explicit length). Everything else is `ERROR_INVALID_PARAMETER`, which is
/// what Windows answers for a class the file does not support — a plausible
/// success would let a caller believe an operation happened.
pub fn handle_set_file_information_by_handle(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let handle = engine.read_rcx()?;
    let class = engine.read_rdx()? & u64::from(u32::MAX);
    let info_va = engine.read_r8()?;
    let info_len = engine.read_r9()? & u64::from(u32::MAX);

    if info_va == 0 {
        ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }
    let return_value = set_file_information(ctx, handle, class, info_va, info_len)?;
    ctx.finish(return_value)
}

/// The body of `SetFileInformationByHandle`, shared with `NtSetInformationFile`
/// (whose information structs have the same layouts): apply `class` to
/// `handle`, and answer the `BOOL` with the last error set.
pub(crate) fn set_file_information(
    ctx: &mut HandlerContext<'_>,
    handle: u64,
    class: u64,
    info_va: u64,
    info_len: u64,
) -> Result<u64> {
    Ok(match class {
        FILE_BASIC_INFO_CLASS => set_basic_info(ctx, handle, info_va, info_len)?,
        FILE_RENAME_INFO_CLASS => set_rename_info(ctx, handle, info_va, info_len)?,
        FILE_DISPOSITION_INFO_CLASS => set_disposition_info(ctx, handle, info_va, info_len)?,
        FILE_DISPOSITION_INFO_EX_CLASS => set_disposition_info_ex(ctx, handle, info_va, info_len)?,
        FILE_ALLOCATION_INFO_CLASS => {
            // The size is a hint: WIE backs files with host files and a
            // `Vec<u8>`, and neither reserves. Accepted so a caller's
            // preallocate-then-write sequence is not refused.
            if info_len < 8 || !is_open_file_handle(ctx.state, handle) {
                ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
                0
            } else {
                ctx.state.process.last_error = 0;
                1
            }
        }
        FILE_END_OF_FILE_INFO_CLASS => set_end_of_file_info(ctx, handle, info_va, info_len)?,
        _ => {
            ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
            0
        }
    })
}

/// `FileBasicInfo`: four timestamps and the attribute word, 0 meaning "leave
/// unchanged". `ChangeTime` and the attributes follow the host file.
fn set_basic_info(
    ctx: &mut HandlerContext<'_>,
    handle: u64,
    info_va: u64,
    info_len: u64,
) -> Result<u64> {
    if info_len < FILE_BASIC_INFO_SIZE || !is_open_file_handle(ctx.state, handle) {
        ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
        return Ok(0);
    }
    let mut buffer = [0_u8; FILE_BASIC_INFO_SIZE as usize];
    ctx.engine.mem_read(info_va, &mut buffer)?;
    let time = |at: usize| {
        buffer
            .get(at..at + 8)
            .and_then(|bytes| bytes.try_into().ok())
            .map_or(0, u64::from_le_bytes)
    };
    Ok(set_open_file_times(
        ctx.state,
        handle,
        time(0),
        time(8),
        time(16),
    ))
}

/// Set the times of the open file `handle`, and answer the `BOOL` with the last
/// error set. 0 and the two "stop updating" values (-1, -2) change nothing.
pub(crate) fn set_open_file_times(
    state: &mut WinApiState,
    handle: u64,
    creation: u64,
    access: u64,
    write: u64,
) -> u64 {
    // Buffered bytes go to the host first, or the close would write them later
    // and overwrite the time set here.
    persist_open_file_to_host(state, handle);
    let Some(open_file) = find_open_file(state, handle) else {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return 0;
    };
    let given = |time: u64| (time != 0 && time < u64::MAX - 1).then_some(time);
    let failed = open_file.host_path.as_deref().and_then(|host| {
        crate::vfs::set_host_file_times(host, given(creation), given(access), given(write)).err()
    });
    if let Some(error) = failed {
        tracing::warn!(handle, %error, "file times not set");
        state.process.last_error = ERROR_ACCESS_DENIED;
        return 0;
    }
    state.process.last_error = 0;
    1
}

/// `FileRenameInfo`: `ReplaceIfExists`, `RootDirectory`, `FileNameLength` and
/// the UTF-16 name.
///
/// x64 layout (winbase.h): the union of `ReplaceIfExists`/`Flags` is one byte
/// at 0, `RootDirectory` at 8, `FileNameLength` at 16 and `FileName` at 20.
/// Renaming a *file-backed* open handle is the case that matters (a write-temp
/// -then-rename sequence renames the very file it has open): the handle is
/// re-pointed at the new guest path once the VFS rename lands, or the next
/// flush would recreate the old name.
fn set_rename_info(
    ctx: &mut HandlerContext<'_>,
    handle: u64,
    info_va: u64,
    info_len: u64,
) -> Result<u64> {
    const RENAME_INFO_FIXED: u64 = 20;
    if info_len < RENAME_INFO_FIXED + 2 {
        ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
        return Ok(0);
    }
    if !is_open_file_handle(ctx.state, handle) {
        ctx.state.process.last_error = ERROR_INVALID_HANDLE;
        return Ok(0);
    }
    let mut header = [0_u8; RENAME_INFO_FIXED as usize];
    ctx.engine.mem_read(info_va, &mut header)?;
    let root_directory = u64::from_le_bytes(header[8..16].try_into().unwrap_or_default());
    let name_length = u32::from_le_bytes(header[16..20].try_into().unwrap_or_default());
    let available = info_len.saturating_sub(RENAME_INFO_FIXED);
    let bytes_to_read = u64::from(name_length).min(available);
    let Ok(units) = usize::try_from(bytes_to_read / 2) else {
        ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
        return Ok(0);
    };
    let mut name_bytes = vec![0_u8; units.saturating_mul(2)];
    if units > 0 {
        ctx.engine
            .mem_read(info_va.saturating_add(RENAME_INFO_FIXED), &mut name_bytes)?;
    }
    let mut name_units: Vec<u16> = name_bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    while name_units.last().copied() == Some(0) {
        name_units.pop();
    }
    let name = String::from_utf16_lossy(&name_units);
    if name.is_empty() {
        ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
        return Ok(0);
    }
    // A name relative to `RootDirectory` is resolved against the directory
    // handle's guest path; an absolute one against the session cwd.
    let (from, target) = {
        let Some(open_file) = find_open_file(ctx.state, handle) else {
            ctx.state.process.last_error = ERROR_INVALID_HANDLE;
            return Ok(0);
        };
        let from = open_file.path.to_string();
        let target = if root_directory != 0 {
            match find_open_file(ctx.state, root_directory) {
                Some(directory) if directory.is_directory() => {
                    format!("{}\\{}", directory.path.trim_end_matches('\\'), name)
                }
                _ => {
                    ctx.state.process.last_error = ERROR_INVALID_HANDLE;
                    return Ok(0);
                }
            }
        } else {
            name
        };
        (from, target)
    };
    let renamed = super::file_io::finish_move_file(ctx.state, &from, &target);
    if renamed == 0 {
        tracing::warn!(from = %from, to = %target, "SetFileInformationByHandle: rename refused");
        return Ok(0);
    }
    // Re-point the open handle at the file's new names, so a later flush
    // writes there instead of resurrecting the old path.
    ctx.state.file_io.sync_volumes();
    let cwd = ctx.state.file_io.cwd_utf8();
    let full = resolve_full_windows_path(&cwd, &target);
    let host = crate::vfs::guest_path_to_host(&ctx.state.file_io.volumes, &full)
        .map(|map| std::sync::Arc::from(map.host));
    if let Some(open_file) = find_open_file_mut(ctx.state, handle) {
        open_file.path = std::sync::Arc::from(full.as_str());
        if host.is_some() {
            open_file.host_path = host;
        }
    }
    tracing::debug!(handle, from = %from, to = %full, "SetFileInformationByHandle: FileRenameInfo");
    ctx.state.process.last_error = 0;
    Ok(1)
}

/// `FileDispositionInfo`: one `BOOLEAN DeleteFile`, the delete-pending flag
/// `FILE_FLAG_DELETE_ON_CLOSE` sets — the file goes away when its last handle
/// closes, and the handle keeps working until then.
fn set_disposition_info(
    ctx: &mut HandlerContext<'_>,
    handle: u64,
    info_va: u64,
    info_len: u64,
) -> Result<u64> {
    if info_len < 1 {
        ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
        return Ok(0);
    }
    if !is_open_file_handle(ctx.state, handle) {
        ctx.state.process.last_error = ERROR_INVALID_HANDLE;
        return Ok(0);
    }
    let mut flag = [0_u8; 1];
    ctx.engine.mem_read(info_va, &mut flag)?;
    let delete = flag.first().copied().unwrap_or(0) != 0;
    if !mark_delete_on_close(ctx.state, handle, delete) {
        return Ok(0);
    }
    tracing::debug!(
        handle,
        delete,
        "SetFileInformationByHandle: FileDispositionInfo"
    );
    ctx.state.process.last_error = 0;
    Ok(1)
}

/// Set or clear the delete-pending flag. A directory with entries is refused
/// here, where the caller can still see the error, not at the close.
fn mark_delete_on_close(state: &mut WinApiState, handle: u64, delete: bool) -> bool {
    let Some(open_file) = find_open_file_mut(state, handle) else {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return false;
    };
    if delete
        && let Some(mut entries) = open_file
            .host_path
            .as_deref()
            .and_then(|host| std::fs::read_dir(host).ok())
        && entries.next().is_some()
    {
        state.process.last_error = ERROR_DIR_NOT_EMPTY;
        return false;
    }
    open_file.delete_on_close = delete;
    true
}

/// `FileDispositionInfoEx`: a `DWORD` flag word.
///
/// `DELETE|ON_CLOSE` is the same deferred delete as `FileDispositionInfo`.
/// `DELETE` with `POSIX_SEMANTICS` unlinks now on Windows; WIE's files are
/// host files behind a guest path, so the closest faithful answer is the same
/// deferred delete — recorded as such rather than refused, because a caller
/// that asked for POSIX semantics gets its file removed either way.
fn set_disposition_info_ex(
    ctx: &mut HandlerContext<'_>,
    handle: u64,
    info_va: u64,
    info_len: u64,
) -> Result<u64> {
    if info_len < 4 {
        ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
        return Ok(0);
    }
    if !is_open_file_handle(ctx.state, handle) {
        ctx.state.process.last_error = ERROR_INVALID_HANDLE;
        return Ok(0);
    }
    let mut word = [0_u8; 4];
    ctx.engine.mem_read(info_va, &mut word)?;
    let flags = u32::from_le_bytes(word);
    let delete = flags & FILE_DISPOSITION_FLAG_DELETE != 0;
    if delete
        && flags & FILE_DISPOSITION_FLAG_ON_CLOSE == 0
        && flags & FILE_DISPOSITION_FLAG_POSIX_SEMANTICS != 0
    {
        tracing::debug!(
            handle,
            "SetFileInformationByHandle: POSIX-semantics delete deferred to close"
        );
    }
    if !mark_delete_on_close(ctx.state, handle, delete) {
        return Ok(0);
    }
    ctx.state.process.last_error = 0;
    Ok(1)
}

/// `FileEndOfFileInfo`: one `LARGE_INTEGER EndOfFile` — `SetEndOfFile` with an
/// explicit length instead of the handle's cursor.
fn set_end_of_file_info(
    ctx: &mut HandlerContext<'_>,
    handle: u64,
    info_va: u64,
    info_len: u64,
) -> Result<u64> {
    if info_len < 8 {
        ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
        return Ok(0);
    }
    if !is_open_file_handle(ctx.state, handle) {
        ctx.state.process.last_error = ERROR_INVALID_HANDLE;
        return Ok(0);
    }
    let mut buffer = [0_u8; 8];
    ctx.engine.mem_read(info_va, &mut buffer)?;
    let length = u64::from_le_bytes(buffer);
    let resized = resize_open_file(ctx, handle, length)?;
    Ok(resized)
}

/// Handles `KERNEL32.dll!SetEndOfFile` — truncate (or extend) at the cursor.
pub fn handle_set_end_of_file(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    // `SetFilePointerEx` runs as an in-guest stub; truncating at the stale host
    // cursor cut Chromium's block files to 0 bytes.
    let _ = crate::guest_io_host::sync_host_cursor_from_guest(ctx.engine, ctx.state, handle).ok();
    let cursor = match find_open_file(ctx.state, handle) {
        Some(open_file) => open_file.cursor,
        None => {
            ctx.state.process.last_error = ERROR_INVALID_HANDLE;
            return ctx.finish(0);
        }
    };
    let resized = resize_open_file(ctx, handle, cursor)?;
    ctx.finish(resized)
}

/// Truncate or extend the open file `handle` to `length` bytes.
///
/// The body `SetEndOfFile` (at the handle's cursor) and `SetFileInformationByHandle`'s
/// `FileEndOfFileInfo` (at an explicit length) share — one implementation so a
/// streaming host file and a buffered guest file cannot diverge between them.
pub(crate) fn resize_open_file(
    ctx: &mut HandlerContext<'_>,
    handle: u64,
    length: u64,
) -> Result<u64> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    if !is_open_file_handle(state, handle) {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return Ok(0);
    }
    let (streaming, host, path, null_device) = {
        let open_file = find_open_file(state, handle).context("open file vanished")?;
        (
            open_file.streaming,
            open_file.host_path.clone(),
            open_file.path.clone(),
            open_file.null_device,
        )
    };
    if null_device {
        // The device holds nothing, so a resize at any length leaves it empty.
        // Reporting success keeps a caller's flush-and-truncate sequence moving.
    } else if is_loaded_image_path(state, &path) {
        // A mapped image's file cannot be resized on real Windows either: the
        // loader holds it for its section, and truncating it would corrupt the
        // running binary. The write-access open is refused already; this keeps
        // a handle obtained by any other route (an existing read-only handle,
        // `DuplicateHandle`) off the host image as well.
        state.process.last_error = ERROR_SHARING_VIOLATION;
        return Ok(0);
    } else if streaming {
        if let Some(host) = host {
            drop(crate::vfs::host_set_len(&host, length));
        }
    } else {
        if let Some(open_file) = find_open_file_mut(state, handle) {
            let len = usize::try_from(length).unwrap_or(0);
            open_file.bytes.resize(len, 0);
            // Buffered bytes mutated: the host file no longer matches them.
            open_file.host_dirty = true;
        }
        // Every handle on the file sees the new length, as on Windows.
        coherence::mirror_to_siblings(state, handle, None);
        coherence::publish_sibling_sizes(engine, state, handle);
        sync_open_bytes_to_virtual(state, &path, handle);
        persist_open_file_to_host(state, handle);
        // Publish the resized size into the guest handle table.
        let _ = crate::guest_io_host::sync_slot_from_host(engine, state, handle).ok();
    }
    state.process.last_error = 0;
    Ok(1)
}

/// Handles `KERNEL32.dll!FlushFileBuffers`.
pub(crate) fn file_attributes_for_path(state: &WinApiState, path: &str) -> u64 {
    let normalized = path.trim();
    if normalized.is_empty() {
        return INVALID_FILE_ATTRIBUTES;
    }

    let mounts_ref: Vec<(String, std::path::PathBuf)> = state
        .file_io
        .host_file_mounts
        .iter()
        .map(|m| (m.guest_path.clone(), m.host_path.clone()))
        .collect();
    let virtuals_ref: Vec<(String, usize)> = state
        .file_io
        .virtual_files
        .iter()
        .map(|v| (v.guest_path.clone(), v.bytes.len()))
        .collect();
    let ctx = crate::vfs::ResolveCtx {
        volumes: &state.file_io.volumes,
        main_module_path: &state.process.main_module_path,
        main_module_file_name: &state.process.main_module_file_name,
        host_file_mounts: &mounts_ref,
        virtual_files: &virtuals_ref,
        synthetic_dirs: crate::vfs::DEFAULT_SYNTHETIC_DIRS,
    };

    let stat = crate::vfs::stat_path(&ctx, normalized);
    match stat.kind {
        crate::vfs::PathKind::NotFound => INVALID_FILE_ATTRIBUTES,
        crate::vfs::PathKind::Directory => u64::from(stat.attributes),
        crate::vfs::PathKind::File => {
            if ctx.path_is_main_module(normalized) {
                FILE_ATTRIBUTE_ARCHIVE
            } else {
                u64::from(stat.attributes).max(FILE_ATTRIBUTE_ARCHIVE)
            }
        }
    }
}

/// Collect dir entries for a Find pattern (dir + mask).
pub(crate) fn collect_find_entries(
    state: &WinApiState,
    full_pattern: &str,
) -> Vec<crate::vfs::DirEntry> {
    let (dir, mask) = crate::vfs::split_find_pattern(full_pattern);
    collect_dir_entries(state, &dir, &mask)
}

/// List one directory (`dir`, an already-split guest path) filtered by `mask`.
///
/// The `NtQueryDirectoryFile` walk calls this directly: its `FileName` is a
/// mask relative to an open handle, with no pattern to split.
pub(crate) fn collect_dir_entries(
    state: &WinApiState,
    dir: &str,
    mask: &str,
) -> Vec<crate::vfs::DirEntry> {
    let mounts_ref: Vec<(String, std::path::PathBuf)> = state
        .file_io
        .host_file_mounts
        .iter()
        .map(|m| (m.guest_path.clone(), m.host_path.clone()))
        .collect();
    let virtuals_ref: Vec<(String, usize)> = state
        .file_io
        .virtual_files
        .iter()
        .map(|v| (v.guest_path.clone(), v.bytes.len()))
        .collect();
    let ctx = crate::vfs::ResolveCtx {
        volumes: &state.file_io.volumes,
        main_module_path: &state.process.main_module_path,
        main_module_file_name: &state.process.main_module_file_name,
        host_file_mounts: &mounts_ref,
        virtual_files: &virtuals_ref,
        synthetic_dirs: crate::vfs::DEFAULT_SYNTHETIC_DIRS,
    };
    crate::vfs::list_dir_filtered(&ctx, dir, mask)
}

/// The (low, high) `DWORD` pair the Win32 structs keep a `FILETIME` in.
pub(crate) fn filetime_parts(filetime: u64) -> (u32, u32) {
    (
        u32::try_from(filetime & 0xffff_ffff).unwrap_or(0),
        u32::try_from(filetime >> 32).unwrap_or(0),
    )
}

/// Write shared `WIN32_FIND_DATA{A,W}` header fields (not the name).
///
/// Layout (minwinbase.h) — **not** `BY_HANDLE_FILE_INFORMATION`:
/// ```text
/// 0  dwFileAttributes
/// 4  ftCreationTime / 12 ftLastAccessTime / 20 ftLastWriteTime
/// 28 nFileSizeHigh / 32 nFileSizeLow
/// 36 dwReserved0 / 40 dwReserved1
/// 44 cFileName[MAX_PATH]
/// ```
pub(crate) fn write_find_data(
    engine: &mut dyn wie_cpu::CpuEngine,
    find_data_va: u64,
    attributes: u32,
    file_size: u64,
    times: crate::vfs::FileTimes,
) -> Result<()> {
    if find_data_va == 0 {
        return Ok(());
    }

    // The 44-byte header goes through one typed write instead of a hand-built
    // byte array. The view starts zeroed, which covers dwReserved0/1 — the
    // old code zeroed them explicitly in the header array.
    with_typed_write::<FindDataHeader, _, _>(engine, find_data_va, |header| {
        header.dw_file_attributes = attributes;
        (header.ft_creation_time_low, header.ft_creation_time_high) =
            filetime_parts(times.creation);
        (
            header.ft_last_access_time_low,
            header.ft_last_access_time_high,
        ) = filetime_parts(times.access);
        (
            header.ft_last_write_time_low,
            header.ft_last_write_time_high,
        ) = filetime_parts(times.write);
        header.n_file_size_high = u32::try_from(file_size >> 32).unwrap_or(0);
        header.n_file_size_low = u32::try_from(file_size & 0xffff_ffff).unwrap_or(0);
        // dwReserved0 / dwReserved1 stay zero.
        Ok(())
    })
    .context("failed to write WIN32_FIND_DATA header")
}

pub(crate) fn write_find_data_w(
    engine: &mut dyn wie_cpu::CpuEngine,
    find_data_va: u64,
    file_name: &str,
    attributes: u32,
    file_size: u64,
    times: crate::vfs::FileTimes,
) -> Result<()> {
    write_find_data(engine, find_data_va, attributes, file_size, times)?;

    if find_data_va == 0 {
        return Ok(());
    }

    // cFileName is at offset 44 (after dwReserved1); cAlternateFileName[14]
    // starts at 44 + MAX_PATH*2 = 564.
    let file_name_address = checked_address(
        find_data_va,
        FIND_DATA_FILE_NAME_OFFSET,
        "WIN32_FIND_DATAW.cFileName",
    );
    let alt_name_address = checked_address(
        find_data_va,
        FIND_DATA_W_ALT_NAME_OFFSET,
        "WIN32_FIND_DATAW.cAlternateFileName",
    );

    let mut bytes = Vec::new();
    for unit in file_name.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes.extend_from_slice(&0_u16.to_le_bytes());

    engine
        .mem_write(file_name_address, &bytes)
        .context("failed to write WIN32_FIND_DATAW.cFileName")?;
    write_guest_u16(engine, alt_name_address, 0)?;

    Ok(())
}

pub(crate) fn write_find_data_a(
    engine: &mut dyn wie_cpu::CpuEngine,
    find_data_va: u64,
    file_name: &str,
    attributes: u32,
    file_size: u64,
    times: crate::vfs::FileTimes,
) -> Result<()> {
    write_find_data(engine, find_data_va, attributes, file_size, times)?;

    if find_data_va == 0 {
        return Ok(());
    }

    // Same header as W; cFileName is CHAR[MAX_PATH] at offset 44.
    let file_name_address = checked_address(
        find_data_va,
        FIND_DATA_FILE_NAME_OFFSET,
        "WIN32_FIND_DATAA.cFileName",
    );
    let alt_name_address = checked_address(
        find_data_va,
        FIND_DATA_A_ALT_NAME_OFFSET,
        "WIN32_FIND_DATAA.cAlternateFileName",
    );

    let mut bytes = crate::vfs::encode_acp(file_name);
    bytes.push(0);

    engine
        .mem_write(file_name_address, &bytes)
        .context("failed to write WIN32_FIND_DATAA.cFileName")?;
    engine
        .mem_write(alt_name_address, &[0_u8])
        .context("failed to write WIN32_FIND_DATAA.cAlternateFileName")?;

    Ok(())
}

pub(crate) fn finish_find_first(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    pattern: &str,
    find_data_va: u64,
    unicode: bool,
) -> Result<u64> {
    if pattern.trim().is_empty() {
        state.process.last_error = ERROR_FILE_NOT_FOUND;
        return Ok(INVALID_HANDLE_VALUE);
    }

    let cwd = state.file_io.cwd_utf8();
    let full_pattern = resolve_full_windows_path(&cwd, pattern);
    let entries_vec = collect_find_entries(state, &full_pattern);
    if entries_vec.is_empty() {
        state.process.last_error = ERROR_FILE_NOT_FOUND;
        return Ok(INVALID_HANDLE_VALUE);
    }

    let mut entries: std::collections::VecDeque<_> = entries_vec.into();
    let first = entries
        .pop_front()
        .context("find entries went empty after non-empty check")?;
    if unicode {
        write_find_data_w(
            engine,
            find_data_va,
            &first.name,
            first.attributes,
            first.size,
            first.times,
        )?;
    } else {
        write_find_data_a(
            engine,
            find_data_va,
            &first.name,
            first.attributes,
            first.size,
            first.times,
        )?;
    }

    let handle = state.file_io.next_find_handle.as_u64();
    state.file_io.next_find_handle = crate::FindFileHandle::from(
        state
            .file_io
            .next_find_handle
            .as_u64()
            .checked_add(1)
            .context("find handle overflow")?,
    );

    state.file_io.find_handles.push(FindHandle {
        handle,
        pattern: full_pattern,
        remaining: entries,
    });
    state.process.last_error = 0;
    Ok(handle)
}

pub(crate) fn finish_find_next(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    find_handle: u64,
    find_data_va: u64,
    unicode: bool,
) -> Result<u64> {
    let Some(slot) = state
        .file_io
        .find_handles
        .iter_mut()
        .find(|h| h.handle == find_handle)
    else {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return Ok(0);
    };

    let Some(next) = slot.remaining.pop_front() else {
        state.process.last_error = ERROR_NO_MORE_FILES;
        return Ok(0);
    };
    if unicode {
        write_find_data_w(
            engine,
            find_data_va,
            &next.name,
            next.attributes,
            next.size,
            next.times,
        )?;
    } else {
        write_find_data_a(
            engine,
            find_data_va,
            &next.name,
            next.attributes,
            next.size,
            next.times,
        )?;
    }
    state.process.last_error = 0;
    Ok(1)
}

pub(crate) fn finish_create_file(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    file_name: &str,
    desired_access: u64,
    creation_disposition: u64,
    flags_and_attributes: u32,
    api_name: &str,
) -> u64 {
    // Directories are not regular files. Opening one with FILE_LIST_DIRECTORY
    // (0x1 — the FILE_READ_DATA value aliased for directory handles) succeeds
    // as a ReadDirectoryChangesW anchor; anything else falls through to the
    // regular open, which cannot load a directory's bytes.
    if (desired_access & FILE_LIST_DIRECTORY) != 0
        && let Some(handle) = crate::kernel32::file_stages::timed_dir_probe(|| {
            open_directory_for_watch(state, file_name)
        })
    {
        state.process.last_error = 0;
        tracing::info!(
            path = %file_name,
            desired_access,
            creation_disposition,
            handle,
            "{api_name} (directory watch anchor)"
        );
        return handle;
    }

    // `FILE_FLAG_BACKUP_SEMANTICS` is how Win32 opens a directory at all:
    // libuv's `stat`/`lstat` (and so Node's `realpath`, which walks every
    // component from the drive root) open each directory this way and query
    // the handle. Only an existing directory qualifies, and only for a
    // disposition that opens rather than creates.
    if (flags_and_attributes & FILE_FLAG_BACKUP_SEMANTICS) != 0
        && matches!(creation_disposition, OPEN_EXISTING | OPEN_ALWAYS)
        && let Some((handle, _, _)) = open_directory_handle(state, file_name)
    {
        state.process.last_error = 0;
        tracing::debug!(
            path = %file_name,
            desired_access,
            handle,
            "{api_name} (directory)"
        );
        return handle;
    }

    let return_value = match crate::kernel32::file_stages::timed_open(|| {
        open_or_create_guest_path(state, file_name, desired_access, creation_disposition)
    }) {
        Ok(OpenFileOutcome::Handle(handle)) => {
            state.process.last_error = 0;
            handle
        }
        Ok(OpenFileOutcome::HandleCreated(handle)) => {
            // OPEN_ALWAYS / CREATE_ALWAYS created a new file (docs: GetLastError may be 0).
            state.process.last_error = 0;
            handle
        }
        Ok(OpenFileOutcome::HandleExists(handle)) => {
            // Microsoft Learn: CREATE_ALWAYS / OPEN_ALWAYS set ERROR_ALREADY_EXISTS
            // when the named file already existed.
            if creation_disposition == CREATE_ALWAYS || creation_disposition == OPEN_ALWAYS {
                state.process.last_error = ERROR_ALREADY_EXISTS;
            } else {
                state.process.last_error = 0;
            }
            handle
        }
        Err(win_error) => {
            // Not-found on an OPEN_EXISTING probe is a routine existence
            // check (e.g. a game scanning for its data files), and
            // ERROR_FILE_EXISTS on CREATE_NEW is the same class of routine
            // probe: a temp-name generator (DOOM Retro's CRT temp file walks
            // `<prefix>.0 … <prefix>.z` until a name is free) expects the
            // collision and retries with the next candidate. Keep both out of
            // the error channel; anything else is a real failure.
            if (win_error == ERROR_FILE_NOT_FOUND && creation_disposition == OPEN_EXISTING)
                || (win_error == ERROR_FILE_EXISTS && creation_disposition == CREATE_NEW)
            {
                tracing::debug!(
                    path = %file_name,
                    desired_access,
                    win_error,
                    "{api_name} probe rejected"
                );
            } else {
                tracing::error!(
                    path = %file_name,
                    desired_access,
                    creation_disposition,
                    win_error,
                    "{api_name} open failed"
                );
            }
            state.process.last_error = win_error;
            INVALID_HANDLE_VALUE
        }
    };

    if return_value != INVALID_HANDLE_VALUE {
        // `FILE_FLAG_DELETE_ON_CLOSE` names the file for deletion when its last
        // handle closes. The CRT's `tmpfile()` opens with it (and with DELETE
        // access), so dropping the flag leaks one temp file per call.
        if (flags_and_attributes & open::FILE_FLAG_DELETE_ON_CLOSE) != 0
            && let Some(open_file) = find_open_file_mut(state, return_value)
        {
            open_file.delete_on_close = true;
        }
        if let Some(open_file) = find_open_file_mut(state, return_value) {
            open_file.granted_access = open::granted_file_access(
                u32::try_from(desired_access & u64::from(u32::MAX)).unwrap_or(0),
            );
        }
        if open::is_append_only(desired_access)
            && let Some(open_file) = find_open_file_mut(state, return_value)
        {
            open_file.append_only = true;
        }
        tracing::info!(
            path = %file_name,
            desired_access,
            creation_disposition,
            handle = return_value,
            "{api_name}"
        );
        // Best-effort teardown: failure to register the mirror is not fatal —
        // the guest I/O accelerator simply falls back to the host path.
        let _ = crate::kernel32::file_stages::timed_register(|| {
            crate::guest_io_host::register_open_file(engine, state, return_value).ok()
        });
        // A truncating open emptied the file for every other handle on it
        // (`mirror_to_siblings`); their in-guest `GetFileSize` must agree.
        if creation_disposition == CREATE_ALWAYS || creation_disposition == TRUNCATE_EXISTING {
            coherence::publish_sibling_sizes(engine, state, return_value);
        }
    }

    return_value
}

/// `FILE_LIST_DIRECTORY` — the `CreateFileW` access right that real Windows
/// requires to read directory change notifications. Aliases `FILE_READ_DATA`
/// (0x1) for directory handles.
const FILE_LIST_DIRECTORY: u64 = 0x1;

/// Open an existing mapped directory as a `ReadDirectoryChangesW` anchor.
///
/// Real Windows returns a directory handle for `CreateFileW(path,
/// FILE_LIST_DIRECTORY, ...)`. We have no host handle for directories, so the
/// "handle" is an [`OpenGuestFile`] with empty bytes whose `host_path` is the
/// directory; `ReadDirectoryChangesW` resolves handle → host path. A watch
/// object is pre-created (watcher not started) so the read can find it
/// without touching the kernel-object table.
///
/// Returns `None` when the path is not an existing mapped directory — the
/// caller falls through to the regular file-open path, which reports the
/// normal error.
/// Open an existing guest directory as a handle with no contents: the
/// handle's host path is the directory, which is what makes it report
/// `FILE_ATTRIBUTE_DIRECTORY`. Returns the handle, its full guest path and
/// its host path.
fn open_directory_handle(
    state: &mut WinApiState,
    file_name: &str,
) -> Option<(u64, String, std::path::PathBuf)> {
    if file_name.is_empty() {
        return None;
    }
    state.file_io.sync_volumes();
    let cwd = state.file_io.cwd_utf8();
    let full_path = resolve_full_windows_path(&cwd, file_name);
    let host_path = crate::kernel32::file_io::watch::resolve_watch_host_path(state, &full_path)?;
    let handle = allocate_open_file_ex(
        state,
        &full_path,
        Vec::new(),
        Some(host_path.clone()),
        false,
    )
    .ok()?;
    Some((handle, full_path, host_path))
}

fn open_directory_for_watch(state: &mut WinApiState, file_name: &str) -> Option<u64> {
    let (handle, full_path, host_path) = open_directory_handle(state, file_name)?;
    state.kernel.sync.watch_handles.insert(
        handle,
        std::sync::Arc::new(crate::sync_obj::DirectoryWatchObject::new(
            &full_path, host_path,
        )),
    );
    Some(handle)
}

/// Stat a guest path using the VFS, building the resolve context from state.
pub(crate) fn stat_guest_path(state: &WinApiState, full_path: &str) -> crate::vfs::PathStat {
    let mounts_ref: Vec<(String, std::path::PathBuf)> = state
        .file_io
        .host_file_mounts
        .iter()
        .map(|m| (m.guest_path.clone(), m.host_path.clone()))
        .collect();
    let virtuals_ref: Vec<(String, usize)> = state
        .file_io
        .virtual_files
        .iter()
        .map(|v| (v.guest_path.clone(), v.bytes.len()))
        .collect();
    let ctx = crate::vfs::ResolveCtx {
        volumes: &state.file_io.volumes,
        main_module_path: &state.process.main_module_path,
        main_module_file_name: &state.process.main_module_file_name,
        host_file_mounts: &mounts_ref,
        virtual_files: &virtuals_ref,
        synthetic_dirs: crate::vfs::DEFAULT_SYNTHETIC_DIRS,
    };
    crate::vfs::stat_path(&ctx, full_path)
}

pub(crate) fn temp_name_id_u32(id: u64) -> u32 {
    u32::try_from(id & 0xffff_ffff).unwrap_or(0)
}

pub(crate) fn finish_create_file_create_only(state: &mut WinApiState, guest_path: &str) {
    state.file_io.sync_volumes();
    let cwd = state.file_io.cwd_utf8();
    let full = resolve_full_windows_path(&cwd, guest_path);
    if let Some(map) = crate::vfs::guest_path_to_host(&state.file_io.volumes, &full) {
        drop(crate::vfs::create_host_file(&map.host));
    } else {
        ensure_virtual_file(state, &full);
    }
}

/// Write a fixed directory path into the caller's guest buffer with real
/// Windows buffer semantics (`Get{System,Windows}Directory` family): too-small
/// or NULL buffers return the required length including the NUL.
pub(crate) fn write_fixed_dir_w(
    ctx: &mut HandlerContext<'_>,
    dir: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    // `GetWindowsDirectoryW`/`GetSystemDirectoryW` take `(lpBuffer, uSize)` —
    // the reverse of `GetTempPathW`'s `(nBufferLength, lpBuffer)`.
    let buffer_va = engine.read_rcx()?;
    let buffer_len = engine.read_rdx()?;
    let units: Vec<u16> = dir.encode_utf16().collect();
    let required = u64::try_from(units.len().saturating_add(1)).unwrap_or(0);
    let return_value = if buffer_va == 0 || buffer_len < required {
        required
    } else {
        let mut units_with_nul = units;
        units_with_nul.push(0);
        write_guest_utf16_units(engine, buffer_va, &units_with_nul)?;
        u64::try_from(units_with_nul.len().saturating_sub(1)).unwrap_or(0)
    };
    ctx.finish(return_value)
}

pub(crate) fn write_fixed_dir_a(
    ctx: &mut HandlerContext<'_>,
    dir: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    // `(lpBuffer, uSize)` — see `write_fixed_dir_w`.
    let buffer_va = engine.read_rcx()?;
    let buffer_len = engine.read_rdx()?;
    let bytes = crate::vfs::encode_acp(dir);
    let required = u64::try_from(bytes.len().saturating_add(1)).unwrap_or(0);
    let return_value = if buffer_va == 0 || buffer_len < required {
        required
    } else {
        let mut out = bytes;
        out.push(0);
        engine.mem_write(buffer_va, &out)?;
        u64::try_from(out.len().saturating_sub(1)).unwrap_or(0)
    };
    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!FindFirstFileExW` — `FindFirstFileW` semantics with
/// the extended argument list (info level / search op / filter / flags are
/// accepted; the basic info level writes the same `WIN32_FIND_DATAW`).
pub fn handle_find_first_file_ex_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let pattern_va = engine
        .read_rcx()
        .context("failed to read RCX for FindFirstFileExW")?;
    let _info_level = engine.read_rdx()?;
    let find_data_va = engine
        .read_r8()
        .context("failed to read R8 for FindFirstFileExW")?;
    let _search_op = engine.read_r9()?;
    let pattern = read_wide_string_from_cpu(engine, pattern_va, 1024)?;
    let return_value = finish_find_first(engine, state, &pattern, find_data_va, true)?;
    ctx.finish(return_value)
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::kernel32::file_io::open::{OpenFileOutcome, open_or_create_guest_path};
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use crate::vfs::VolumeConfig;
    use wie_cpu::CpuEngine;

    /// Guest address of the `FILE_*_INFO` structure under test.
    const INFO_VA: u64 = 0x3000;

    /// `GENERIC_WRITE` — the access right the image guard tests with.
    const GENERIC_WRITE: u64 = 0x4000_0000;

    /// A temp bottle with `drive_c`, wired into the state's volumes the way a
    /// session wires `--root`.
    fn bottle_state(tag: &str, file: &str, bytes: &[u8]) -> (WinApiState, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("wie-sfibh-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(root.join("drive_c")).expect("create bottle");
        std::fs::write(root.join("drive_c").join(file), bytes).expect("seed file");
        let mut state = test_state_with_bump_heap();
        state.file_io.bottle_root = Some(root.clone());
        state.file_io.volumes = VolumeConfig {
            bottle_root: Some(root.clone()),
            drive_d_root: None,
        };
        (state, root)
    }

    /// Open `C:\<file>` on `state` and return its handle.
    fn open_file(state: &mut WinApiState, file: &str) -> u64 {
        match open_or_create_guest_path(state, &format!(r"C:\{file}"), 0, OPEN_EXISTING) {
            Ok(OpenFileOutcome::Handle(handle) | OpenFileOutcome::HandleExists(handle)) => handle,
            Ok(OpenFileOutcome::HandleCreated(_)) => panic!("the file already existed"),
            Err(code) => panic!("open failed with win32 error {code}"),
        }
    }

    fn dispatch(
        engine: &mut wie_cpu::IcedCpu,
        state: &mut WinApiState,
        handle: u64,
        class: u64,
        buffer_size: u64,
    ) -> u64 {
        engine.write_rcx(handle).ok();
        engine.write_rdx(class).ok();
        engine.write_r8(INFO_VA).ok();
        engine.write_r9(buffer_size).ok();
        handle_set_file_information_by_handle(&mut HandlerContext::new(
            engine,
            test_environment(),
            state,
        ))
        .expect("SetFileInformationByHandle")
        .return_value
    }

    /// `writeFileSync(path, "")`: the open empties the file, and no write
    /// follows that would persist it.
    #[test]
    fn a_truncating_open_empties_the_file_without_a_write() {
        for disposition in [CREATE_ALWAYS, TRUNCATE_EXISTING] {
            let tag = format!("trunc-{disposition}");
            let (mut state, root) = bottle_state(&tag, "t.txt", b"old content");
            let opened =
                open_or_create_guest_path(&mut state, r"C:\t.txt", GENERIC_WRITE, disposition);
            assert!(opened.is_ok());
            let on_disk = std::fs::read(root.join("drive_c/t.txt")).expect("read host file");
            assert!(on_disk.is_empty(), "disposition {disposition}");
            drop(std::fs::remove_dir_all(&root));
        }
    }

    /// `FileEndOfFileInfo` truncates and extends through the same resize the
    /// cursor-based `SetEndOfFile` uses, without moving the cursor.
    #[test]
    fn end_of_file_info_resizes_the_open_file() {
        let (mut state, _root) = bottle_state("eof", "data.bin", b"0123456789");
        let handle = open_file(&mut state, "data.bin");
        let mut engine = test_engine();
        engine
            .mem_write(INFO_VA, &4_u64.to_le_bytes())
            .expect("write length");
        assert_eq!(dispatch(&mut engine, &mut state, handle, 6, 8), 1);
        let file = find_open_file(&state, handle).expect("open file");
        assert_eq!(file.size(), 4);
        assert_eq!(&file.bytes, b"0123");
        assert_eq!(state.process.last_error, 0);

        // Extending zero-fills, as Windows does.
        engine
            .mem_write(INFO_VA, &6_u64.to_le_bytes())
            .expect("write length");
        assert_eq!(dispatch(&mut engine, &mut state, handle, 6, 8), 1);
        assert_eq!(
            &find_open_file(&state, handle).expect("open file").bytes,
            b"0123\0\0"
        );
    }

    /// Whether the guest can truncate a loaded image's file. On Windows it
    /// cannot: the loader holds the image's file with `FILE_SHARE_READ` only, so
    /// a write-access open fails with `ERROR_SHARING_VIOLATION`, and a mapped
    /// file cannot be resized. WIE loads images into guest memory and never maps
    /// them, so both routes used to land on the real host file — a VSCodium
    /// session truncated `VSCodium.exe` in the bottle to zero bytes that way.
    #[test]
    fn a_loaded_image_cannot_be_opened_for_write_or_resized() {
        for disposition in [TRUNCATE_EXISTING, CREATE_ALWAYS] {
            let (mut state, root) = bottle_state("image-open", "app.exe", b"MZimage");
            state.process.main_module_path = r"C:\app.exe".to_owned();
            state.process.main_module_file_name = "app.exe".to_owned();

            let refused =
                open_or_create_guest_path(&mut state, r"C:\app.exe", GENERIC_WRITE, disposition);
            assert_eq!(
                refused.err(),
                Some(ERROR_SHARING_VIOLATION),
                "disposition {disposition} must not open the loaded image for write"
            );
            assert_eq!(
                std::fs::read(root.join("drive_c").join("app.exe")).expect("read image"),
                b"MZimage".to_vec(),
                "the host image is untouched"
            );

            // Reading the image still works — the guard is write-only.
            assert!(
                open_or_create_guest_path(&mut state, r"C:\app.exe", 0, OPEN_EXISTING).is_ok(),
                "a read-only open of the image must still succeed"
            );
        }
    }

    /// The `SetEndOfFile` half of the same rule: a handle that reaches the image
    /// by another route (opened read-only here) cannot truncate it either.
    #[test]
    fn set_end_of_file_leaves_a_loaded_image_alone() {
        let (mut state, root) = bottle_state("image-eof", "app.exe", b"MZimage");
        state.process.main_module_path = r"C:\app.exe".to_owned();
        state.process.main_module_file_name = "app.exe".to_owned();
        let handle = open_file(&mut state, "app.exe");
        let mut engine = test_engine();
        engine.write_rcx(handle).ok();
        let resized = handle_set_end_of_file(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("SetEndOfFile");
        assert_eq!(resized.return_value, 0, "the resize is refused");
        assert_eq!(state.process.last_error, ERROR_SHARING_VIOLATION);
        assert_eq!(
            std::fs::read(root.join("drive_c").join("app.exe")).expect("read image"),
            b"MZimage".to_vec(),
            "the host image is untouched"
        );
    }

    /// The guard is about images, not about truncation: a plain guest file still
    /// truncates, host file included.
    #[test]
    fn set_end_of_file_still_truncates_a_plain_guest_file() {
        let (mut state, root) = bottle_state("plain-eof", "notes.txt", b"body");
        let handle = open_file(&mut state, "notes.txt");
        let mut engine = test_engine();
        engine.write_rcx(handle).ok();
        let resized = handle_set_end_of_file(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("SetEndOfFile");
        assert_eq!(resized.return_value, 1);
        assert_eq!(
            std::fs::metadata(root.join("drive_c").join("notes.txt"))
                .expect("stat notes")
                .len(),
            0,
            "a normal file is truncated through to the host"
        );
    }

    /// `FileBasicInfo` and `FileAllocationInfo` are accepted (they are hints
    /// WIE has nothing to apply) and move neither the bytes nor the size.
    #[test]
    fn basic_and_allocation_info_are_accepted_and_change_nothing() {
        let (mut state, _root) = bottle_state("basic", "data.bin", b"body");
        let handle = open_file(&mut state, "data.bin");
        let mut engine = test_engine();
        // FILE_BASIC_INFO: four timestamps then FileAttributes, all zero.
        engine
            .mem_write(INFO_VA, &[0_u8; 40])
            .expect("write basic info");
        assert_eq!(dispatch(&mut engine, &mut state, handle, 0, 40), 1);
        assert_eq!(state.process.last_error, 0);

        // A short buffer is a caller bug, not a silent success.
        assert_eq!(dispatch(&mut engine, &mut state, handle, 0, 16), 0);
        assert_eq!(state.process.last_error, ERROR_INVALID_PARAMETER);

        engine
            .mem_write(INFO_VA, &4096_u64.to_le_bytes())
            .expect("write allocation size");
        assert_eq!(dispatch(&mut engine, &mut state, handle, 5, 8), 1);
        let file = find_open_file(&state, handle).expect("open file");
        assert_eq!(file.size(), 4);
        assert_eq!(&file.bytes, b"body");
    }

    /// `FileDispositionInfo` sets and clears the delete-on-close flag the close
    /// path honours.
    #[test]
    fn disposition_info_toggles_delete_on_close() {
        let (mut state, _root) = bottle_state("disposition", "data.bin", b"body");
        let handle = open_file(&mut state, "data.bin");
        let mut engine = test_engine();
        engine.mem_write(INFO_VA, &[1_u8]).expect("write flag");
        assert_eq!(dispatch(&mut engine, &mut state, handle, 4, 1), 1);
        assert!(
            find_open_file(&state, handle)
                .expect("open file")
                .delete_on_close
        );

        engine.mem_write(INFO_VA, &[0_u8]).expect("write flag");
        assert_eq!(dispatch(&mut engine, &mut state, handle, 4, 1), 1);
        assert!(
            !find_open_file(&state, handle)
                .expect("open file")
                .delete_on_close
        );
    }

    /// `FileDispositionInfoEx` folds its flag word into the same flag.
    #[test]
    fn disposition_info_ex_honours_the_delete_flag() {
        let (mut state, _root) = bottle_state("disposition-ex", "data.bin", b"body");
        let handle = open_file(&mut state, "data.bin");
        let mut engine = test_engine();
        // FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_ON_CLOSE.
        engine
            .mem_write(INFO_VA, &0x9_u32.to_le_bytes())
            .expect("write flags");
        assert_eq!(dispatch(&mut engine, &mut state, handle, 21, 4), 1);
        assert!(
            find_open_file(&state, handle)
                .expect("open file")
                .delete_on_close
        );
    }

    /// `FileBasicInfo` stamps the host file, and 0 leaves a time alone: VS Code
    /// tells a file changed on disk by its modification time.
    #[test]
    fn basic_info_sets_the_times_it_names() {
        let (mut state, root) = bottle_state("times", "data.bin", b"body");
        let handle = open_file(&mut state, "data.bin");
        let before = find_open_file(&state, handle).expect("open file").times();
        // 2001-09-09T01:46:40Z.
        let write = 126_444_736_000_000_000_u64;
        let mut info = [0_u8; 40];
        info[16..24].copy_from_slice(&write.to_le_bytes());
        let mut engine = test_engine();
        engine.mem_write(INFO_VA, &info).expect("write info");
        assert_eq!(dispatch(&mut engine, &mut state, handle, 0, 40), 1);

        let after = find_open_file(&state, handle).expect("open file").times();
        assert_eq!(after.write, write);
        assert_eq!(after.access, before.access, "0 leaves the time alone");
        let host = std::fs::metadata(root.join("drive_c").join("data.bin")).expect("stat");
        assert_eq!(
            host.modified().expect("mtime"),
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000)
        );
    }

    /// A directory with entries is refused when it is marked, not at the close.
    #[test]
    fn a_directory_is_deleted_only_when_empty() {
        let (mut state, root) = bottle_state("rmdir", "data.bin", b"body");
        // The fixture counts from 0, which `CloseHandle` refuses.
        state.file_io.next_file_handle = crate::FileHandle::from(0x6700_0001);
        let host = root.join("drive_c").join("dir");
        std::fs::create_dir(&host).expect("mkdir");
        std::fs::write(host.join("inner"), b"x").expect("seed inner");
        let (handle, _, _) = open_directory_handle(&mut state, r"C:\dir").expect("open dir");
        let mut engine = test_engine();
        engine.mem_write(INFO_VA, &[1_u8]).expect("write flag");
        assert_eq!(dispatch(&mut engine, &mut state, handle, 4, 1), 0);
        assert_eq!(state.process.last_error, ERROR_DIR_NOT_EMPTY);

        std::fs::remove_file(host.join("inner")).expect("empty it");
        assert_eq!(dispatch(&mut engine, &mut state, handle, 4, 1), 1);
        engine.write_rcx(handle).ok();
        handle_close_handle(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("CloseHandle");
        assert!(!host.exists(), "the closed directory is gone");
    }

    /// `FileRenameInfo` renames through the VFS and re-points the open handle,
    /// so the next flush lands on the new name instead of recreating the old.
    #[test]
    fn rename_info_renames_the_file_and_repoints_the_handle() {
        let (mut state, root) = bottle_state("rename", "before.txt", b"renamed bytes");
        let handle = open_file(&mut state, "before.txt");
        let mut engine = test_engine();

        // `RootDirectory == 0` with a relative name resolves against the cwd,
        // as on Windows; a caller renaming into a specific path passes the
        // full name, which is what this covers.
        let name = r"C:\after.txt";
        let mut info = vec![0_u8; 20];
        info[0] = 1; // ReplaceIfExists
        let units: Vec<u16> = name.encode_utf16().collect();
        info[16..20].copy_from_slice(&(u32::try_from(units.len() * 2).unwrap()).to_le_bytes());
        for unit in units {
            info.extend_from_slice(&unit.to_le_bytes());
        }
        let length = u64::try_from(info.len()).unwrap();
        engine.mem_write(INFO_VA, &info).expect("write rename info");

        assert_eq!(dispatch(&mut engine, &mut state, handle, 3, length), 1);
        assert_eq!(state.process.last_error, 0);
        assert!(
            !root.join("drive_c").join("before.txt").exists(),
            "the old name is gone"
        );
        assert_eq!(
            std::fs::read(root.join("drive_c").join("after.txt")).expect("read renamed"),
            b"renamed bytes".to_vec()
        );
        let file = find_open_file(&state, handle).expect("open file");
        assert_eq!(file.path.as_ref(), r"C:\after.txt");
        assert!(
            file.host_path
                .as_ref()
                .is_some_and(|path| path.ends_with("after.txt")),
            "the handle follows the file to its new host path"
        );
    }

    /// A class WIE does not model fails rather than pretending to have applied
    /// it, and so does a handle that names no open file.
    #[test]
    fn unmodelled_classes_and_stale_handles_fail() {
        let (mut state, _root) = bottle_state("unsupported", "data.bin", b"body");
        let handle = open_file(&mut state, "data.bin");
        let mut engine = test_engine();
        engine
            .mem_write(INFO_VA, &0_u64.to_le_bytes())
            .expect("write payload");
        assert_eq!(dispatch(&mut engine, &mut state, handle, 99, 8), 0);
        assert_eq!(state.process.last_error, ERROR_INVALID_PARAMETER);

        assert_eq!(dispatch(&mut engine, &mut state, 0xDEAD, 6, 8), 0);
        assert_eq!(state.process.last_error, ERROR_INVALID_HANDLE);
    }
}
