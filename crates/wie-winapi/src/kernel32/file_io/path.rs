use super::{
    Context, DUPLICATE_CLOSE_SOURCE, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_DRIVE,
    ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_PATH_NOT_FOUND, FAKE_STDERR_HANDLE,
    FAKE_STDIN_HANDLE, FAKE_STDOUT_HANDLE, HandlerContext, PATH_ARG_MAX, Result,
    WinApiHandlerResult, WinApiState, checked_address, get_user_profile_dir, low_u32,
    read_ansi_string_from_cpu, read_guest_utf16_lossy, read_u16, read_wide_string_from_cpu,
    write_guest_u64, write_guest_utf16_units,
};
use crate::capability::LastErrorAccess;
use crate::kernel32::ERROR_INVALID_FUNCTION;
use crate::win64_args::arg;

/// Handles `KERNEL32.dll!GetCurrentDirectoryW`.
///
/// Returns the stored guest cwd — always a confined volume path (`C:\…` in
/// the bottle, `D:\…` in the optional bridge). Buffer semantics match real
/// Windows: on success the return value is the length written excluding the
/// NUL; a buffer too small for path+NUL returns the required length including
/// the NUL and sets `ERROR_INSUFFICIENT_BUFFER`.
pub fn handle_get_current_directory_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let buffer_length = engine
        .read_rcx()
        .context("failed to read RCX for GetCurrentDirectoryW")?;

    let buffer_va = engine
        .read_rdx()
        .context("failed to read RDX for GetCurrentDirectoryW")?;

    let directory = state.file_io.current_directory_wide.clone();

    let character_count = u64::try_from(directory.len())
        .context("fake current directory length does not fit in u64")?;

    let required_with_nul = character_count
        .checked_add(1)
        .context("GetCurrentDirectoryW required size overflow")?;

    // Need nBufferLength > character_count so there is room for the NUL.
    let return_value = if buffer_va == 0 || buffer_length <= character_count {
        state.set_process_last_error(ERROR_INSUFFICIENT_BUFFER);
        required_with_nul
    } else {
        let mut encoded = directory;
        encoded.push(0);

        let byte_len = encoded
            .len()
            .checked_mul(std::mem::size_of::<u16>())
            .context("GetCurrentDirectoryW byte length overflow")?;

        let mut bytes = Vec::with_capacity(byte_len);

        for code_unit in encoded {
            bytes.extend_from_slice(&code_unit.to_le_bytes());
        }

        engine
            .mem_write(buffer_va, &bytes)
            .context("failed to write GetCurrentDirectoryW buffer")?;

        state.set_process_last_error(0);
        character_count
    };

    ctx.finish(return_value)
}
/// Shared body of `SetCurrentDirectoryA` / `SetCurrentDirectoryW`.
///
/// Stores only a guest directory that (a) confines to a configured volume
/// (C: bottle / D: bridge) and (b) exists as a host directory in that volume.
/// Relative names resolve against the current cwd first (MSDN). Failure codes
/// per real Windows: missing directory → `ERROR_PATH_NOT_FOUND`; unmapped
/// drive → `ERROR_INVALID_DRIVE`.
fn set_current_directory(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let api = if wide {
        "SetCurrentDirectoryW"
    } else {
        "SetCurrentDirectoryA"
    };
    let directory_va = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for SetCurrentDirectory")?;

    // A NULL pointer reads back as "" and fails below like real Windows.
    let directory = if wide {
        read_wide_string_from_cpu(ctx.engine, directory_va, PATH_ARG_MAX)
            .with_context(|| format!("failed to read {api} path"))?
    } else {
        read_ansi_string_from_cpu(ctx.engine, directory_va, PATH_ARG_MAX)
            .with_context(|| format!("failed to read {api} path"))?
    };

    let success = if directory.is_empty() {
        ctx.state.process.last_error = ERROR_PATH_NOT_FOUND;
        false
    } else {
        set_current_directory_impl(&mut *ctx.state, &directory)
    };

    let return_value = u64::from(success);

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!SetCurrentDirectoryW`.
pub fn handle_set_current_directory_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    set_current_directory(ctx, true)
}
/// Shared implementation for the GetLongPathName/GetShortPathName A/W quartet.
///
/// Real Windows resolves 8.3 short names to long names; WIE stores neither
/// form, so every variant returns the input unchanged. The `wide` flag picks
/// the W-string read/write pair; the A-pair goes through the ACP path.
fn handle_mock_long_short_path_impl(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let src = engine.read_rcx()?;
    let dst = engine.read_rdx()?;
    let dst_len = engine.read_r8()?;
    let path = if wide {
        read_wide_string_from_cpu(engine, src, 1024)?
    } else {
        read_ansi_string_from_cpu(engine, src, 1024)?
    };

    // Engine and capability in one call: two disjoint reborrows of `ctx`'s
    // fields, which is what `write_capped_string_*`'s narrowed parameter asks for.
    let written = if wide {
        write_capped_string_w(&mut *ctx.engine, &mut *ctx.state, &path, dst, dst_len)?
    } else {
        write_capped_string_a(&mut *ctx.engine, &mut *ctx.state, &path, dst, dst_len)?
    };
    ctx.finish(written)
}
/// Handles `KERNEL32.dll!GetLongPathNameW` — return same as input.
pub fn handle_get_long_path_name_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_mock_long_short_path_impl(ctx, true)
}
/// Handles `KERNEL32.dll!GetLongPathNameA` — return same as input.
pub fn handle_get_long_path_name_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_mock_long_short_path_impl(ctx, false)
}
/// Handles `KERNEL32.dll!GetShortPathNameW` — return same as input.
pub fn handle_get_short_path_name_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_mock_long_short_path_impl(ctx, true)
}
/// Handles `KERNEL32.dll!GetShortPathNameA` — return same as input.
pub fn handle_get_short_path_name_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_mock_long_short_path_impl(ctx, false)
}
/// Handles `KERNEL32.dll!GetUserProfileDirectoryW` — return profile path from bottle/env.
pub fn handle_get_user_profile_directory_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _h_profile = engine.read_rcx()?;
    let name_va = engine.read_rdx()?;
    let size_va = engine.read_r8()?;
    get_user_profile_dir(ctx, name_va, size_va, true)
}
/// Handles `KERNEL32.dll!GetUserProfileDirectoryA` — return profile path from bottle/env.
pub fn handle_get_user_profile_directory_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _h_profile = engine.read_rcx()?;
    let name_va = engine.read_rdx()?;
    let size_va = engine.read_r8()?;
    get_user_profile_dir(ctx, name_va, size_va, false)
}
/// The guest pid a `DuplicateHandle` process-handle argument names.
///
/// `NULL` and the pseudohandle constants (`(HANDLE)-1` `GetCurrentProcess`, and
/// `-2` / `-3`, which WIE's callers pass too — it models no process objects, so
/// every pseudohandle resolves to "this process") all mean the calling process.
/// Anything else must be a live `KernelObject::Process`, so a handle to a
/// **terminated** child is `ERROR_INVALID_HANDLE`, as on Windows:
/// `DuplicateHandle` into a dead process is not a thing you can do.
fn duplicate_process_pid(state: &WinApiState, handle: u64) -> std::result::Result<u32, u32> {
    if handle == 0 || handle >= u64::MAX - 2 {
        return Ok(state.process.process_id);
    }
    match state.kernel.sync.process_by_handle(handle) {
        Some(process) if !process.is_finished() => Ok(process.pid),
        Some(_) | None => Err(ERROR_INVALID_HANDLE),
    }
}

/// The object behind `GetCurrentProcess()` (`-1`) or `GetCurrentThread()` (`-2`).
fn pseudo_object(state: &mut WinApiState, handle: u64) -> crate::KernelObject {
    let sync = &mut state.kernel.sync;
    if handle == u64::MAX {
        let process = sync
            .own_process()
            .unwrap_or_else(|| sync.register_process(state.process.process_id).1);
        return crate::KernelObject::Process(process);
    }
    let tid = state.kernel.threads.current_tid();
    let thread = sync.thread_by_tid(tid).unwrap_or_else(|| {
        sync.register_thread(tid, wie_cpu::ThreadContext::default())
            .1
    });
    crate::KernelObject::Thread(thread)
}

pub(crate) fn handle_duplicate_handle(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let caller_tid = state.active_tid();

    // Re-entry after a CROSS-PROCESS duplication: the runtime did the copy on
    // the two sessions' locks (never both at once), and left the outcome in
    // this thread's slot. Everything below assumes the same-process shape.
    if let Some(pending) = state.window_state().take_cross_duplicate(caller_tid) {
        return match pending.result {
            Some(Ok(handle)) => {
                if pending.target_handle_va != 0 {
                    engine.mem_write(pending.target_handle_va, &handle.to_le_bytes())?;
                }
                state.set_process_last_error(0);
                ctx.finish(1)
            }
            Some(Err(code)) => {
                state.set_process_last_error(code);
                ctx.finish(0)
            }
            // The runtime never answered (a teardown raced the request): fail
            // closed rather than hand the guest a handle nothing backs.
            None => {
                state.set_process_last_error(ERROR_INVALID_PARAMETER);
                ctx.finish(0)
            }
        };
    }

    // RCX = hSourceProcessHandle
    // RDX = hSourceHandle
    // R8  = hTargetProcessHandle
    // R9  = lpTargetHandle (guest VA for the duplicated handle)
    // [RSP+0x28] = dwDesiredAccess
    // [RSP+0x30] = bInheritHandle
    // [RSP+0x38] = dwOptions
    let source_proc = engine.read_rcx()?;
    let source_handle = engine.read_rdx()?;
    let target_proc = engine.read_r8()?;
    let target_handle_va = engine.read_r9()?;

    // `dwDesiredAccess` (5th argument): `0` and `DUPLICATE_SAME_ACCESS` both
    // mean "what the source handle grants".
    let same_access =
        arg(engine, 6).is_ok_and(|raw| raw & crate::kernel32::DUPLICATE_SAME_ACCESS != 0);
    let desired_access = if same_access {
        0
    } else {
        u32::try_from(arg(engine, 4).unwrap_or(0) & 0xffff_ffff).unwrap_or(u32::MAX)
    };

    // `bInheritHandle` (6th argument) decides whether the copy crosses a
    // `CreateProcessW(bInheritHandles = TRUE)` boundary.
    let inherit = arg(engine, 5).is_ok_and(|raw| (raw & 0x1) != 0);

    // `dwOptions` is the 7th argument; an unreadable slot degrades to
    // "no close-source".
    let close_source = arg(engine, 6).is_ok_and(|raw| {
        let opts = u32::try_from(raw & 0xffff_ffff).unwrap_or(0);
        (opts & DUPLICATE_CLOSE_SOURCE) != 0
    });

    // Whose handle tables are these? `NULL` and `(HANDLE)-1` both mean this
    // process (see `duplicate_process_pid`); anything else has to be a live
    // process handle, or Windows answers `ERROR_INVALID_HANDLE`.
    let own_pid = state.process.process_id;
    let source_pid = duplicate_process_pid(state, source_proc);
    let target_pid = duplicate_process_pid(state, target_proc);
    let (source_pid, target_pid) = match (source_pid, target_pid) {
        (Ok(source), Ok(target)) => (source, target),
        (Err(code), _) | (_, Err(code)) => {
            state.set_process_last_error(code);
            return ctx.finish(0);
        }
    };
    // The pseudo handles of the current process and thread are in no table.
    let pseudo = source_pid == own_pid && source_handle >= u64::MAX - 1;
    if source_pid != own_pid || target_pid != own_pid {
        // The runtime reads the source out of a table, after other threads may
        // have run: give it a real handle of this thread's or process's, to take.
        let (source_handle, close_source) = if pseudo {
            let object = pseudo_object(state, source_handle);
            (state.kernel.sync.insert(object), true)
        } else {
            (source_handle, close_source)
        };
        // Cross-session: this handler cannot reach the other table, because it
        // runs with THIS session's state lock held and taking a second session
        // lock here is the two-lock shape that deadlocks when a parent and a
        // child duplicate into each other. Record the slot and let the runtime
        // do it (see `WinApiControlSignal::CrossProcessDuplicateRequested`).
        if !state
            .window_state()
            .begin_cross_duplicate(caller_tid, target_handle_va)
        {
            state.set_process_last_error(ERROR_INVALID_PARAMETER);
            return ctx.finish(0);
        }
        return Err(crate::WinApiControlSignal::CrossProcessDuplicateRequested {
            source_pid: (source_pid != own_pid).then_some(source_pid),
            source_handle,
            target_pid: (target_pid != own_pid).then_some(target_pid),
            desired_access,
            inherit,
            close_source,
        }
        .into());
    }

    // Three kinds of handle are in no table, and their copy is the same value.
    //
    // The process token: WIE has exactly one, and `OpenProcessToken`,
    // `CreateRestrictedToken` and `DuplicateTokenEx` all hand it out as one fake
    // handle. Chromium's sandbox duplicates the token it just created, and a
    // failure there is reported as `GPU process launch failed: error_code=49`.
    //
    // The console std handles: libuv's `uv_tty_init` duplicates one to own its
    // copy; `CloseHandle` is a no-op on it and the console APIs match it by
    // constant.
    //
    // A registry key: every open of one key has one handle, which `RegCloseKey`
    // leaves valid. crypt32 copies the key of each certificate store it opens.
    let registry_key = state
        .process
        .registry_keys
        .iter()
        .any(|key| key.handle == source_handle);
    if registry_key
        || source_handle == crate::advapi32::FAKE_PROCESS_TOKEN
        || matches!(
            source_handle,
            FAKE_STDIN_HANDLE | FAKE_STDOUT_HANDLE | FAKE_STDERR_HANDLE
        )
    {
        if target_handle_va != 0 {
            engine.mem_write(target_handle_va, &source_handle.to_le_bytes())?;
        }
        state.set_process_last_error(0);
        return ctx.finish(1);
    }

    let object = if pseudo {
        Ok(pseudo_object(state, source_handle))
    } else {
        crate::xproc::describe_here(state, source_handle)
    };
    let copy =
        object.and_then(|object| crate::xproc::insert(state, object, desired_access, inherit));
    // Windows closes the source whether or not the copy succeeded.
    if close_source && !pseudo {
        crate::handle_table::close(Some(&mut *engine), state, source_handle);
    }
    match copy {
        Ok(handle) => {
            if target_handle_va != 0 {
                engine.mem_write(target_handle_va, &handle.to_le_bytes())?;
            }
            state.set_process_last_error(0);
            ctx.finish(1)
        }
        Err(error) => {
            state.set_process_last_error(error);
            ctx.finish(0)
        }
    }
}
/// Handles `KERNEL32.dll!GetFullPathNameW`.
pub fn handle_get_full_path_name_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let input_path_va = engine
        .read_rcx()
        .context("failed to read RCX for GetFullPathNameW")?;

    let buffer_characters_raw = engine
        .read_rdx()
        .context("failed to read RDX for GetFullPathNameW")?;

    let output_buffer_va = engine
        .read_r8()
        .context("failed to read R8 for GetFullPathNameW")?;

    let file_part_out_va = engine
        .read_r9()
        .context("failed to read R9 for GetFullPathNameW")?;

    let return_value = if input_path_va == 0 {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        0
    } else {
        let input_path = read_guest_utf16_lossy(engine, input_path_va, 32_768)
            .context("failed to read GetFullPathNameW input path")?;

        if input_path.is_empty() {
            state.process.last_error = ERROR_INVALID_PARAMETER;
            0
        } else {
            let current_directory = state.file_io.cwd_utf8();

            let full_path = full_path_name(&current_directory, &input_path);

            let path_units = full_path.encode_utf16().collect::<Vec<_>>();

            let path_length = path_units.len();

            let required_with_null = path_length
                .checked_add(1)
                .context("GetFullPathNameW required length overflow")?;

            let buffer_characters = usize::try_from(buffer_characters_raw)
                .context("GetFullPathNameW buffer size does not fit usize")?;

            if output_buffer_va == 0 || buffer_characters < required_with_null {
                if file_part_out_va != 0 {
                    write_guest_u64(engine, file_part_out_va, 0)?;
                }

                state.set_process_last_error(0);

                u64::try_from(required_with_null)
                    .context("GetFullPathNameW required length does not fit u64")?
            } else {
                let mut terminated_units = path_units;
                terminated_units.push(0);

                write_guest_utf16_units(engine, output_buffer_va, &terminated_units)?;

                if file_part_out_va != 0 {
                    let file_component_offset = full_path
                        .rfind('\\')
                        .map_or(0, |separator_index| separator_index.saturating_add(1));

                    let prefix_units = full_path
                        .get(..file_component_offset)
                        .unwrap_or_default()
                        .encode_utf16()
                        .count();

                    let byte_offset = prefix_units
                        .checked_mul(std::mem::size_of::<u16>())
                        .context("GetFullPathNameW file-part byte offset overflow")?;

                    let byte_offset_u64 = u64::try_from(byte_offset)
                        .context("GetFullPathNameW file-part offset does not fit u64")?;

                    let file_part_va = output_buffer_va
                        .checked_add(byte_offset_u64)
                        .context("GetFullPathNameW file-part pointer overflow")?;

                    write_guest_u64(engine, file_part_out_va, file_part_va)?;
                }

                state.set_process_last_error(0);

                u64::try_from(path_length)
                    .context("GetFullPathNameW result length does not fit u64")?
            }
        }
    };

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!GetFullPathNameA`.
pub fn handle_get_full_path_name_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let input_path_va = engine.read_rcx()?;
    let buffer_characters_raw = engine.read_rdx()?;
    let output_buffer_va = engine.read_r8()?;
    let file_part_out_va = engine.read_r9()?;

    let return_value = if input_path_va == 0 {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        0
    } else {
        let input_path = read_ansi_string_from_cpu(engine, input_path_va, 32_768)?;
        if input_path.is_empty() {
            state.process.last_error = ERROR_INVALID_PARAMETER;
            0
        } else {
            let current_directory = state.file_io.cwd_utf8();
            let full_path = full_path_name(&current_directory, &input_path);
            let path_bytes = crate::vfs::encode_acp(&full_path);
            let path_length = path_bytes.len();
            let required_with_null = path_length.saturating_add(1);
            let buffer_characters = usize::try_from(buffer_characters_raw).unwrap_or(0);
            if output_buffer_va == 0 || buffer_characters < required_with_null {
                if file_part_out_va != 0 {
                    write_guest_u64(engine, file_part_out_va, 0)?;
                }
                state.set_process_last_error(0);
                u64::try_from(required_with_null).unwrap_or(0)
            } else {
                let mut out = path_bytes;
                out.push(0);
                engine.mem_write(output_buffer_va, &out)?;
                if file_part_out_va != 0 {
                    let file_off = full_path.rfind('\\').map_or(0, |i| i.saturating_add(1));
                    let file_part_va =
                        output_buffer_va.saturating_add(u64::try_from(file_off).unwrap_or(0));
                    write_guest_u64(engine, file_part_out_va, file_part_va)?;
                }
                state.set_process_last_error(0);
                u64::try_from(path_length).unwrap_or(0)
            }
        }
    };

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!GetCurrentDirectoryA`.
///
/// Same semantics as [`handle_get_current_directory_w`], with the path
/// ACP-encoded for the ANSI guest buffer.
pub fn handle_get_current_directory_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let buffer_length = engine.read_rcx()?;
    let buffer_va = engine.read_rdx()?;
    let directory = state.file_io.cwd_utf8();
    let bytes = crate::vfs::encode_acp(&directory);
    let character_count =
        u64::try_from(bytes.len()).context("current directory byte length does not fit u64")?;
    let required_with_nul = character_count
        .checked_add(1)
        .context("GetCurrentDirectoryA required size overflow")?;
    let return_value = if buffer_va == 0 || buffer_length <= character_count {
        state.set_process_last_error(ERROR_INSUFFICIENT_BUFFER);
        required_with_nul
    } else {
        let mut out = bytes;
        out.push(0);
        engine.mem_write(buffer_va, &out)?;
        state.set_process_last_error(0);
        character_count
    };
    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!SetCurrentDirectoryA`.
///
/// Same semantics as [`handle_set_current_directory_w`] (ANSI input).
pub fn handle_set_current_directory_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    set_current_directory(ctx, false)
}
/// Validate and store the guest current directory (shared by the W/A setters).
///
/// The guest cwd is ALWAYS a confined volume path: `C:\…` inside the bottle
/// (`{root}/drive_c/…`) or `D:\…` inside the optional host bridge. Rules, in
/// order:
/// 1. The resolved path must confine to a configured volume via
///    [`crate::vfs::confine_guest_path`]. A drive that is not a configured
///    volume (e.g. `E:\…`, a UNC share, a bare host path) sets
///    `ERROR_INVALID_DRIVE`; a mapped drive that still fails confinement sets
///    `ERROR_PATH_NOT_FOUND`.
/// 2. The confined path must map to an existing host *directory* via
///    [`crate::vfs::guest_path_to_host`]; otherwise `ERROR_PATH_NOT_FOUND`.
///
/// On success the stored cwd is the canonical confined guest path and `true`
/// is returned with `last_error` cleared. On failure `last_error` is set and
/// the stored cwd is left untouched (it never holds an unconfined path).
fn set_current_directory_impl(state: &mut WinApiState, directory: &str) -> bool {
    // Relative directory names resolve against the current directory (MSDN).
    let cwd = state.file_io.cwd_utf8();
    let full = resolve_full_windows_path(&cwd, directory);
    let Some(confined) = crate::vfs::confine_guest_path(&state.file_io.volumes, &full) else {
        // Unmapped drive → ERROR_INVALID_DRIVE; a mapped drive that fails
        // confinement (escape probe / UNC) keeps the path-not-found code.
        let mapped = crate::vfs::path::drive_letter(&full)
            .is_some_and(|drive| drive_is_configured(&state.file_io.volumes, drive));
        state.process.last_error = if mapped {
            ERROR_PATH_NOT_FOUND
        } else {
            ERROR_INVALID_DRIVE
        };
        return false;
    };
    // The confined guest path must name a real host directory in the volume.
    let exists = crate::vfs::guest_path_to_host(&state.file_io.volumes, &confined)
        .is_some_and(|map| map.host.is_dir());
    if exists {
        state.file_io.current_directory_wide = confined.encode_utf16().collect();
        state.set_process_last_error(0);
        true
    } else {
        state.process.last_error = ERROR_PATH_NOT_FOUND;
        false
    }
}

