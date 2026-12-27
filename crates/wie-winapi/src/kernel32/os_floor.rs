//! Host OS floor primitives in `KERNEL32.dll`:
//! * I/O Completion Ports (IOCP) & Overlapped I/O (`CreateIoCompletionPort`,
//!   `PostQueuedCompletionStatus`, `GetQueuedCompletionStatus(Ex)`, `CancelIo(Ex)`,
//!   `GetOverlappedResult(Ex)`)
//! * Named Pipes (`CreateNamedPipeW/A`, `ConnectNamedPipe`, `DisconnectNamedPipe`,
//!   `WaitNamedPipeW/A`, `SetNamedPipeHandleState`, `PeekNamedPipe`, `GetNamedPipeInfo`,
//!   `GetNamedPipeHandleStateW/A`, `CallNamedPipeW/A`, `TransactNamedPipe`)
//! * Vista+ Threadpool (`CreateThreadpool*`, `SubmitThreadpoolWork`, `QueueUserWorkItem`,
//!   `RegisterWaitForSingleObject`, …)
//! * Job Objects (`CreateJobObjectW/A`, `OpenJobObjectW/A`, `AssignProcessToJobObject`,
//!   `SetInformationJobObject`, `QueryInformationJobObject`, `TerminateJobObject`,
//!   `IsProcessInJob`)
//!
//! All state lives in [`OsFloorState`] inside `DllStateMap` (`DllId::OsFloor`),
//! pure Rust with zero `unsafe`.

use std::collections::VecDeque;

use ahash::{HashMap, HashMapExt, HashSet, HashSetExt};
use anyhow::Result;

use crate::guest_memory::{read_u64, write_u32, write_u64};
use crate::kernel32::{low_u32, read_ansi_string_from_cpu, read_wide_string_from_cpu};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

const INVALID_HANDLE_VALUE: u64 = u64::MAX;
const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_INVALID_HANDLE: u32 = 6;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_NOT_SUPPORTED: u32 = 50;
const WAIT_TIMEOUT: u32 = 258;

const FIRST_OS_FLOOR_HANDLE: u64 = 0x5700_0001;

#[derive(Debug, Clone, Copy)]
struct CompletionPacket {
    bytes: u32,
    key: u64,
    overlapped: u64,
}

#[derive(Debug, Default)]
struct JobObject {
    processes: HashSet<u64>,
    limit_info: Vec<u8>,
}

/// Process-wide host state for IOCPs, named pipes, threadpool objects, and job objects.
#[derive(Debug)]
pub struct OsFloorState {
    iocps: HashMap<u64, VecDeque<CompletionPacket>>,
    pipes_by_handle: HashMap<u64, String>,
    pipes_by_name: HashMap<String, u64>,
    tp_handles: HashSet<u64>,
    jobs: HashMap<u64, JobObject>,
    jobs_by_name: HashMap<String, u64>,
    next_handle: u64,
}

impl Default for OsFloorState {
    fn default() -> Self {
        Self {
            iocps: HashMap::new(),
            pipes_by_handle: HashMap::new(),
            pipes_by_name: HashMap::new(),
            tp_handles: HashSet::new(),
            jobs: HashMap::new(),
            jobs_by_name: HashMap::new(),
            next_handle: FIRST_OS_FLOOR_HANDLE,
        }
    }
}

impl OsFloorState {
    fn alloc_handle(&mut self) -> u64 {
        let h = self.next_handle;
        self.next_handle = h.saturating_add(1);
        h
    }
}

// ── IOCP & Overlapped I/O ───────────────────────────────────────────────────

/// `HANDLE CreateIoCompletionPort(HANDLE FileHandle, HANDLE ExistingCompletionPort,
/// ULONG_PTR CompletionKey, DWORD NumberOfConcurrentThreads)`
pub(crate) fn handle_create_io_completion_port(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _file_handle = ctx.engine.read_rcx()?;
    let existing = ctx.engine.read_rdx()?;
    let _key = ctx.engine.read_r8()?;
    let _threads = ctx.engine.read_r9()?;
    let os = ctx.state.os_floor();
    if existing != 0 {
        if os.iocps.contains_key(&existing) {
            return ctx.finish(existing);
        }
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    }
    let handle = os.alloc_handle();
    os.iocps.insert(handle, VecDeque::new());
    ctx.finish(handle)
}

