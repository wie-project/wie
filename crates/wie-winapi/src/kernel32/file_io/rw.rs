use crate::console::line_edit::Request;
use crate::console::stdin::{self, HostInput};
use crate::win64_args::arg;

use super::{
    Context, ERROR_ACCESS_DENIED, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_READ_FAULT,
    FAKE_STDERR_HANDLE, FAKE_STDIN_HANDLE, FAKE_STDOUT_HANDLE, HandlerContext, Result,
    WinApiHandlerResult, find_open_file, find_open_file_mut, is_main_module_path,
    is_open_file_handle, read_u64, write_guest_u32,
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
/// Read `count` bytes at `offset` of an open host file into guest memory, and
/// answer how many there were.
fn read_into_guest(
    engine: &mut dyn wie_cpu::CpuEngine,
    file: &std::fs::File,
    offset: u64,
    buffer_va: u64,
    count: usize,
) -> Result<std::io::Result<usize>> {
    if count == 0 {
        return Ok(Ok(0));
    }
    // Straight into guest memory when the destination is one mapped, writable
    // span. `host_slice_mut` denies executable spans, so no translation goes
    // stale; anything it denies goes through a copy.
    if let Some(buffer) = engine.host_slice_mut(buffer_va, count) {
        return Ok(crate::vfs::read_file_at(file, offset, buffer));
    }
    let mut copy = vec![0_u8; count];
    let read = crate::vfs::read_file_at(file, offset, &mut copy);
    if let Ok(read) = read {
        engine
            .mem_write(buffer_va, copy.get(..read).unwrap_or_default())
            .context("failed to write ReadFile bytes")?;
    }
    Ok(read)
}

/// The Win32 code for a host write that failed.
pub(super) fn write_error(error: &std::io::Error) -> u32 {
    /// `ERROR_DISK_FULL`.
    const ERROR_DISK_FULL: u32 = 112;
    tracing::warn!(%error, "write to a host file failed");
    match error.kind() {
        std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded => ERROR_DISK_FULL,
        _ => ERROR_ACCESS_DENIED,
    }
}

/// The part of `ReadFile` on the console that hands out what the stdin buffer has.
fn read_stdin_buffer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let buffer_va = engine.read_rdx()?;
    let bytes_to_read = engine.read_r8()? & u64::from(u32::MAX);
    let bytes_read_va = engine.read_r9()?;
    let requested =
        usize::try_from(bytes_to_read).context("ReadFile byte count does not fit usize")?;
    let available = state
        .file_io
        .stdin_bytes
        .len()
        .saturating_sub(state.file_io.stdin_cursor);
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
    ctx.finish(1)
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
        let raw = state.console().input_mode() & crate::console::ENABLE_LINE_INPUT == 0
            && state.file_io.stdin_mode == crate::GuestStdinMode::LiveHost
            && state.console().is_tty();
        let empty = state.file_io.stdin_cursor >= state.file_io.stdin_bytes.len();
        if empty && state.file_io.stdin_mode == crate::GuestStdinMode::LiveHost {
            return stdin::refill(ctx, raw, Request::default(), |ctx, input| match input {
                HostInput::Bytes(_) => read_stdin_buffer(ctx),
                // Host EOF → success with 0 bytes (already zeroed count).
                HostInput::Eof => {
                    ctx.state.process.last_error = 0;
                    ctx.finish(1)
                }
                // The same, as on Windows, with a last error to tell it by.
                HostInput::Interrupted => {
                    ctx.state
                        .set_last_error(super::super::ERROR_OPERATION_ABORTED);
                    ctx.finish(1)
                }
                HostInput::Failed => {
                    ctx.state.process.last_error = ERROR_READ_FAULT;
                    ctx.finish(0)
                }
            });
        }
        return read_stdin_buffer(ctx);
    }

    // Console stdout/stderr are not readable.
    if is_console_output_handle(handle) {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return ctx.finish(0);
    }

    // A `CreatePipe` end is a cross-session IPC handle: its ring lives in
    // `crate::ipc`, so a child inherited the same object the parent wrote.
    if state.kernel.sync.pipe_end(handle).is_some() {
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
    let is_pipe = state.kernel.sync.named_pipe(handle).is_some();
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

    if !is_open_file_handle(state, handle) {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return ctx.finish(0);
    }
    // Best effort: without a slot the cursor is ours alone.
    let _ = crate::guest_io_host::sync_host_cursor_from_guest(engine, state, handle).ok();
    // A synchronous handle with an `OVERLAPPED` reads at `Offset`/`OffsetHigh`
    // (+16/+20), not at the file pointer. libuv's positional read relies on
    // it: it restores the pointer after each read, so ignoring the offset
    // re-read the file head forever and `readFileSync` never saw EOF.
    let overlapped_va = arg(engine, 4).unwrap_or(0);
    let at = if overlapped_va == 0 {
        None
    } else {
        // `Offset` then `OffsetHigh` is one little-endian u64.
        Some(read_u64(engine, overlapped_va + 16).context("ReadFile OVERLAPPED offset")?)
    };
    let requested =
        usize::try_from(bytes_to_read).context("ReadFile byte count does not fit usize")?;

    // Claim the range under the lock and read it without: a second read of the
    // handle starts where this one ends. A read past the end of the file is a
    // success of 0 bytes, which DOOM Retro does past a WAD lump's end.
    let open_file =
        find_open_file_mut(state, handle).context("open file vanished during ReadFile")?;
    let offset = at.unwrap_or(open_file.cursor);
    let count = usize::try_from(open_file.size().saturating_sub(offset))
        .unwrap_or(usize::MAX)
        .min(requested);
    open_file.cursor = offset.saturating_add(u64::try_from(count).unwrap_or(0));
    let cursor_after = open_file.cursor;
    let path = open_file.path.clone();
    let file = open_file.file.clone();
    if is_main_module_path(state, &path) {
        state.file_io.executable_file_cursor = cursor_after;
    }
    let _ = crate::guest_io_host::sync_slot_from_host(engine, state, handle).ok();

    let read = move |engine: &mut dyn wie_cpu::CpuEngine, read: std::io::Result<usize>| {
        let read = read.map(|read| u32::try_from(read).unwrap_or(0));
        if bytes_read_va != 0
            && let Ok(read) = read
        {
            write_guest_u32(engine, bytes_read_va, read)?;
        }
        anyhow::Ok(read)
    };
    let finish = move |ctx: &mut HandlerContext<'_>, read: Result<std::io::Result<u32>>| {
        let read = match read? {
            Ok(read) => read,
            Err(error) => {
                tracing::warn!(%path, offset, count, %error, "ReadFile failed");
                ctx.state.process.last_error = ERROR_READ_FAULT;
                return ctx.finish(0);
            }
        };
        ctx.state.process.last_error = 0;
        if overlapped_va != 0 {
            crate::kernel32::os_floor::finish_file_overlapped(
                ctx.engine,
                ctx.state,
                handle,
                overlapped_va,
                read,
            );
        }
        // The read side of the open/read chain: one line per real-file read (the
        // console paths return earlier).
        tracing::info!(handle, %path, offset, read, "ReadFile");
        ctx.finish(1)
    };
    let Some(file) = file else {
        // A virtual file, whose bytes are in the state.
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        let bytes = find_open_file(state, handle)
            .and_then(|file| file.bytes.get(start..)?.get(..count))
            .unwrap_or_default();
        engine
            .mem_write(buffer_va, bytes)
            .context("failed to write ReadFile bytes")?;
        let read = read(engine, Ok(count));
        return finish(ctx, read);
    };
    ctx.unlocked(
        move |engine| {
            let done = read_into_guest(engine, &file, offset, buffer_va, count)?;
            read(engine, done)
        },
        finish,
    )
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
        if state.console().pty.is_some() {
            let text = crate::console::codepage::terminal_text(state.console(), data);
            crate::console::api::emit_text_from_bytes(state, &text);
            state.flush_console();
        } else if handle == FAKE_STDOUT_HANDLE && !state.console().stream_buf.is_empty() {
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
    if state.kernel.sync.pipe_end(handle).is_some() {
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
    let is_pipe = state.kernel.sync.named_pipe(handle).is_some();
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

    let Some(null_device) = find_open_file(state, handle).map(|file| file.null_device) else {
        tracing::debug!(handle, buffer = buffer_va, "WriteFile invalid handle");
        state.process.last_error = ERROR_INVALID_HANDLE;
        return ctx.finish(0);
    };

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

    // The seek stub moves the cursor in the guest table without a host stop.
    let _ = crate::guest_io_host::sync_host_cursor_from_guest(engine, state, handle).ok();
    // A synchronous handle with an `OVERLAPPED` writes at `Offset`/`OffsetHigh`
    // (+16/+20), as `ReadFile` reads there. Chromium's disk cache writes every
    // block this way; ignoring the offset stacked them all at the file pointer.
    let overlapped_va = arg(engine, 4).unwrap_or(0);
    let at = if overlapped_va == 0 {
        None
    } else {
        Some(read_u64(engine, overlapped_va + 16).context("WriteFile OVERLAPPED offset")?)
    };
    let write_len =
        usize::try_from(bytes_to_write).context("WriteFile byte count does not fit usize")?;
    let mut data = vec![0_u8; write_len];
    if write_len > 0 {
        engine
            .mem_read(buffer_va, &mut data)
            .context("failed to read WriteFile source buffer")?;
    }

    // Claim the range under the lock, as `ReadFile` does.
    let open_file =
        find_open_file_mut(state, handle).context("open file vanished during WriteFile")?;
    let append = open_file.append_only;
    let offset = match at {
        // Both halves 0xFFFFFFFF mean "the end of the file".
        Some(u64::MAX) => open_file.size(),
        _ if append => open_file.size(),
        Some(offset) => offset,
        None => open_file.cursor,
    };
    open_file.cursor = offset
        .checked_add(bytes_to_write)
        .context("WriteFile cursor overflow")?;
    let cursor_after = open_file.cursor;
    let path = open_file.path.clone();
    // An append must find the end and write there in one step, and a virtual
    // file is in the state: both write under the lock.
    let written_here =
        (append || open_file.file.is_none()).then(|| open_file.write_at(offset, &data));
    let file = open_file.file.clone();
    if is_main_module_path(state, &path) {
        state.file_io.executable_file_cursor = cursor_after;
    }

    let finish = move |ctx: &mut HandlerContext<'_>,
                       (written, data): (std::io::Result<()>, Vec<u8>)| {
        let engine = &mut *ctx.engine;
        let state = &mut *ctx.state;
        if let Err(error) = written {
            state.process.last_error = write_error(&error);
            return ctx.finish(0);
        }
        // The other handles on a virtual file and the mapped views are the same
        // bytes on Windows; WIE's are copies, so the write is mirrored into them.
        super::coherence::mirror_to_siblings(state, handle, Some((offset, &data)));
        super::coherence::publish_sibling_sizes(engine, state, handle);
        let host_id = find_open_file(state, handle).and_then(|file| file.host_id);
        super::coherence::refresh_views(engine, state, (host_id, &path), offset, &data)?;
        // The seek and size stubs must see this write.
        let _ = crate::guest_io_host::sync_slot_from_host(engine, state, handle).ok();

        let written = u32::try_from(write_len).context("WriteFile byte count does not fit u32")?;
        if bytes_written_va != 0 {
            write_guest_u32(engine, bytes_written_va, written)?;
        }
        crate::kernel32::os_floor::finish_file_overlapped(
            engine,
            state,
            handle,
            overlapped_va,
            written,
        );
        tracing::debug!(handle, offset, written, %path, "WriteFile");
        state.process.last_error = 0;
        ctx.finish(1)
    };
    match (written_here, file) {
        (None, Some(file)) => ctx.unlocked(
            move |_| (crate::vfs::write_file_at(&file, offset, &data), data),
            finish,
        ),
        (written, _) => finish(ctx, (written.unwrap_or(Ok(())), data)),
    }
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
    if let Some(file) = state.kernel.sync.file_mut(handle) {
        let mut data = vec![0_u8; usize::try_from(to_read).unwrap_or(0)];
        let read_len = file.read_at(file.cursor, &mut data).unwrap_or(0);
        engine.mem_write(buf, data.get(..read_len).unwrap_or_default())?;
        file.cursor = file
            .cursor
            .saturating_add(u64::try_from(read_len).unwrap_or(0));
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
    if let Some(file) = state.kernel.sync.file_mut(handle) {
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
    let (is_written, path, cursor_before) = match state.kernel.sync.file_mut(handle) {
        Some(file) => {
            let path = file.path.clone();
            let cursor_before = file.cursor;
            if let Err(error) = file.write_at(cursor_before, data) {
                state.process.last_error = write_error(&error);
                return ctx.finish(0);
            }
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
    if state.kernel.sync.named_pipe(handle).is_some() {
        return crate::kernel32::os_floor::handle_pipe_flush(ctx);
    }
    let return_value = if is_open_file_handle(state, handle) {
        // Every write reached the host file when it was made.
        state.process.last_error = 0;
        1
    } else {
        state.process.last_error = ERROR_INVALID_HANDLE;
        0
    };
    ctx.finish(return_value)
}