/// Whether `drive` names a configured guest volume (C: bottle / D: bridge).
fn drive_is_configured(volumes: &crate::vfs::VolumeConfig, drive: char) -> bool {
    match drive {
        'C' => volumes.bottle_root.is_some(),
        'D' => volumes.drive_d_root.is_some(),
        _ => false,
    }
}
// Copy a NUL-terminated ANSI path into a guest buffer.
///
/// Returns `(chars_written_or_nSize, truncated)` per Microsoft Learn
/// `GetModuleFileNameA` semantics.
pub(crate) fn copy_path_a_to_guest_buffer(
    engine: &mut dyn wie_cpu::CpuEngine,
    source_va: u64,
    dest_va: u64,
    dest_len: u64,
) -> Result<(u64, bool)> {
    if dest_va == 0 || dest_len == 0 {
        return Ok((0, false));
    }

    let dest_len_usize =
        usize::try_from(dest_len).context("guest buffer length does not fit usize")?;

    // Read full source path (bounded) including room to detect truncation.
    let mut source_bytes = Vec::new();
    let max_scan = dest_len_usize.saturating_add(1).max(1);
    for index in 0..max_scan {
        let index_u64 = u64::try_from(index).context("guest string index does not fit u64")?;
        let source_address = checked_address(source_va, index_u64, "guest source string");
        let mut byte = [0_u8; 1];
        engine
            .mem_read(source_address, &mut byte)
            .context("failed to read guest source string byte")?;
        if byte[0] == 0 {
            break;
        }
        source_bytes.push(byte[0]);
    }

    let path_len = source_bytes.len();
    // Need room for path + NUL. If dest_len is too small, truncate and NUL-terminate.
    let truncated = path_len >= dest_len_usize;
    if truncated {
        let keep = dest_len_usize.saturating_sub(1);
        let mut out = source_bytes.get(..keep).unwrap_or(&[]).to_vec();
        out.push(0);
        engine
            .mem_write(dest_va, &out)
            .context("failed to write truncated guest path")?;
        Ok((dest_len, true))
    } else {
        let mut out = source_bytes;
        out.push(0);
        engine
            .mem_write(dest_va, &out)
            .context("failed to write guest path")?;
        let written = u64::try_from(path_len).context("path length does not fit u64")?;
        Ok((written, false))
    }
}