/// `BOOL PostQueuedCompletionStatus(HANDLE CompletionPort, DWORD dwNumberOfBytesTransferred,
/// ULONG_PTR dwCompletionKey, LPOVERLAPPED lpOverlapped)`
pub(crate) fn handle_post_queued_completion_status(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let port = ctx.engine.read_rcx()?;
    let bytes = low_u32(ctx.engine.read_rdx()?, "PostQueuedCompletionStatus bytes")?;
    let key = ctx.engine.read_r8()?;
    let overlapped = ctx.engine.read_r9()?;
    let Some(queue) = ctx.state.os_floor().iocps.get_mut(&port) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    queue.push_back(CompletionPacket {
        bytes,
        key,
        overlapped,
    });
    ctx.finish(1)
}

/// `BOOL GetQueuedCompletionStatus(HANDLE CompletionPort, LPDWORD lpNumberOfBytesTransferred,
/// PULONG_PTR lpCompletionKey, LPOVERLAPPED *lpOverlapped, DWORD dwMilliseconds)`
pub(crate) fn handle_get_queued_completion_status(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let port = ctx.engine.read_rcx()?;
    let bytes_out = ctx.engine.read_rdx()?;
    let key_out = ctx.engine.read_r8()?;
    let ovl_out = ctx.engine.read_r9()?;
    let _timeout_ms = arg(&mut *ctx.engine, 4)?;
    let packet = {
        let Some(queue) = ctx.state.os_floor().iocps.get_mut(&port) else {
            ctx.state.set_last_error(ERROR_INVALID_HANDLE);
            return ctx.finish(0);
        };
        queue.pop_front()
    };
    let Some(pkt) = packet else {
        if ovl_out != 0 {
            write_u64(&mut *ctx.engine, ovl_out, 0)?;
        }
        ctx.state.set_last_error(WAIT_TIMEOUT);
        return ctx.finish(0);
    };
    if bytes_out != 0 {
        write_u32(&mut *ctx.engine, bytes_out, pkt.bytes)?;
    }
    if key_out != 0 {
        write_u64(&mut *ctx.engine, key_out, pkt.key)?;
    }
    if ovl_out != 0 {
        write_u64(&mut *ctx.engine, ovl_out, pkt.overlapped)?;
    }
    ctx.finish(1)
}

/// `BOOL GetQueuedCompletionStatusEx(HANDLE CompletionPort, LPOVERLAPPED_ENTRY lpCompletionPortEntries,
/// ULONG ulCount, PULONG ulNumEntriesRemoved, DWORD dwMilliseconds, BOOL fAlertable)`
pub(crate) fn handle_get_queued_completion_status_ex(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let port = ctx.engine.read_rcx()?;
    let entries_va = ctx.engine.read_rdx()?;
    let max_count = usize::try_from(low_u32(ctx.engine.read_r8()?, "GQCSEx count")?).unwrap_or(0);
    let removed_out = ctx.engine.read_r9()?;
    if entries_va == 0 || removed_out == 0 || max_count == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let mut popped = Vec::new();
    {
        let Some(queue) = ctx.state.os_floor().iocps.get_mut(&port) else {
            ctx.state.set_last_error(ERROR_INVALID_HANDLE);
            return ctx.finish(0);
        };
        for _ in 0..max_count {
            let Some(pkt) = queue.pop_front() else {
                break;
            };
            popped.push(pkt);
        }
    }
    if popped.is_empty() {
        write_u32(&mut *ctx.engine, removed_out, 0)?;
        ctx.state.set_last_error(WAIT_TIMEOUT);
        return ctx.finish(0);
    }
    let engine = &mut *ctx.engine;
    for (idx, pkt) in popped.iter().enumerate() {
        // OVERLAPPED_ENTRY on x64 (32 bytes):
        // +0x00 lpCompletionKey (8), +0x08 lpOverlapped (8), +0x10 Internal (8), +0x18 dwNumberOfBytesTransferred (4)
        let entry = entries_va + (idx as u64) * 32;
        write_u64(engine, entry, pkt.key)?;
        write_u64(engine, entry + 8, pkt.overlapped)?;
        write_u64(engine, entry + 16, 0)?;
        write_u32(engine, entry + 24, pkt.bytes)?;
        write_u32(engine, entry + 28, 0)?;
    }
    write_u32(
        engine,
        removed_out,
        u32::try_from(popped.len()).unwrap_or(0),
    )?;
    ctx.finish(1)
}

