use crate::console::stdin::refill_stdin_from_host;
use crate::win64_args::arg;

use super::{
    Context, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_READ_FAULT, FAKE_STDERR_HANDLE,
    FAKE_STDIN_HANDLE, FAKE_STDOUT_HANDLE, HandlerContext, Result, WinApiHandlerResult,
    find_open_file, find_open_file_mut, guest_basename, is_main_module_path, is_open_file_handle,
    maybe_promote_open_file_to_streaming, paths_match_guest, persist_open_file_to_host, read_u64,
    write_guest_u32,
};

pub(crate) fn is_console_output_handle(handle: u64) -> bool {
    matches!(handle, FAKE_STDOUT_HANDLE | FAKE_STDERR_HANDLE)
}
pub(crate) fn write_host_console_handle(handle: u64, bytes: &[u8]) {
    let fd = if handle == FAKE_STDOUT_HANDLE {
        libc::STDOUT_FILENO
    } else {
        libc::STDERR_FILENO
    };
    // Single shared implementation — see `host_term::write_all_fd` for why this is
    // a raw fd write rather than `std::io`.
    crate::console::host_term::write_all_fd(fd, bytes);
}
/// Read up to `dst.len()` bytes at `cursor` from the handle's cached stream, or
/// from the host path when no stream is cached. Returns the byte count.
///
/// `host` is only consulted when `cached` is `None`, so the streaming hot loop
/// (stream always cached) can pass the path straight from the open-file record
/// without carrying it — or a clone of it — past the record's borrow.
fn read_into_host(
    cached: &Option<std::sync::Arc<std::sync::Mutex<std::fs::File>>>,
    host: Option<&std::path::Path>,
    cursor: u64,
    dst: &mut [u8],
) -> usize {
    if let Some(file) = cached {
        crate::vfs::cached_read_at(file, cursor, dst).unwrap_or(0)
    } else if let Some(host) = host {
        crate::vfs::host_read_at(host, cursor, dst).unwrap_or(0)
    } else {
        0
    }
}