// Copy a NUL-terminated UTF-16 path into a guest buffer (WCHAR units).
pub(crate) fn copy_path_w_to_guest_buffer(
    engine: &mut dyn wie_cpu::CpuEngine,
    source_va: u64,
    dest_va: u64,
    dest_len: u64,
) -> Result<(u64, bool)> {
    if dest_va == 0 || dest_len == 0 {
        return Ok((0, false));
    }

    let dest_len_usize =
        usize::try_from(dest_len).context("wide guest buffer length does not fit usize")?;

    let mut units = Vec::new();
    let max_scan = dest_len_usize.saturating_add(1).max(1);
    for index in 0..max_scan {
        let index_u64 = u64::try_from(index).context("wide guest string index does not fit u64")?;
        let source_offset = index_u64
            .checked_mul(2)
            .context("wide guest string source offset overflow")?;
        let source_address = checked_address(source_va, source_offset, "wide guest source string");
        let unit = read_u16(engine, source_address)?;
        if unit == 0 {
            break;
        }
        units.push(unit);
    }

    let path_len = units.len();
    let truncated = path_len >= dest_len_usize;
    if truncated {
        let keep = dest_len_usize.saturating_sub(1);
        let mut out_units = units.get(..keep).unwrap_or(&[]).to_vec();
        out_units.push(0);
        let byte_cap = out_units.len().saturating_mul(2);
        let mut bytes = Vec::with_capacity(byte_cap);
        for unit in out_units {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        engine
            .mem_write(dest_va, &bytes)
            .context("failed to write truncated wide guest path")?;
        Ok((dest_len, true))
    } else {
        let mut out_units = units;
        out_units.push(0);
        let byte_cap = out_units.len().saturating_mul(2);
        let mut bytes = Vec::with_capacity(byte_cap);
        for unit in out_units {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        engine
            .mem_write(dest_va, &bytes)
            .context("failed to write wide guest path")?;
        let written = u64::try_from(path_len).context("wide path length does not fit u64")?;
        Ok((written, false))
    }
}

/// Write a NUL-terminated ANSI string into a guest buffer at `out_va` with
/// room for `out_cap` bytes.  Returns the number of characters written
/// (excluding NUL), or 0 with `ERROR_INSUFFICIENT_BUFFER` on truncation.
pub(crate) fn write_capped_string_a(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut dyn LastErrorAccess,
    text: &str,
    out_va: u64,
    out_cap: u64,
) -> Result<u64> {
    if out_va == 0 || out_cap == 0 {
        state.set_process_last_error(ERROR_INSUFFICIENT_BUFFER);
        return Ok(0);
    }
    let encoded = crate::vfs::encode_acp(text);
    let needed = encoded.len(); // bytes (excluding NUL)
    let cap = usize::try_from(out_cap).unwrap_or(0);
    if cap < needed.saturating_add(1) {
        state.set_process_last_error(ERROR_INSUFFICIENT_BUFFER);
        return Ok(0);
    }
    let mut payload = encoded;
    payload.push(0);
    engine.mem_write(out_va, &payload)?;
    state.set_process_last_error(0);
    Ok(u64::try_from(needed).unwrap_or(0))
}

/// Write a NUL-terminated UTF-16 string into a guest buffer at `out_va` with
/// room for `out_cap` WCHARs.  Returns the number of characters written
/// (excluding NUL), or 0 with `ERROR_INSUFFICIENT_BUFFER` on truncation.
pub(crate) fn write_capped_string_w(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut dyn LastErrorAccess,
    text: &str,
    out_va: u64,
    out_cap: u64,
) -> Result<u64> {
    if out_va == 0 || out_cap == 0 {
        state.set_process_last_error(ERROR_INSUFFICIENT_BUFFER);
        return Ok(0);
    }
    let units: Vec<u16> = text.encode_utf16().collect();
    let needed = units.len();
    let cap = usize::try_from(out_cap).unwrap_or(0);
    if cap < needed.saturating_add(1) {
        state.set_process_last_error(ERROR_INSUFFICIENT_BUFFER);
        return Ok(0);
    }
    let mut bytes = crate::guest_string::utf16_units_to_le(&units);
    bytes.extend_from_slice(&0_u16.to_le_bytes());
    engine.mem_write(out_va, &bytes)?;
    state.set_process_last_error(0);
    Ok(u64::try_from(needed).unwrap_or(0))
}

// Resolve a Windows path against the process current directory.
pub(crate) fn resolve_full_windows_path(current_directory: &str, input_path: &str) -> String {
    crate::vfs::resolve_full_windows_path(current_directory, input_path)
}

/// What `GetFullPathName` answers. A device path (`\\.\pipe\name`,
/// `\\?\C:\file`) is full already, and its prefix is part of the name; the
/// file calls strip it instead.
fn full_path_name(current_directory: &str, input_path: &str) -> String {
    if input_path.starts_with(r"\\.\") || input_path.starts_with(r"\\?\") {
        return combine_paths("", &input_path.replace('/', "\\"));
    }
    resolve_full_windows_path(current_directory, input_path)
}

/// `path` appended to `base`, without `.` and `..` parts. A path with a root of
/// its own replaces `base`, or all of it but the drive.
fn combine_paths(base: &str, path: &str) -> String {
    let drive_len = |text: &str| {
        if text.as_bytes().get(1) == Some(&b':') {
            2
        } else {
            0
        }
    };
    let joined = if drive_len(path) != 0 || path.starts_with("\\\\") || base.is_empty() {
        path.to_owned()
    } else if path.starts_with('\\') {
        format!("{}{path}", base.get(..drive_len(base)).unwrap_or(""))
    } else {
        format!("{}\\{path}", base.trim_end_matches('\\'))
    };
    // A UNC path keeps its server and share.
    let root_len = if joined.starts_with("\\\\") {
        joined
            .match_indices('\\')
            .nth(3)
            .map_or(joined.len(), |(at, _)| at.saturating_add(1))
    } else {
        let drive = drive_len(&joined);
        drive.saturating_add(usize::from(joined.as_bytes().get(drive) == Some(&b'\\')))
    };
    let (root, rest) = joined.split_at_checked(root_len).unwrap_or((&joined, ""));
    let mut parts: Vec<&str> = Vec::new();
    for part in rest.split('\\') {
        match part {
            "." => {}
            ".." => drop(parts.pop()),
            _ => parts.push(part),
        }
    }
    format!("{root}{}", parts.join("\\"))
}

/// `HRESULT PathAllocCombine(PCWSTR In, PCWSTR More, ULONG Flags, PWSTR *Out)`.
/// The caller frees the string with `LocalFree`.
pub fn handle_path_alloc_combine(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const E_OUTOFMEMORY: u64 = 0x8007_000E;
    const E_INVALIDARG: u64 = 0x8007_0057;
    let engine = &mut *ctx.engine;
    let base_va = engine.read_rcx()?;
    let more_va = engine.read_rdx()?;
    let out_va = engine.read_r9()?;
    if out_va == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    write_guest_u64(engine, out_va, 0)?;
    if base_va == 0 && more_va == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let mut read = |va: u64| match va {
        0 => Ok(String::new()),
        va => read_guest_utf16_lossy(engine, va, PATH_ARG_MAX),
    };
    let combined = combine_paths(&read(base_va)?, &read(more_va)?);
    let block = store_local_text(ctx, combined.encode_utf16().collect())?;
    if block == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    write_guest_u64(ctx.engine, out_va, block)?;
    ctx.finish(0)
}

/// A new heap block with `units` and a NUL, for the guest to `LocalFree`; 0 when
/// there is no memory.
pub(crate) fn store_local_text(ctx: &mut HandlerContext<'_>, mut units: Vec<u16>) -> Result<u64> {
    units.push(0);
    let bytes = crate::guest_string::utf16_units_to_le(&units);
    let size = u64::try_from(bytes.len()).unwrap_or(0);
    let block = crate::kernel32::misc::allocate_fake_heap_block(&mut *ctx.engine, &ctx.heap, size);
    if block != 0 {
        ctx.engine.mem_write(block, &bytes)?;
    }
    Ok(block)
}

// ── GetFinalPathNameByHandleW ───────────────────────────────────────────────

/// `VOLUME_NAME_GUID` (1) — `\\?\Volume{…}\…`.
const VOLUME_NAME_GUID: u32 = 0x1;
/// `VOLUME_NAME_NT` (2) — `\Device\HarddiskVolumeN\…`.
const VOLUME_NAME_NT: u32 = 0x2;
/// `VOLUME_NAME_NONE` (4) — the path with no volume at all.
const VOLUME_NAME_NONE: u32 = 0x4;

/// The NT device name WIE reports for a bottle volume.
///
/// The bottle has no real `\Device` namespace, and nothing in the VFS parses
/// these back, so the numbering is fixed: `C:` is the bottle's system volume
/// (drive 1) and any other letter is the `D:` bridge.
fn nt_device_for_drive(drive: Option<char>) -> &'static str {
    match drive {
        Some('C') | None => r"\Device\HarddiskVolume1",
        Some(_) => r"\Device\HarddiskVolume2",
    }
}

/// A stable fake volume GUID per drive letter.
///
/// `GetFinalPathNameByHandleW` and `GetVolumeNameForVolumeMountPointW` both
/// report it, so the value only has to be well-formed and stable across calls:
/// a guest that compares two results must see the same string.
pub(crate) fn volume_guid_for_drive(drive: Option<char>) -> String {
    let seed = drive.map_or(0x43, |letter| u32::from(letter as u16)) & 0xff;
    format!(
        "5c1f0000-0000-4000-8000-{:012x}",
        0x1000_u64 + u64::from(seed)
    )
}

/// Split `C:\dir\file` into its drive letter and the `\dir\file` remainder.
fn split_guest_drive(guest_path: &str) -> (Option<char>, &str) {
    let bytes = guest_path.as_bytes();
    if bytes.len() >= 2
        && bytes.get(1) == Some(&b':')
        && bytes.first().is_some_and(u8::is_ascii_alphabetic)
    {
        let drive = bytes
            .first()
            .map(|byte| char::from(*byte).to_ascii_uppercase());
        return (drive, guest_path.get(2..).unwrap_or(""));
    }
    (None, guest_path)
}

/// The `GetFinalPathNameByHandleW` string for one guest path and flag set.
///
/// The drive-relative remainder is preserved verbatim: WIE's VFS paths are
/// already normalized (`..` collapsed, backslashes), so the only work left is
/// choosing the volume prefix the caller asked for.
#[must_use]
pub(crate) fn final_path_for_handle(guest_path: &str, flags: u32) -> String {
    let (drive, rest) = split_guest_drive(guest_path);
    match flags & 0xF {
        VOLUME_NAME_NONE => rest.to_string(),
        VOLUME_NAME_NT => format!("{}{rest}", nt_device_for_drive(drive)),
        VOLUME_NAME_GUID => format!(r"\\?\Volume{{{}}}{rest}", volume_guid_for_drive(drive)),
        // `VOLUME_NAME_DOS` (0) and `FILE_NAME_NORMALIZED` (0) share the zero
        // value, so the DOS form cannot be its own arm without a second,
        // unreachable one: it is the fallthrough. `FILE_NAME_OPENED` (8) also
        // lands here, because the VFS has no aliases to distinguish.
        _ => match drive {
            Some(letter) => format!(r"\\?\{letter}:{rest}"),
            None => format!(r"\\?\{rest}"),
        },
    }
}

/// Handles `KERNEL32.dll!GetFinalPathNameByHandleW`.
///
/// The VFS already tracks the guest path behind every open handle, so this is a
/// projection of that path into one of the four documented volume prefixes. The
/// return-value contract is the one callers depend on: the length excluding the
/// NUL on success, and the length *including* it when the buffer is too small —
/// which is what makes `GetFinalPathNameByHandleW(h, NULL, 0, …)` a valid size
/// query.
pub fn handle_get_final_path_name_by_handle_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine.read_rcx()?;
    let out_va = engine.read_rdx()?;
    let out_chars = engine.read_r8()?;
    let flags = low_u32(engine.read_r9()?, "GetFinalPathNameByHandleW flags")?;

    let resolved =
        super::find_open_file(state, handle).map(|file| (file.path.to_string(), file.null_device));
    let Some((guest_path, null_device)) = resolved else {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return ctx.finish(0);
    };
    if null_device {
        // A character device has no path in the file namespace; real Windows
        // refuses the call rather than inventing one.
        state.process.last_error = ERROR_INVALID_FUNCTION;
        return ctx.finish(0);
    }

    let text = final_path_for_handle(&guest_path, flags);
    let units: Vec<u16> = text.encode_utf16().collect();
    let needed = u64::try_from(units.len()).unwrap_or(0);
    let capacity = out_chars & 0xffff_ffff;
    if out_va == 0 || capacity < needed.saturating_add(1) {
        state.process.last_error = 0;
        return ctx.finish(needed.saturating_add(1));
    }

    let mut terminated = units;
    terminated.push(0);
    write_guest_utf16_units(engine, out_va, &terminated)?;
    state.process.last_error = 0;
    ctx.finish(needed)
}