pub(crate) fn handle_cancel_io(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(1)
}

/// `BOOL GetOverlappedResult(HANDLE hFile, LPOVERLAPPED lpOverlapped,
/// LPDWORD lpNumberOfBytesTransferred, BOOL bWait)`
pub(crate) fn handle_get_overlapped_result(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _file = ctx.engine.read_rcx()?;
    let ovl = ctx.engine.read_rdx()?;
    let bytes_out = ctx.engine.read_r8()?;
    if ovl == 0 || bytes_out == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    // OVERLAPPED.InternalHigh at +0x08 stores bytes transferred.
    let transferred = read_u64(&mut *ctx.engine, ovl + 8).unwrap_or(0);
    write_u32(
        &mut *ctx.engine,
        bytes_out,
        u32::try_from(transferred).unwrap_or(0),
    )?;
    ctx.finish(1)
}

// ── Named Pipes ─────────────────────────────────────────────────────────────

pub(crate) fn handle_create_named_pipe_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let name_va = ctx.engine.read_rcx()?;
    if name_va == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(INVALID_HANDLE_VALUE);
    }
    let name = read_wide_string_from_cpu(&mut *ctx.engine, name_va, 512)?.to_ascii_lowercase();
    let os = ctx.state.os_floor();
    let handle = os.alloc_handle();
    os.pipes_by_name.insert(name.clone(), handle);
    os.pipes_by_handle.insert(handle, name);
    ctx.finish(handle)
}

pub(crate) fn handle_create_named_pipe_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let name_va = ctx.engine.read_rcx()?;
    if name_va == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(INVALID_HANDLE_VALUE);
    }
    let name = read_ansi_string_from_cpu(&mut *ctx.engine, name_va, 512)?.to_ascii_lowercase();
    let os = ctx.state.os_floor();
    let handle = os.alloc_handle();
    os.pipes_by_name.insert(name.clone(), handle);
    os.pipes_by_handle.insert(handle, name);
    ctx.finish(handle)
}

pub(crate) fn handle_connect_named_pipe(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    if !ctx.state.os_floor().pipes_by_handle.contains_key(&handle) {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    }
    ctx.finish(1)
}

pub(crate) fn handle_disconnect_named_pipe(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    if !ctx.state.os_floor().pipes_by_handle.contains_key(&handle) {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    }
    ctx.finish(1)
}

pub(crate) fn handle_wait_named_pipe_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let name_va = ctx.engine.read_rcx()?;
    if name_va == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let name = read_wide_string_from_cpu(&mut *ctx.engine, name_va, 512)?.to_ascii_lowercase();
    if ctx.state.os_floor().pipes_by_name.contains_key(&name) {
        ctx.finish(1)
    } else {
        ctx.state.set_last_error(ERROR_FILE_NOT_FOUND);
        ctx.finish(0)
    }
}

pub(crate) fn handle_wait_named_pipe_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let name_va = ctx.engine.read_rcx()?;
    if name_va == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let name = read_ansi_string_from_cpu(&mut *ctx.engine, name_va, 512)?.to_ascii_lowercase();
    if ctx.state.os_floor().pipes_by_name.contains_key(&name) {
        ctx.finish(1)
    } else {
        ctx.state.set_last_error(ERROR_FILE_NOT_FOUND);
        ctx.finish(0)
    }
}