pub fn handle_read_file(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine.read_rcx()?;
    let buffer_va = engine.read_rdx()?;
    // A DWORD: the register's upper half is undefined.
    let bytes_to_read = engine.read_r8()? & u64::from(u32::MAX);
    let bytes_read_va = engine.read_r9()?;

    // Microsoft Learn: sets *lpNumberOfBytesRead to zero before any work/error check.
    if bytes_read_va != 0 {
        write_guest_u32(engine, bytes_read_va, 0)?;
    }

    if buffer_va == 0 {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }

    // Console stdin: inject buffer, then optional live host line-fill.
    if handle == FAKE_STDIN_HANDLE {
        // A prompt must be on screen before the guest waits for the answer.
        state.flush_console();
        let raw = state.console().input_mode & crate::console::ENABLE_LINE_INPUT == 0
            && state.file_io.stdin_mode == crate::GuestStdinMode::LiveHost
            && crate::console::host_term::is_tty();
        if raw && state.file_io.stdin_cursor >= state.file_io.stdin_bytes.len() {
            crate::console::stdin::refill_stdin_raw(&mut state.file_io);
        }
        let requested =
            usize::try_from(bytes_to_read).context("ReadFile byte count does not fit usize")?;

        let mut available = state
            .file_io
            .stdin_bytes
            .len()
            .saturating_sub(state.file_io.stdin_cursor);
        if available == 0 && !raw && state.file_io.stdin_mode == crate::GuestStdinMode::LiveHost {
            match refill_stdin_from_host(
                &mut state.file_io,
                crate::console::stdin::MAX_HOST_STDIN_LINE,
            ) {
                Ok(true) => {
                    available = state
                        .file_io
                        .stdin_bytes
                        .len()
                        .saturating_sub(state.file_io.stdin_cursor);
                }
                Ok(false) => {
                    // Host EOF → success with 0 bytes (already zeroed count).
                    state.process.last_error = 0;
                    return ctx.finish(1);
                }
                Err(()) => {
                    state.process.last_error = ERROR_READ_FAULT;
                    return ctx.finish(0);
                }
            }
        }

        let read_len = requested.min(available);
        if read_len > 0 {
            let end = state
                .file_io
                .stdin_cursor
                .checked_add(read_len)
                .context("ReadFile stdin end overflow")?;
            let data = state
                .file_io
                .stdin_bytes
                .get(state.file_io.stdin_cursor..end)
                .context("ReadFile stdin slice out of range")?;
            engine
                .mem_write(buffer_va, data)
                .context("failed to write ReadFile stdin bytes")?;
            state.file_io.stdin_cursor = end;
            if bytes_read_va != 0 {
                let read_len_u32 =
                    u32::try_from(read_len).context("ReadFile byte count does not fit u32")?;
                write_guest_u32(engine, bytes_read_va, read_len_u32)?;
            }
        }
        // available == 0 && InjectOnly → inject exhausted → EOF (0 bytes, success).
        state.process.last_error = 0;
        return ctx.finish(1);
    }

    // Console stdout/stderr are not readable.
    if is_console_output_handle(handle) {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return ctx.finish(0);
    }

    // A `CreatePipe` end is a cross-session IPC handle: its ring lives in
    // `crate::ipc`, so a child inherited the same object the parent wrote.
    if state.ipc().is_pipe_handle(handle) {
        return crate::kernel32::ipc::handle_anonymous_pipe_read(
            ctx,
            handle,
            buffer_va,
            bytes_to_read,
            bytes_read_va,
        );
    }

    // A named-pipe end is not a file: the pipe table owns its bytes, and a read
    // with nothing queued parks and re-enters instead of returning EOF.
    let is_pipe = crate::kernel32::os_floor::is_pipe_handle(state, handle);
    if is_pipe {
        // Argument 5 is `LPOVERLAPPED`: a port-associated handle completes
        // through the port, not through `lpNumberOfBytesRead`.
        let overlapped = arg(engine, 4).unwrap_or(0);
        return crate::kernel32::os_floor::handle_pipe_read(
            ctx,
            handle,
            buffer_va,
            bytes_to_read,
            bytes_read_va,
            overlapped,
        );
    }

    // Single classification lookup: existence + streaming flag (replaces the
    // separate `is_open_file_handle` probe).
    let (streaming, slotted) = match find_open_file(state, handle) {
        Some(f) => (f.streaming, f.guest_slot_index.is_some()),
        None => {
            state.process.last_error = ERROR_INVALID_HANDLE;
            return ctx.finish(0);
        }
    };

    // Best-effort teardown: failure to sync is not fatal.
    let _ = crate::guest_io_host::sync_host_cursor_from_guest(engine, state, handle).ok();
    // A synchronous handle with an `OVERLAPPED` reads at `Offset`/`OffsetHigh`
    // (+16/+20), not at the file pointer. libuv's positional read relies on
    // it: it restores the pointer after each read, so ignoring the offset
    // re-read the file head forever and `readFileSync` never saw EOF.
    let overlapped_va = arg(engine, 4).unwrap_or(0);
    if overlapped_va != 0 {
        // `Offset` then `OffsetHigh` is one little-endian u64.
        let offset = read_u64(engine, overlapped_va + 16).context("ReadFile OVERLAPPED offset")?;
        if let Some(open_file) = find_open_file_mut(state, handle) {
            open_file.cursor = offset;
        }
    }
    let requested =
        usize::try_from(bytes_to_read).context("ReadFile byte count does not fit usize")?;
    // Does this handle hold a guest-I/O handle-table slot (published length +
    // cursor, which serves the guest seek/size acceleration) and still reach
    // the host handler? Then the slot bought *this* call nothing — every read is
    // a host read since the byte mirror was removed. See `readfile_slots`.
    crate::kernel32::file_stages::count_read_file_call(slotted, bytes_to_read);

    if streaming {
        // One `open_files` lookup serves the whole streaming call: the borrow
        // is held across the read, so the cursor is written back through it
        // instead of a second lookup, and the main-module verdict is computed
        // against the borrowed path (neither side can change during the read).
        // The paths are `Arc`s, so nothing here allocates: the stream cache
        // clone is a refcount bump and the host path is only read, never
        // copied — the hot loop (16385 reads for a 512 MiB 7-Zip hash) does
        // one table lookup plus the pread.
        let (is_main, cursor_after) = {
            let open_file = state
                .file_io
                .open_files
                .get_mut(&handle)
                .context("open file vanished during ReadFile")?;
            let is_main = paths_match_guest(&open_file.path, &state.process.main_module_path)
                || guest_basename(&open_file.path)
                    .eq_ignore_ascii_case(&state.process.main_module_file_name);
            let Some(host) = open_file.host_path.as_deref() else {
                state.process.last_error = ERROR_INVALID_HANDLE;
                return ctx.finish(0);
            };
            let cursor_before = open_file.cursor;
            // Cache an open `File` per handle so streaming ReadFile loops don't
            // reopen the host file on every 64 KiB chunk.
            let cached = state
                .file_io
                .cached_streams
                .get(&handle)
                .cloned()
                .or_else(|| {
                    let stream = crate::vfs::open_stream_cached(host).ok()?;
                    state.file_io.cached_streams.insert(handle, stream.clone());
                    Some(stream)
                });
            // Read straight into guest memory when the destination is one mapped,
            // writable span. The old shape allocated `requested` bytes, let libc
            // zero them, read into them, truncated to `bytes_read` and then copied the
            // result into the guest: three passes per chunk over a buffer whose
            // first memset was thrown away. `host_slice_mut` denies executable
            // spans (so no SMC invalidation is owed), and a span that is not
            // resolvable — multi-arena, or nothing mapped — falls back to the
            // bounce buffer below.
            //
            // The probe and the use are two calls because the returned borrow must
            // end before the fallback can touch `engine` mutably again.
            let can_read_directly =
                requested > 0 && engine.host_slice_mut(buffer_va, requested).is_some();
            let bytes_read = if can_read_directly {
                let dst = engine
                    .host_slice_mut(buffer_va, requested)
                    .unwrap_or(&mut []);
                read_into_host(&cached, Some(host), cursor_before, dst)
            } else {
                let mut bounce = vec![0_u8; requested];
                let bytes_read = read_into_host(&cached, Some(host), cursor_before, &mut bounce);
                if bytes_read > 0 {
                    let head = bounce.get(..bytes_read).context("ReadFile bounce bounds")?;
                    engine
                        .mem_write(buffer_va, head)
                        .context("failed to write ReadFile stream bytes")?;
                }
                bytes_read
            };
            let cursor_after = cursor_before.saturating_add(u64::try_from(bytes_read).unwrap_or(0));
            open_file.cursor = cursor_after;
            if bytes_read_va != 0 {
                write_guest_u32(
                    engine,
                    bytes_read_va,
                    u32::try_from(bytes_read).unwrap_or(0),
                )?;
            }
            (is_main, cursor_after)
        };
        if is_main {
            state.file_io.executable_file_cursor = cursor_after;
        }
        state.process.last_error = 0;
    } else {
        // Buffered path: exe-flag strings are cloned before the single
        // mutable borrow so no extra hash lookups are needed inside.
        let is_exe_of = {
            let process = &state.process;
            let main_path = process.main_module_path.clone();
            let main_name = process.main_module_file_name.clone();
            move |pg: &str| {
                paths_match_guest(pg, &main_path)
                    || guest_basename(pg).eq_ignore_ascii_case(&main_name)
            }
        };
        // Phase 1: advance cursor and capture the slice bounds without cloning
        // the path/body. The byte count is what phase 2 needs, not an end
        // offset: `saturating_sub` already turns a cursor past the end into a
        // zero-byte read, and Windows answers that read with TRUE and 0 bytes —
        // only a *negative* SetFilePointer is refused. DOOM Retro seeks past a
        // WAD lump's end and reads there, which must not be an error.
        let (start, read_len, cursor_after, is_exe, path_disp) = {
            let (cursor_usize, read_len, cursor_after, path_for_exe) = {
                let open_file = find_open_file_mut(state, handle)
                    .context("open file vanished during ReadFile")?;

                let cursor_before = open_file.cursor;
                let cursor_usize =
                    usize::try_from(cursor_before).context("file cursor does not fit usize")?;
                let available = open_file.bytes.len().saturating_sub(cursor_usize);
                let read_len = requested.min(available);
                let read_len_u64 =
                    u64::try_from(read_len).context("ReadFile byte count does not fit u64")?;
                open_file.cursor = cursor_before
                    .checked_add(read_len_u64)
                    .context("ReadFile cursor overflow")?;
                (
                    cursor_usize,
                    read_len,
                    open_file.cursor,
                    open_file.path.clone(),
                )
            };
            let is_exe = is_exe_of(&path_for_exe);
            (cursor_usize, read_len, cursor_after, is_exe, path_for_exe)
        };

        // Phase 2: immutable borrow for zero-copy mem_write of the file slice.
        {
            let open_file =
                find_open_file(state, handle).context("ReadFile write: open file vanished")?;
            // `start > bytes.len()` is exactly the past-EOF case, and clamping
            // it is what keeps this slice honest: the `read_len` phase 1 already
            // charged to the cursor is the length taken here.
            let start = start.min(open_file.bytes.len());
            let data = open_file
                .bytes
                .get(start..start + read_len)
                .context("ReadFile slice out of range")?;
            engine
                .mem_write(buffer_va, data)
                .context("failed to write ReadFile bytes")?;

            let read_len_u32 =
                u32::try_from(data.len()).context("ReadFile byte count does not fit u32")?;
            if bytes_read_va != 0 {
                write_guest_u32(engine, bytes_read_va, read_len_u32)?;
            }
        }

        if is_exe {
            state.file_io.executable_file_cursor = cursor_after;
        }

        state.process.last_error = 0;
        // Best-effort teardown: failure to sync is not fatal.
        let _ = crate::guest_io_host::sync_slot_from_host(engine, state, handle).ok();
        // The read side of the open/read chain: one line per real-file read
        // (the console paths return earlier). Failures return before this
        // point, so reaching here means success.
        tracing::info!(handle, path = %path_disp, ret = 1_u64, "ReadFile");
    }

    // The read side of the open/read chain: one line per real-file read (the
    // console paths return earlier) — see the buffered branch's info! line.
    // Failures return earlier, so reaching this line means success.
    if overlapped_va != 0 {
        let end = find_open_file(state, handle).map_or(0, |open_file| open_file.cursor);
        let offset = read_u64(engine, overlapped_va + 16).context("ReadFile OVERLAPPED offset")?;
        crate::kernel32::os_floor::finish_file_overlapped(
            engine,
            state,
            handle,
            overlapped_va,
            u32::try_from(end.saturating_sub(offset)).unwrap_or(0),
        );
    }
    let return_value = 1_u64;
    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!WriteFile`.
pub fn handle_write_file(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine
        .read_rcx()
        .context("failed to read RCX for WriteFile")?;

    let buffer_va = engine
        .read_rdx()
        .context("failed to read RDX for WriteFile")?;

    let bytes_to_write = engine
        .read_r8()
        .context("failed to read R8 for WriteFile")?
        & u64::from(u32::MAX);

    let bytes_written_va = engine
        .read_r9()
        .context("failed to read R9 for WriteFile")?;

    // Mirror ReadFile: zero the optional out-count before validation.
    if bytes_written_va != 0 {
        write_guest_u32(engine, bytes_written_va, 0)?;
    }

    if buffer_va == 0 {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }

    // Console stdout/stderr → host console.
    if is_console_output_handle(handle) {
        let write_len =
            usize::try_from(bytes_to_write).context("WriteFile byte count does not fit usize")?;
        let mut data = vec![0_u8; write_len];
        if write_len > 0 {
            engine
                .mem_read(buffer_va, &mut data)
                .context("failed to read WriteFile console buffer")?;
        }
        // Behind output still waiting for its frame boundary, queue; otherwise
        // write through.
        if handle == FAKE_STDOUT_HANDLE && !state.console().stream_buf.is_empty() {
            crate::console::api::emit_text_from_bytes(state, &data);
        } else {
            write_host_console_handle(handle, &data);
        }
        if bytes_written_va != 0 {
            let write_len_u32 =
                u32::try_from(write_len).context("WriteFile byte count does not fit u32")?;
            write_guest_u32(engine, bytes_written_va, write_len_u32)?;
        }
        state.process.last_error = 0;
        return ctx.finish(1);
    }

    // Console stdin is not writable.
    if handle == FAKE_STDIN_HANDLE {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return ctx.finish(0);
    }

    // A `CreatePipe` end (see ReadFile): the ring is the cross-session object.
    if state.ipc().is_pipe_handle(handle) {
        return crate::kernel32::ipc::handle_anonymous_pipe_write(
            ctx,
            handle,
            buffer_va,
            bytes_to_write,
            bytes_written_va,
        );
    }

    // A named-pipe end is not a file: write into the instance's ring, blocking
    // (park + re-enter) when it is full.
    let is_pipe = crate::kernel32::os_floor::is_pipe_handle(state, handle);
    if is_pipe {
        let overlapped = arg(engine, 4).unwrap_or(0);
        return crate::kernel32::os_floor::handle_pipe_write(
            ctx,
            handle,
            buffer_va,
            bytes_to_write,
            bytes_written_va,
            overlapped,
        );
    }

    // One lookup decides both the handle's validity and its streaming flag.
    let found = find_open_file(state, handle);
    let success = found.is_some();
    let streaming = found.is_some_and(|f| f.streaming);
    let null_device = found.is_some_and(|f| f.null_device);

    // `NUL` swallows everything and reports a full write; the buffer is not
    // even read, so a bogus one costs nothing.
    if null_device {
        if bytes_written_va != 0 {
            let write_len =
                u32::try_from(bytes_to_write).context("WriteFile byte count does not fit u32")?;
            write_guest_u32(engine, bytes_written_va, write_len)?;
        }
        state.process.last_error = 0;
        return ctx.finish(1);
    }

    // A synchronous handle with an `OVERLAPPED` writes at `Offset`/`OffsetHigh`
    // (+16/+20), as `ReadFile` reads there. Chromium's disk cache writes every
    // block this way; ignoring the offset stacked them all at the file pointer.
    // The seek stub moves the cursor in the guest table without a host stop.
    if success {
        let _ = crate::guest_io_host::sync_host_cursor_from_guest(engine, state, handle).ok();
    }
    let overlapped_va = arg(engine, 4).unwrap_or(0);
    if success && overlapped_va != 0 {
        let offset = read_u64(engine, overlapped_va + 16).context("WriteFile OVERLAPPED offset")?;
        if let Some(open_file) = find_open_file_mut(state, handle) {
            // Both halves 0xFFFFFFFF mean "the end of the file".
            open_file.cursor = if offset == u64::MAX {
                open_file.size()
            } else {
                offset
            };
        }
    }
    if let Some(open_file) = find_open_file_mut(state, handle)
        && open_file.append_only
    {
        open_file.cursor = open_file.size();
    }

    if success {
        let write_len =
            usize::try_from(bytes_to_write).context("WriteFile byte count does not fit usize")?;

        let mut data = vec![0_u8; write_len];
        if write_len > 0 {
            engine
                .mem_read(buffer_va, &mut data)
                .context("failed to read WriteFile source buffer")?;
        }

        let (path, cursor_before, cursor_after, file_size) = if streaming {
            // One `open_files` lookup held across the write: the cursor
            // write-back and the size read go through the same borrow instead
            // of two more lookups, the stream cache clone is a refcount bump,
            // and the paths are `Arc`s — the streaming hot loop (1391 writes
            // for a 64 MiB 7-Zip archive) allocates nothing per call.
            let open_file = state
                .file_io
                .open_files
                .get_mut(&handle)
                .context("open file vanished during WriteFile")?;
            let host = open_file
                .host_path
                .clone()
                .ok_or_else(|| anyhow::anyhow!("streaming file missing host_path"))?;
            let cursor_before = open_file.cursor;
            let path = open_file.path.clone();
            let cached = state
                .file_io
                .cached_streams
                .get(&handle)
                .cloned()
                .or_else(|| {
                    let stream = crate::vfs::open_stream_cached(&host).ok()?;
                    state.file_io.cached_streams.insert(handle, stream.clone());
                    Some(stream)
                });
            if let Some(ref stream) = cached {
                crate::vfs::cached_write_at(stream, cursor_before, &data)
                    .map_err(|e| anyhow::anyhow!("host WriteFile (cached): {e}"))?;
            } else {
                crate::vfs::host_write_at(&host, cursor_before, &data)
                    .map_err(|e| anyhow::anyhow!("host WriteFile: {e}"))?;
            }
            let write_len_u64 =
                u64::try_from(write_len).context("WriteFile byte count does not fit u64")?;
            let cursor_after = cursor_before
                .checked_add(write_len_u64)
                .context("WriteFile cursor overflow")?;
            open_file.cursor = cursor_after;
            let file_size = open_file.size();
            (path, cursor_before, cursor_after, file_size)
        } else {
            let open_file =
                find_open_file_mut(state, handle).context("open file vanished during WriteFile")?;

            let cursor_before = open_file.cursor;
            let path = open_file.path.clone();

            let cursor_usize =
                usize::try_from(cursor_before).context("file cursor does not fit usize")?;

            let end = cursor_usize
                .checked_add(write_len)
                .context("WriteFile end offset overflow")?;

            if end > open_file.bytes.len() {
                open_file.bytes.resize(end, 0);
            }

            open_file
                .bytes
                .get_mut(cursor_usize..end)
                .context("WriteFile slice out of range")?
                .copy_from_slice(&data);

            // The host file no longer matches the buffered bytes, so the
            // close-time write-back must actually run for this handle. (There
            // is no arena mirror to stale any more: `sync_slot_from_host`
            // publishes cursor/size only.)
            open_file.host_dirty = true;

            let write_len_u64 =
                u64::try_from(write_len).context("WriteFile byte count does not fit u64")?;

            open_file.cursor = cursor_before
                .checked_add(write_len_u64)
                .context("WriteFile cursor overflow")?;

            let cursor_after = open_file.cursor;
            let file_size = u64::try_from(open_file.bytes.len()).unwrap_or(0);
            (path, cursor_before, cursor_after, file_size)
        };

        // The other handles and the mapped views of this file are the same
        // bytes on Windows; WIE's are copies, so the write is mirrored into them.
        super::coherence::mirror_to_siblings(state, handle, Some((cursor_before, &data)));
        super::coherence::publish_sibling_sizes(engine, state, handle);
        let host_id = find_open_file(state, handle).and_then(|file| file.host_id);
        super::coherence::refresh_views(engine, state, (host_id, &path), cursor_before, &data)?;

        // Do **not** full-clone / full-rewrite the file on every WriteFile.
        // That was O(n²) host I/O and a 2× temporary RAM spike while the archive
        // grew (classic progressive leak during 7za create). Buffered host files
        // spill once when they cross the streaming threshold; durable flush is
        // CloseHandle / FlushFileBuffers / SetEndOfFile.
        if !streaming {
            maybe_promote_open_file_to_streaming(engine, state, handle);
        }

        // Publish the new cursor/size into the guest handle table, so the
        // guest-side seek/size acceleration sees this write.
        if !streaming {
            let _ = crate::guest_io_host::sync_slot_from_host(engine, state, handle).ok();
        }

        if is_main_module_path(state, &path) {
            state.file_io.executable_file_cursor = cursor_after;
        }

        let write_len_u32 =
            u32::try_from(write_len).context("WriteFile byte count does not fit u32")?;

        if bytes_written_va != 0 {
            write_guest_u32(engine, bytes_written_va, write_len_u32)?;
        }
        crate::kernel32::os_floor::finish_file_overlapped(
            engine,
            state,
            handle,
            overlapped_va,
            write_len_u32,
        );

        tracing::debug!(
            handle,
            buffer = buffer_va,
            requested = bytes_to_write,
            cursor_before,
            actual_write = write_len,
            cursor_after,
            file_size,
            path = %path,
            "WriteFile"
        );

        state.process.last_error = 0;
    } else {
        tracing::debug!(
            handle,
            buffer = buffer_va,
            requested = bytes_to_write,
            "WriteFile invalid handle"
        );
        state.process.last_error = ERROR_INVALID_HANDLE;
    }

    let return_value = u64::from(success);

    ctx.finish(return_value)
}
pub fn handle_backup_read(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine.read_rcx()?;
    let buf = engine.read_rdx()?;
    let to_read = engine.read_r8()? & u64::from(u32::MAX);
    let bytes_read_va = engine.read_r9()?;
    let _context = arg(engine, 4).unwrap_or(0);
    let _secured = arg(engine, 5).unwrap_or(0);
    if bytes_read_va != 0 {
        write_guest_u32(engine, bytes_read_va, 0)?;
    }
    if buf == 0 || to_read == 0 {
        state.process.last_error = 0;
        return ctx.finish(1);
    }
    if let Some(file) = state.file_io.open_files.get_mut(&handle) {
        let cursor_usize = usize::try_from(file.cursor).unwrap_or(0);
        let available = file.bytes.len().saturating_sub(cursor_usize);
        let to_read_usize = usize::try_from(to_read).unwrap_or(0);
        let read_len = to_read_usize.min(available);
        if read_len > 0 {
            if let Some(data) = file
                .bytes
                .get(cursor_usize..cursor_usize.saturating_add(read_len))
            {
                engine.mem_write(buf, data)?;
            }
            file.cursor = file
                .cursor
                .saturating_add(u64::try_from(read_len).unwrap_or(0));
        }
        if bytes_read_va != 0 {
            write_guest_u32(engine, bytes_read_va, u32::try_from(read_len).unwrap_or(0))?;
        }
        state.process.last_error = 0;
        ctx.finish(1)
    } else {
        state.process.last_error = ERROR_INVALID_HANDLE;
        ctx.finish(0)
    }
}
/// Handles `KERNEL32.dll!BackupSeek` — seek within open file bytes.
pub fn handle_backup_seek(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine.read_rcx()?;
    let lo = engine.read_rdx()?;
    let hi = engine.read_r8()?;
    let lo_va = engine.read_r9()?;
    let _hi_va = arg(engine, 4).unwrap_or(0);
    let _context = arg(engine, 5).unwrap_or(0);
    if let Some(file) = state.file_io.open_files.get_mut(&handle) {
        let offset = lo | (hi << 32);
        file.cursor = offset;
        if lo_va != 0 {
            write_guest_u32(
                engine,
                lo_va,
                u32::try_from(offset & 0xFFFF_FFFF).unwrap_or(0),
            )?;
        }
        state.process.last_error = 0;
        ctx.finish(1)
    } else {
        state.process.last_error = ERROR_INVALID_HANDLE;
        ctx.finish(0)
    }
}
/// Handles `KERNEL32.dll!BackupWrite` — write to open file bytes.
pub fn handle_backup_write(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine.read_rcx()?;
    let buf = engine.read_rdx()?;
    let to_write = engine.read_r8()? & u64::from(u32::MAX);
    let written_va = engine.read_r9()?;
    let _context = arg(engine, 4).unwrap_or(0);
    let _secured = arg(engine, 5).unwrap_or(0);
    if written_va != 0 {
        write_guest_u32(engine, written_va, 0)?;
    }
    if buf == 0 || to_write == 0 {
        state.process.last_error = 0;
        return ctx.finish(1);
    }
    let to_write_usize = usize::try_from(to_write).unwrap_or(0);
    let mut chunk = vec![0_u8; to_write_usize];
    engine.mem_read(buf, &mut chunk)?;
    // The buffer is a `WIN32_STREAM_ID` header followed by the stream data;
    // only the data belongs in the file, written at the file pointer. A buffer
    // that does not carry a well-formed standard-stream header keeps the legacy
    // raw-bytes behavior. 20 = the four fixed header fields (two DWORDs, the
    // LARGE_INTEGER Size, dwStreamNameSize); the name, if any, precedes the data.
    const STREAM_ID_HEADER: usize = 20;
    let stream_id = u32::from_le_bytes(
        chunk
            .get(..4)
            .and_then(|b| b.try_into().ok())
            .unwrap_or([0; 4]),
    );
    let stream_size = u64::from_le_bytes(
        chunk
            .get(8..16)
            .and_then(|b| b.try_into().ok())
            .unwrap_or([0; 8]),
    );
    let name_size = u32::from_le_bytes(
        chunk
            .get(16..20)
            .and_then(|b| b.try_into().ok())
            .unwrap_or([0; 4]),
    );
    let data_start = STREAM_ID_HEADER.saturating_add(usize::try_from(name_size).unwrap_or(0));
    let data_end = data_start.saturating_add(usize::try_from(stream_size).unwrap_or(0));
    // Stream IDs 1..=9 are BACKUP_DATA .. BACKUP_SPARSE_BLOCK, the streams a
    // real restore carries; anything else is not a stream header.
    let is_stream =
        chunk.len() >= STREAM_ID_HEADER && data_end <= chunk.len() && (1..=9).contains(&stream_id);
    let data: &[u8] = if is_stream {
        &chunk[data_start..data_end]
    } else {
        &chunk[..]
    };
    let restored = u64::try_from(data.len()).unwrap_or(0);
    let (is_written, path, cursor_before) = match state.file_io.open_files.get_mut(&handle) {
        Some(file) => {
            let path = file.path.clone();
            let cursor_before = file.cursor;
            let cursor_usize = usize::try_from(cursor_before).unwrap_or(0);
            // Extend the file bytes if needed.
            let end = cursor_usize.saturating_add(data.len());
            if end > file.bytes.len() {
                file.bytes.resize(end, 0);
            }
            if let Some(dst) = file.bytes.get_mut(cursor_usize..end) {
                dst.copy_from_slice(data);
            }
            // Buffered bytes mutated: the close-time host write-back is
            // required for this handle.
            file.host_dirty = true;
            // The file pointer advances by the restored data, not by the
            // header bytes the buffer also carried.
            file.cursor = cursor_before.saturating_add(restored);
            if written_va != 0 {
                write_guest_u32(engine, written_va, u32::try_from(to_write).unwrap_or(0))?;
            }
            (true, Some(path), cursor_before)
        }
        None => (false, None, 0),
    };
    if is_written {
        // The other handles and the mapped views of this file are the same
        // bytes on Windows; WIE's are copies, so the write is mirrored into
        // them — the same chain a WriteFile through this handle runs.
        super::coherence::mirror_to_siblings(state, handle, Some((cursor_before, data)));
        super::coherence::publish_sibling_sizes(engine, state, handle);
        if let Some(path) = &path {
            let host_id = find_open_file(state, handle).and_then(|file| file.host_id);
            super::coherence::refresh_views(engine, state, (host_id, path), cursor_before, data)?;
        }
        // Push the new bytes/cursor into the guest-I/O arena before any guest read.
        let _ = crate::guest_io_host::sync_slot_from_host(engine, state, handle).ok();
    }
    state.process.last_error = if is_written { 0 } else { ERROR_INVALID_HANDLE };
    ctx.finish(u64::from(is_written))
}
pub fn handle_flush_file_buffers(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine.read_rcx()?;
    if crate::kernel32::os_floor::is_pipe_handle(state, handle) {
        return crate::kernel32::os_floor::handle_pipe_flush(ctx);
    }
    let return_value = if is_open_file_handle(state, handle) {
        persist_open_file_to_host(state, handle);
        state.process.last_error = 0;
        1
    } else {
        state.process.last_error = ERROR_INVALID_HANDLE;
        0
    };
    ctx.finish(return_value)
}