/// Handles `KERNEL32.dll!GetFinalPathNameByHandleA`.
pub(crate) fn handle_get_final_path_name_by_handle_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine.read_rcx()?;
    let out_va = engine.read_rdx()?;
    let out_chars = engine.read_r8()?;
    let flags = low_u32(engine.read_r9()?, "GetFinalPathNameByHandleA flags")?;

    let resolved =
        super::find_open_file(state, handle).map(|file| (file.path.to_string(), file.null_device));
    let Some((guest_path, null_device)) = resolved else {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return ctx.finish(0);
    };
    if null_device {
        state.process.last_error = ERROR_INVALID_FUNCTION;
        return ctx.finish(0);
    }

    let text = final_path_for_handle(&guest_path, flags);
    let bytes = text.as_bytes();
    let needed = u64::try_from(bytes.len()).unwrap_or(0);
    let capacity = out_chars & 0xffff_ffff;
    if out_va == 0 || capacity < needed.saturating_add(1) {
        state.process.last_error = 0;
        return ctx.finish(needed.saturating_add(1));
    }

    let mut terminated = bytes.to_vec();
    terminated.push(0);
    engine.mem_write(out_va, &terminated)?;
    state.process.last_error = 0;
    ctx.finish(needed)
}

#[cfg(test)]
pub(crate) fn normalize_windows_path_components(path: &str) -> String {
    crate::vfs::normalize_windows_path_components(path)
}