pub(crate) fn handle_get_named_pipe_info(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let flags_out = ctx.engine.read_rdx()?;
    let out_buf = ctx.engine.read_r8()?;
    let in_buf = ctx.engine.read_r9()?;
    let max_inst = arg(&mut *ctx.engine, 4)?;
    let engine = &mut *ctx.engine;
    if flags_out != 0 {
        write_u32(engine, flags_out, 0x0000_0001)?; // PIPE_SERVER_END
    }
    if out_buf != 0 {
        write_u32(engine, out_buf, 4096)?;
    }
    if in_buf != 0 {
        write_u32(engine, in_buf, 4096)?;
    }
    if max_inst != 0 {
        write_u32(engine, max_inst, 255)?;
    }
    ctx.finish(1)
}

pub(crate) fn handle_pipe_unsupported(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.set_last_error(ERROR_NOT_SUPPORTED);
    ctx.finish(0)
}

// ── Vista+ Threadpool ───────────────────────────────────────────────────────

pub(crate) fn handle_tp_alloc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let os = ctx.state.os_floor();
    let handle = os.alloc_handle();
    os.tp_handles.insert(handle);
    ctx.finish(handle)
}

pub(crate) fn handle_tp_close(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    ctx.state.os_floor().tp_handles.remove(&handle);
    ctx.finish(0)
}

pub(crate) fn handle_tp_noop_void(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}

pub(crate) fn handle_tp_noop_true(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(1)
}

pub(crate) fn handle_register_wait_for_single_object(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let out_ptr = ctx.engine.read_rcx()?;
    if out_ptr == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let os = ctx.state.os_floor();
    let handle = os.alloc_handle();
    os.tp_handles.insert(handle);
    write_u64(&mut *ctx.engine, out_ptr, handle)?;
    ctx.finish(1)
}

pub(crate) fn handle_unregister_wait(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    ctx.state.os_floor().tp_handles.remove(&handle);
    ctx.finish(1)
}

// ── Job Objects ─────────────────────────────────────────────────────────────

pub(crate) fn handle_open_job_object_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let name_va = ctx.engine.read_r8()?;
    if name_va == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let key = read_wide_string_from_cpu(&mut *ctx.engine, name_va, 256)?.to_ascii_lowercase();
    if let Some(&handle) = ctx.state.os_floor().jobs_by_name.get(&key) {
        ctx.finish(handle)
    } else {
        ctx.state.set_last_error(ERROR_FILE_NOT_FOUND);
        ctx.finish(0)
    }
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
    if let Some(&handle) = ctx.state.os_floor().jobs_by_name.get(&key) {
        ctx.finish(handle)
    } else {
        ctx.state.set_last_error(ERROR_FILE_NOT_FOUND);
        ctx.finish(0)
    }
}

pub(crate) fn handle_set_information_job_object(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let job_handle = ctx.engine.read_rcx()?;
    let _class = ctx.engine.read_rdx()?;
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
    let Some(job) = ctx.state.os_floor().jobs.get_mut(&job_handle) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    job.limit_info = data;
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
        let Some(job) = ctx.state.os_floor().jobs.get(&job_handle) else {
            ctx.state.set_last_error(ERROR_INVALID_HANDLE);
            return ctx.finish(0);
        };
        job.limit_info.clone()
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
    let Some(job) = ctx.state.os_floor().jobs.get_mut(&job_handle) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    job.processes.clear();
    ctx.finish(1)
}

pub(crate) fn handle_is_process_in_job(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let proc_handle = ctx.engine.read_rcx()?;
    let job_handle = ctx.engine.read_rdx()?;
    let result_ptr = ctx.engine.read_r8()?;
    if result_ptr == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let in_job = if job_handle == 0 {
        ctx.state
            .os_floor()
            .jobs
            .values()
            .any(|j| j.processes.contains(&proc_handle))
    } else {
        ctx.state
            .os_floor()
            .jobs
            .get(&job_handle)
            .is_some_and(|j| j.processes.contains(&proc_handle))
    };
    write_u32(&mut *ctx.engine, result_ptr, u32::from(in_job))?;
    ctx.finish(1)
}