#[cfg(test)]
mod path_resolve_tests {
    use super::{full_path_name, normalize_windows_path_components, resolve_full_windows_path};

    #[test]
    fn a_device_path_stays_what_it_is() {
        for (given, full) in [
            (r"\\.\pipe\name", r"\\.\pipe\name"),
            (r"\\?\C:\a\..\b", r"\\?\C:\b"),
        ] {
            assert_eq!(full_path_name(r"C:\App", given), full);
        }
        assert_eq!(
            resolve_full_windows_path(r"C:\App", r"\\?\C:\b"),
            r"C:\b",
            "a file call opens the same file with and without the prefix"
        );
    }

    #[test]
    fn relative_dot_slash_against_cwd() {
        assert_eq!(
            resolve_full_windows_path(r"C:\App", r".\config.ini"),
            r"C:\App\config.ini"
        );
    }

    #[test]
    fn relative_bare_name() {
        assert_eq!(
            resolve_full_windows_path(r"C:\App", r"config.ini"),
            r"C:\App\config.ini"
        );
    }

    #[test]
    fn relative_dotdot() {
        assert_eq!(
            resolve_full_windows_path(r"C:\App\data", r"..\config.ini"),
            r"C:\App\config.ini"
        );
    }

    #[test]
    fn rooted_on_current_drive() {
        assert_eq!(
            resolve_full_windows_path(r"C:\App", r"\Windows\win.ini"),
            r"C:\Windows\win.ini"
        );
    }

    #[test]
    fn absolute_unchanged_after_normalize() {
        assert_eq!(
            resolve_full_windows_path(r"C:\App", r"D:\other\file.txt"),
            r"D:\other\file.txt"
        );
    }

    #[test]
    fn collapses_dot_components() {
        assert_eq!(
            normalize_windows_path_components(r"C:\App\.\sub\..\x.txt"),
            r"C:\App\x.txt"
        );
    }
}

/// `GetFinalPathNameByHandleW` projection tests: the four volume prefixes are
/// pure string work, so they are checked without an engine.
#[cfg(test)]
mod final_path_tests {
    use super::{VOLUME_NAME_GUID, VOLUME_NAME_NONE, VOLUME_NAME_NT, final_path_for_handle};

    #[test]
    fn dos_form_is_the_default() {
        assert_eq!(
            // 0 is `VOLUME_NAME_DOS | FILE_NAME_NORMALIZED`, the default.
            final_path_for_handle(r"C:\Program Files\vscodium\a.txt", 0),
            r"\\?\C:\Program Files\vscodium\a.txt"
        );
    }

    #[test]
    fn volume_none_drops_the_drive() {
        assert_eq!(
            final_path_for_handle(r"C:\Users\me\a.txt", VOLUME_NAME_NONE),
            r"\Users\me\a.txt"
        );
    }

    #[test]
    fn volume_nt_names_the_bottle_device() {
        assert_eq!(
            final_path_for_handle(r"C:\Windows\a.dll", VOLUME_NAME_NT),
            r"\Device\HarddiskVolume1\Windows\a.dll"
        );
        assert!(
            final_path_for_handle(r"D:\archive\a.bin", VOLUME_NAME_NT)
                .starts_with(r"\Device\HarddiskVolume2\"),
            "the D: bridge is a different device"
        );
    }

    /// The handler, against a real open handle: the size query, the too-small
    /// refusal and the success return are the three behaviours callers branch
    /// on, so all three are checked.
    #[test]
    fn handler_reports_the_dos_path_and_its_length() {
        use crate::test_support::{test_engine, test_environment};
        use crate::vfs::VolumeConfig;
        use crate::{HandlerContext, WinApiState};
        use wie_cpu::CpuEngine;

        const STACK_TOP: u64 = 0x100_FF00;
        const OUT_VA: u64 = 0x6000;
        const OUT_CHARS: u64 = 0x80;

        let root = std::env::temp_dir().join(format!("wie-finalpath-{}", std::process::id()));
        std::fs::create_dir_all(root.join("drive_c")).expect("create bottle");
        std::fs::write(root.join("drive_c").join("a.txt"), b"x").expect("seed file");
        let mut state: WinApiState = crate::state::tests::winapi_state_default_with_bump_heap();
        state.file_io.bottle_root = Some(root.clone());
        state.file_io.volumes = VolumeConfig {
            bottle_root: Some(root.clone()),
            drive_d_root: None,
        };
        let handle =
            super::super::open_guest_path(&mut state, r"C:\a.txt").expect("open guest file");
        let mut engine = test_engine();

        // Size query: null buffer, and the answer includes the NUL.
        engine.write_rcx(handle).ok();
        engine.write_rdx(0).ok();
        engine.write_r8(0).ok();
        engine.write_r9(0).ok();
        engine.write_rsp(STACK_TOP).ok();
        let query = super::handle_get_final_path_name_by_handle_w(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("GetFinalPathNameByHandleW");
        let expected = r"\\?\C:\a.txt";
        let expected_chars = u64::try_from(expected.encode_utf16().count()).expect("length");
        assert_eq!(query.return_value, expected_chars + 1);

        // Too small: same answer, and nothing is written.
        engine.write_rcx(handle).ok();
        engine.write_rdx(OUT_VA).ok();
        engine.write_r8(4).ok();
        engine.write_r9(0).ok();
        let short = super::handle_get_final_path_name_by_handle_w(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("GetFinalPathNameByHandleW");
        assert_eq!(short.return_value, expected_chars + 1);

        // Big enough: the length excludes the NUL, and the string is there.
        engine.write_rcx(handle).ok();
        engine.write_rdx(OUT_VA).ok();
        engine.write_r8(OUT_CHARS).ok();
        engine.write_r9(0).ok();
        let ok = super::handle_get_final_path_name_by_handle_w(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("GetFinalPathNameByHandleW");
        assert_eq!(ok.return_value, expected_chars);
        assert_eq!(
            super::super::read_guest_utf16_lossy(&mut engine, OUT_VA, 0x40).ok(),
            Some(expected.to_string())
        );

        // A handle this process does not hold is ERROR_INVALID_HANDLE.
        engine.write_rcx(0xDEAD).ok();
        let invalid = super::handle_get_final_path_name_by_handle_w(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("GetFinalPathNameByHandleW");
        assert_eq!(invalid.return_value, 0);
        assert_eq!(state.process.last_error, 6);
        drop(std::fs::remove_dir_all(&root));
    }

    #[test]
    fn volume_guid_is_stable_and_well_formed() {
        let first = final_path_for_handle(r"C:\a.txt", VOLUME_NAME_GUID);
        assert_eq!(
            first,
            final_path_for_handle(r"C:\b.txt", VOLUME_NAME_GUID).replace("b.txt", "a.txt")
        );
        assert!(
            first.starts_with(r"\\?\Volume{5c1f0000-0000-4000-8000-"),
            "got {first}"
        );
    }
}

/// Guest cwd semantics inside the bottle: `SetCurrentDirectory` only stores a
/// confined (C: bottle / D: bridge), existing guest directory, and
/// `GetCurrentDirectory` reports it back with real-Windows buffer semantics.
#[cfg(test)]
mod cwd_tests {
    use super::*;
    use crate::state::{FileIoState, WinApiEnvironment};
    use crate::test_support::test_engine;
    use crate::vfs::VolumeConfig;
    use crate::{HandlerContext, WinApiState};
    use std::path::PathBuf;
    use wie_cpu::{CpuEngine, IcedCpu};

    const STACK_TOP: u64 = 0x100_FF00;
    const STR_BUF: u64 = 0x6000; // guest string buffer (path in / result out)
    const OUT_BUF: u64 = 0x6400; // guest GetCurrentDirectory result buffer

    fn test_env() -> WinApiEnvironment {
        WinApiEnvironment {
            image_base: 0x0000_0000_1400_0000,
            command_line_a_ptr: 0,
            command_line_w_ptr: 0,
            environment_strings_w_ptr: 0,
            module_file_name_a_ptr: 0,
            module_file_name_w_ptr: 0,
            process_heap_handle: 1,
        }
    }

    /// The shared default state seeded with cwd `C:\` (mirrors the runtime
    /// seed). This module's tests are all about `SetCurrentDirectoryW`, so the
    /// seeded cwd is load-bearing here and nowhere else.
    fn winapi_state_default() -> WinApiState {
        let base = crate::state::tests::winapi_state_default();
        WinApiState {
            file_io: FileIoState {
                current_directory_wide: r"C:\".encode_utf16().collect(),
                ..base.file_io
            },
            ..base
        }
    }

    /// Temp fixture: a bottle root with `drive_c` plus an optional D: bridge.
    struct Fixture {
        bottle_root: PathBuf,
        drive_d_root: Option<PathBuf>,
    }

    impl Fixture {
        fn bottle() -> Self {
            let root = unique_dir("bottle");
            std::fs::create_dir_all(root.join("drive_c")).expect("create bottle drive_c");
            Self {
                bottle_root: root,
                drive_d_root: None,
            }
        }

        fn bottle_and_drive_d() -> Self {
            let mut fixture = Self::bottle();
            let drive_d = unique_dir("drived");
            std::fs::create_dir_all(drive_d.join("archive")).expect("create bridge dir");
            fixture.drive_d_root = Some(drive_d);
            fixture
        }

        fn volumes(&self) -> VolumeConfig {
            VolumeConfig::from_parts(Some(self.bottle_root.clone()), self.drive_d_root.clone())
        }

        /// Create a host directory under the bottle's `drive_c`.
        fn mkdir_c(&self, rel: &str) {
            std::fs::create_dir_all(self.bottle_root.join("drive_c").join(rel))
                .expect("create bottle subdir");
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            drop(std::fs::remove_dir_all(&self.bottle_root));
            if let Some(drive_d) = &self.drive_d_root {
                drop(std::fs::remove_dir_all(drive_d));
            }
        }
    }

    fn unique_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock before epoch")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("wie-cwd-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create fixture dir");
        dir
    }

    fn write_utf16(cpu: &mut IcedCpu, addr: u64, text: &str) {
        let mut bytes = Vec::new();
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        bytes.extend_from_slice(&0_u16.to_le_bytes());
        cpu.mem_write(addr, &bytes).expect("write utf16 string");
    }

    fn write_ansi(cpu: &mut IcedCpu, addr: u64, text: &str) {
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        cpu.mem_write(addr, &bytes).expect("write ansi string");
    }

    fn read_utf16(cpu: &mut IcedCpu, addr: u64) -> String {
        let mut units = Vec::new();
        for index in 0_u64..256 {
            let mut raw = [0_u8; 2];
            cpu.mem_read(addr + 2 * index, &mut raw)
                .expect("read utf16 unit");
            let unit = u16::from_le_bytes(raw);
            if unit == 0 {
                break;
            }
            units.push(unit);
        }
        String::from_utf16(&units).expect("valid utf16")
    }

    fn read_ansi(cpu: &mut IcedCpu, addr: u64) -> String {
        let mut bytes = Vec::new();
        for index in 0_u64..512 {
            let mut raw = [0_u8; 1];
            cpu.mem_read(addr + index, &mut raw)
                .expect("read ansi byte");
            if raw[0] == 0 {
                break;
            }
            bytes.push(raw[0]);
        }
        String::from_utf8(bytes).expect("valid ansi")
    }

    fn run_set_w(cpu: &mut IcedCpu, state: &mut WinApiState, path_va: u64) -> u64 {
        cpu.write_rcx(path_va).ok();
        cpu.write_rsp(STACK_TOP).ok();
        let result =
            handle_set_current_directory_w(&mut HandlerContext::new(cpu, test_env(), state))
                .expect("SetCurrentDirectoryW handler");
        result.return_value
    }

    fn run_get_w(cpu: &mut IcedCpu, state: &mut WinApiState, buf_len: u64, buf_va: u64) -> u64 {
        cpu.write_rcx(buf_len).ok();
        cpu.write_rdx(buf_va).ok();
        cpu.write_rsp(STACK_TOP).ok();
        let result =
            handle_get_current_directory_w(&mut HandlerContext::new(cpu, test_env(), state))
                .expect("GetCurrentDirectoryW handler");
        result.return_value
    }

    fn stored_cwd(state: &WinApiState) -> String {
        String::from_utf16_lossy(&state.file_io.current_directory_wide)
    }

    #[test]
    fn set_get_round_trip_in_bottle_dir() {
        let fixture = Fixture::bottle();
        fixture.mkdir_c("App/Work");
        let mut cpu = test_engine();
        let mut state = winapi_state_default();
        state.file_io.volumes = fixture.volumes();

        write_utf16(&mut cpu, STR_BUF, r"C:\App\Work");
        assert_eq!(run_set_w(&mut cpu, &mut state, STR_BUF), 1);
        assert_eq!(state.process.last_error, 0);
        assert_eq!(stored_cwd(&state), r"C:\App\Work");

        let got = run_get_w(&mut cpu, &mut state, 64, OUT_BUF);
        assert_eq!(got, 11); // len of "C:\App\Work" without NUL
        assert_eq!(read_utf16(&mut cpu, OUT_BUF), r"C:\App\Work");
        assert_eq!(state.process.last_error, 0);
    }

    #[test]
    fn set_to_bottle_root() {
        let fixture = Fixture::bottle();
        let mut cpu = test_engine();
        let mut state = winapi_state_default();
        state.file_io.volumes = fixture.volumes();

        write_utf16(&mut cpu, STR_BUF, r"C:\");
        assert_eq!(run_set_w(&mut cpu, &mut state, STR_BUF), 1);
        assert_eq!(stored_cwd(&state), r"C:\");
        assert_eq!(run_get_w(&mut cpu, &mut state, 64, OUT_BUF), 3);
        assert_eq!(read_utf16(&mut cpu, OUT_BUF), r"C:\");
    }

    #[test]
    fn missing_in_bottle_dir_is_path_not_found() {
        let fixture = Fixture::bottle();
        let mut cpu = test_engine();
        let mut state = winapi_state_default();
        state.file_io.volumes = fixture.volumes();

        write_utf16(&mut cpu, STR_BUF, r"C:\NoSuchDir");
        assert_eq!(run_set_w(&mut cpu, &mut state, STR_BUF), 0);
        assert_eq!(state.process.last_error, 3); // ERROR_PATH_NOT_FOUND
        // Failed set leaves the stored cwd untouched.
        assert_eq!(stored_cwd(&state), r"C:\");
    }

    #[test]
    fn unmapped_drive_is_invalid_drive() {
        let fixture = Fixture::bottle();
        let mut cpu = test_engine();
        let mut state = winapi_state_default();
        state.file_io.volumes = fixture.volumes();

        // E: is not a configured volume at all.
        write_utf16(&mut cpu, STR_BUF, r"E:\anything");
        assert_eq!(run_set_w(&mut cpu, &mut state, STR_BUF), 0);
        assert_eq!(state.process.last_error, 15); // ERROR_INVALID_DRIVE
        // D: exists only when the bridge is configured.
        write_utf16(&mut cpu, STR_BUF, r"D:\x");
        assert_eq!(run_set_w(&mut cpu, &mut state, STR_BUF), 0);
        assert_eq!(state.process.last_error, 15);
        assert_eq!(stored_cwd(&state), r"C:\");
    }

    #[test]
    fn drive_d_bridge_round_trip() {
        let fixture = Fixture::bottle_and_drive_d();
        let mut cpu = test_engine();
        let mut state = winapi_state_default();
        state.file_io.volumes = fixture.volumes();

        write_utf16(&mut cpu, STR_BUF, r"D:\archive");
        assert_eq!(run_set_w(&mut cpu, &mut state, STR_BUF), 1);
        assert_eq!(stored_cwd(&state), r"D:\archive");

        // A missing dir under a bridged drive is still path-not-found.
        write_utf16(&mut cpu, STR_BUF, r"D:\nope");
        assert_eq!(run_set_w(&mut cpu, &mut state, STR_BUF), 0);
        assert_eq!(state.process.last_error, 3);
        assert_eq!(stored_cwd(&state), r"D:\archive");
    }

    #[test]
    fn cwd_never_holds_unconfined_path() {
        let fixture = Fixture::bottle();
        fixture.mkdir_c("App");
        let mut cpu = test_engine();
        let mut state = winapi_state_default();
        state.file_io.volumes = fixture.volumes();

        // Establish a valid cwd first.
        write_utf16(&mut cpu, STR_BUF, r"C:\App");
        assert_eq!(run_set_w(&mut cpu, &mut state, STR_BUF), 1);

        // Every failing set must leave the stored cwd unchanged.
        let failing_paths = [
            r"E:\x",             // unmapped drive
            r"C:\Missing",       // missing in-bottle dir
            r"D:\x",             // D: bridge not configured
            r"\\server\share\x", // UNC share (unmapped)
            r"/Users/me/x",      // bare host path → resolves to a missing C: path
        ];
        for path in failing_paths {
            write_utf16(&mut cpu, STR_BUF, path);
            assert_eq!(
                run_set_w(&mut cpu, &mut state, STR_BUF),
                0,
                "set {path} must fail"
            );
            assert_eq!(stored_cwd(&state), r"C:\App");
        }

        // The stored cwd always re-confines to itself (canonical guest form).
        let stored = stored_cwd(&state);
        assert_eq!(
            crate::vfs::confine_guest_path(&state.file_io.volumes, &stored),
            Some(stored)
        );
    }

    #[test]
    fn relative_path_resolves_against_cwd() {
        let fixture = Fixture::bottle();
        fixture.mkdir_c("App/Sub");
        let mut cpu = test_engine();
        let mut state = winapi_state_default();
        state.file_io.volumes = fixture.volumes();
        write_utf16(&mut cpu, STR_BUF, r"C:\App");
        assert_eq!(run_set_w(&mut cpu, &mut state, STR_BUF), 1);

        write_utf16(&mut cpu, STR_BUF, r".\Sub");
        assert_eq!(run_set_w(&mut cpu, &mut state, STR_BUF), 1);
        assert_eq!(stored_cwd(&state), r"C:\App\Sub");

        write_utf16(&mut cpu, STR_BUF, r"..");
        assert_eq!(run_set_w(&mut cpu, &mut state, STR_BUF), 1);
        assert_eq!(stored_cwd(&state), r"C:\App");
    }

    #[test]
    fn get_w_insufficient_buffer_reports_required_size() {
        let fixture = Fixture::bottle();
        fixture.mkdir_c("App");
        let mut cpu = test_engine();
        let mut state = winapi_state_default();
        state.file_io.volumes = fixture.volumes();
        write_utf16(&mut cpu, STR_BUF, r"C:\App");
        assert_eq!(run_set_w(&mut cpu, &mut state, STR_BUF), 1);

        // Buffer of exactly the path length leaves no room for the NUL.
        assert_eq!(run_get_w(&mut cpu, &mut state, 6, OUT_BUF), 7);
        assert_eq!(state.process.last_error, 122); // ERROR_INSUFFICIENT_BUFFER

        // Zero-length / null buffer behaves the same.
        assert_eq!(run_get_w(&mut cpu, &mut state, 0, 0), 7);
        assert_eq!(state.process.last_error, 122);

        // An adequate buffer returns the path length (without NUL).
        assert_eq!(run_get_w(&mut cpu, &mut state, 64, OUT_BUF), 6);
        assert_eq!(read_utf16(&mut cpu, OUT_BUF), r"C:\App");
        assert_eq!(state.process.last_error, 0);
    }

    #[test]
    fn ansi_round_trip_and_insufficient_buffer() {
        let fixture = Fixture::bottle();
        fixture.mkdir_c("App");
        let mut cpu = test_engine();
        let mut state = winapi_state_default();
        state.file_io.volumes = fixture.volumes();

        write_ansi(&mut cpu, STR_BUF, r"C:\App");
        cpu.write_rcx(STR_BUF).ok();
        cpu.write_rsp(STACK_TOP).ok();
        let result = handle_set_current_directory_a(&mut HandlerContext::new(
            &mut cpu,
            test_env(),
            &mut state,
        ))
        .expect("SetCurrentDirectoryA handler");
        assert_eq!(result.return_value, 1);
        assert_eq!(state.process.last_error, 0);

        // Too-small ANSI buffer → required size + ERROR_INSUFFICIENT_BUFFER.
        cpu.write_rcx(3).ok();
        cpu.write_rdx(OUT_BUF).ok();
        cpu.write_rsp(STACK_TOP).ok();
        let result = handle_get_current_directory_a(&mut HandlerContext::new(
            &mut cpu,
            test_env(),
            &mut state,
        ))
        .expect("GetCurrentDirectoryA handler");
        assert_eq!(result.return_value, 7);
        assert_eq!(state.process.last_error, 122);

        // Adequate ANSI buffer round-trips the stored cwd.
        cpu.write_rcx(64).ok();
        cpu.write_rdx(OUT_BUF).ok();
        cpu.write_rsp(STACK_TOP).ok();
        let result = handle_get_current_directory_a(&mut HandlerContext::new(
            &mut cpu,
            test_env(),
            &mut state,
        ))
        .expect("GetCurrentDirectoryA handler");
        assert_eq!(result.return_value, 6);
        assert_eq!(read_ansi(&mut cpu, OUT_BUF), r"C:\App");
        assert_eq!(state.process.last_error, 0);
    }

    #[test]
    fn empty_or_null_path_fails_path_not_found() {
        let fixture = Fixture::bottle();
        let mut cpu = test_engine();
        let mut state = winapi_state_default();
        state.file_io.volumes = fixture.volumes();

        assert_eq!(run_set_w(&mut cpu, &mut state, 0), 0);
        assert_eq!(state.process.last_error, 3);
        write_utf16(&mut cpu, STR_BUF, "");
        assert_eq!(run_set_w(&mut cpu, &mut state, STR_BUF), 0);
        assert_eq!(state.process.last_error, 3);
        assert_eq!(stored_cwd(&state), r"C:\");
    }
}
