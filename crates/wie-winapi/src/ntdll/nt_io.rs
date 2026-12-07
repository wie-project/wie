//! The `Nt*` file / thread / object calls Wine's DLLs import from ntdll, and
//! the one Rtl helper (`RtlVirtualUnwind2`) with no separate contract.
//!
//! Each one either forwards to the kernel32 handler whose semantics it shares —
//! `NtReadFile`/`NtWriteFile` are `ReadFile`/`WriteFile`, `NtCancelIoFileEx` is
//! `CancelIo` — or answers `STATUS_NOT_IMPLEMENTED`, an honest NTSTATUS failure
//! the caller handles. Nothing here reports a success it did not perform: the
//! `IO_STATUS_BLOCK` of a not-implemented call carries that status, never
//! `STATUS_SUCCESS` with zero bytes behind it.

use anyhow::{Context, Result};

use super::{
    FAKE_PROCESS_ID, STATUS_INFO_LENGTH_MISMATCH, STATUS_INVALID_HANDLE, STATUS_INVALID_INFO_CLASS,
    STATUS_INVALID_PARAMETER, STATUS_NOT_IMPLEMENTED, STATUS_SUCCESS, STATUS_UNSUCCESSFUL,
};
use crate::guest_memory::{write_u32 as write_guest_u32, write_u64 as write_guest_u64};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

/// `IO_STATUS_BLOCK`: `Status`/`Pointer` u64 @0, `Information` u64 @8.
const IO_STATUS_BLOCK_SIZE: usize = 16;
/// The `Information` field, where a forwarded `ReadFile`/`WriteFile` leaves its
/// `*lpNumberOfBytesRead`/`*lpNumberOfBytesWritten` count.
const IO_STATUS_INFORMATION: u64 = 8;

/// `ThreadBasicInformation` — the only `THREADINFOCLASS` WIE answers.
const THREAD_BASIC_INFORMATION: u64 = 0;
/// `sizeof(THREAD_BASIC_INFORMATION)` (x64): `ExitStatus` @0,
/// `TebBaseAddress` @8, `ClientId` @16, `AffinityMask` @32, `Priority` @40,
/// `BasePriority` @44.
const THREAD_BASIC_INFORMATION_SIZE: usize = 48;
/// `STILL_ACTIVE`, the exit status of a running thread.
const STILL_ACTIVE: u32 = 259;
/// `NORMAL_PRIORITY_CLASS`'s base priority, as `PROCESS_BASIC_INFORMATION`
/// reports it.
const BASE_PRIORITY_NORMAL: u8 = 8;
/// `CURRENT_THREAD_PSEUDO_HANDLE`, `(HANDLE)-2`.
const CURRENT_THREAD_PSEUDO_HANDLE: u64 = u64::MAX - 1;

/// Handles `NtReadFile(HANDLE, HANDLE Event, PIO_APC_ROUTINE, PVOID ApcContext,
/// PIO_STATUS_BLOCK, PVOID Buffer, ULONG Length, PLARGE_INTEGER ByteOffset,
/// PULONG Key)` — forwards to `ReadFile`.
///
/// `ReadFile`'s `*lpNumberOfBytesRead` out-parameter is pointed straight at the
/// `IO_STATUS_BLOCK.Information` field, so the byte count lands where NT puts
/// it, and the status is the Win32 call's success/failure in NT spelling. A
/// `ByteOffset` that names a position would need a `SetFilePointerEx` first,
/// which changes the handle's file pointer as a side effect the caller did not
/// ask for, so it answers `STATUS_NOT_IMPLEMENTED` instead of reading from the
/// wrong place.
pub(super) fn handle_nt_read_file(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    forward_file_io(ctx, FileIo::Read)
}

/// Handles `NtWriteFile(...)` — forwards to `WriteFile`, with the same
/// `ByteOffset` limit as [`handle_nt_read_file`].
pub(super) fn handle_nt_write_file(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    forward_file_io(ctx, FileIo::Write)
}

/// Which kernel32 handler a forwarded file call runs.
#[derive(Clone, Copy)]
enum FileIo {
    Read,
    Write,
}

/// Shared `NtReadFile` / `NtWriteFile` body.
fn forward_file_io(ctx: &mut HandlerContext<'_>, operation: FileIo) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let handle = engine
        .read_rcx()
        .context("failed to read Nt*File FileHandle")?;
    let io_status_va = arg(engine, 4).context("failed to read Nt*File IoStatusBlock")?;
    let buffer = arg(engine, 5).context("failed to read Nt*File Buffer")?;
    let length = arg(engine, 6).context("failed to read Nt*File Length")?;
    let byte_offset_va = arg(engine, 7).context("failed to read Nt*File ByteOffset")?;

    // A null ByteOffset means "the current file position"; any other value asks
    // for a seek — a real offset, or -1 for NT's "at the end" — which
    // ReadFile/WriteFile cannot express without moving the handle's file
    // pointer as a side effect the caller did not ask for. Refused, not guessed.
    if byte_offset_va != 0 {
        fill_io_status(engine, io_status_va, STATUS_NOT_IMPLEMENTED)?;
        return ctx.finish(STATUS_NOT_IMPLEMENTED);
    }
    // The block is where the byte count and status go, so NT requires it.
    if io_status_va == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    if handle == 0 || buffer == 0 {
        fill_io_status(engine, io_status_va, STATUS_INVALID_HANDLE)?;
        return ctx.finish(STATUS_INVALID_HANDLE);
    }
    // Zero Status *and* Information: the forwarded handler writes the byte count
    // into Information and leaves Status at the success it means.
    engine
        .mem_write(io_status_va, &[0_u8; IO_STATUS_BLOCK_SIZE])
        .context("failed to zero IO_STATUS_BLOCK")?;

    engine.write_rcx(handle)?;
    engine.write_rdx(buffer)?;
    engine.write_r8(length)?;
    // `*lpNumberOfBytesRead` → `IoStatusBlock->Information`.
    engine.write_r9(io_status_va.wrapping_add(IO_STATUS_INFORMATION))?;
    // `lpOverlapped`, ReadFile's/WreteFile's fifth argument, is the first stack
    // slot: NULL means synchronous, which is what WIE's file handles are.
    let stack_arg = engine.read_rsp()?.wrapping_add(0x28);
    engine
        .mem_write(stack_arg, &0_u64.to_le_bytes())
        .context("failed to clear the forwarded lpOverlapped")?;

    let result = match operation {
        FileIo::Read => crate::kernel32::handle_read_file(ctx)?,
        FileIo::Write => crate::kernel32::handle_write_file(ctx)?,
    };
    let status = if result.return_value != 0 {
        STATUS_SUCCESS
    } else {
        STATUS_UNSUCCESSFUL
    };
    fill_io_status(&mut *ctx.engine, io_status_va, status)?;
    // The forwarded handler already popped the return address; reuse it.
    Ok(WinApiHandlerResult {
        return_address: result.return_address,
        return_value: status,
    })
}

/// Write `status` into an `IO_STATUS_BLOCK`'s `Status` field, leaving
/// `Information` alone.
fn fill_io_status(
    engine: &mut dyn wie_cpu::CpuEngine,
    io_status_va: u64,
    status: u64,
) -> Result<()> {
    if io_status_va == 0 {
        return Ok(());
    }
    write_guest_u32(
        engine,
        io_status_va,
        u32::try_from(status & u64::from(u32::MAX)).unwrap_or(0),
    )
    .context("failed to write IO_STATUS_BLOCK.Status")
}

/// Handles `NtQueryInformationFile(HANDLE, PIO_STATUS_BLOCK, PVOID
/// FileInformation, ULONG Length, FILE_INFORMATION_CLASS)`.
///
/// No class is answered: every `FILE_*_INFORMATION` layout describes an NT file
/// object, while WIE's model keeps a path plus an open-file record. Filling one
/// with fabricated fields would be silently wrong, so the status says
/// not-implemented and the caller falls back to the Win32 API it also has.
pub(super) fn handle_nt_query_information_file(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _handle = engine.read_rcx()?;
    let io_status_va = engine.read_rdx()?;
    fill_io_status(engine, io_status_va, STATUS_NOT_IMPLEMENTED)?;
    ctx.finish(STATUS_NOT_IMPLEMENTED)
}

/// Handles `NtFsControlFile(HANDLE, HANDLE, PIO_APC_ROUTINE, PVOID,
/// PIO_STATUS_BLOCK, ULONG FsControlCode, ...)`.
///
/// rpcrt4 is the only importer, and its codes are named-pipe transaction and
/// read-mode IOCTLs. WIE has no pipe object, and no `DeviceIoControl` forward
/// would be the same call, so this reports `STATUS_NOT_IMPLEMENTED`.
pub(super) fn handle_nt_fs_control_file(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _handle = engine.read_rcx()?;
    let io_status_va = arg(engine, 4)?;
    fill_io_status(engine, io_status_va, STATUS_NOT_IMPLEMENTED)?;
    ctx.finish(STATUS_NOT_IMPLEMENTED)
}

/// Handles `NtCancelIoFileEx(HANDLE FileHandle, PIO_STATUS_BLOCK
/// IoStatusBlockToCancel, PIO_STATUS_BLOCK IoStatusBlock)` — forwards to
/// `CancelIo`.
///
/// WIE's file handles are synchronous, so `CancelIo`'s "no overlapped I/O is in
/// flight" answer is the complete truth, and a per-request cancellation has
/// nothing more granular to name.
pub(super) fn handle_nt_cancel_io_file_ex(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _request_va = engine.read_rdx()?;
    let io_status_va = engine.read_r8()?;
    let forwarded = crate::kernel32::handle_cancel_io(ctx)?;
    let status = if forwarded.return_value != 0 {
        STATUS_SUCCESS
    } else {
        STATUS_UNSUCCESSFUL
    };
    fill_io_status(&mut *ctx.engine, io_status_va, status)?;
    Ok(WinApiHandlerResult {
        return_address: forwarded.return_address,
        return_value: status,
    })
}

/// Handles `NtQueryInformationThread(HANDLE ThreadHandle, THREADINFOCLASS
/// ThreadInformationClass, PVOID ThreadInformation, ULONG
/// ThreadInformationLength, PULONG ReturnLength)`.
///
/// `ThreadBasicInformation` (class 0) is answered from the calling thread's own
/// state: its TEB (the engine's GS base) is per-thread in WIE, and the handles a
/// guest passes for "this thread" are `(HANDLE)-2` or the thread's own id.
/// Any other class, or a handle naming a thread this cannot describe, is an
/// honest failure.
pub(super) fn handle_nt_query_information_thread(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let handle = engine.read_rcx()?;
    let info_class = engine.read_rdx()?;
    let info_va = engine.read_r8()?;
    let info_len = engine.read_r9()?;
    let return_len_va = arg(engine, 4)?;

    if info_class != THREAD_BASIC_INFORMATION {
        return ctx.finish(STATUS_INVALID_INFO_CLASS);
    }
    let tid = u64::from(ctx.state.kernel.threads.current_tid());
    if handle != CURRENT_THREAD_PSEUDO_HANDLE && handle != tid {
        return ctx.finish(STATUS_INVALID_HANDLE);
    }
    if info_va == 0 || info_len < u64::try_from(THREAD_BASIC_INFORMATION_SIZE).unwrap_or(48) {
        return ctx.finish(STATUS_INFO_LENGTH_MISMATCH);
    }
    let mut buf = [0_u8; THREAD_BASIC_INFORMATION_SIZE];
    buf[0..4].copy_from_slice(&STILL_ACTIVE.to_le_bytes());
    buf[8..16].copy_from_slice(&engine.gs_base().to_le_bytes());
    buf[16..24].copy_from_slice(&FAKE_PROCESS_ID.to_le_bytes());
    buf[24..32].copy_from_slice(&tid.to_le_bytes());
    buf[32..40].copy_from_slice(&1_u64.to_le_bytes()); // AffinityMask
    // Priority stays 0 (NORMAL_PRIORITY_CLASS relative); BasePriority matches
    // what PROCESS_BASIC_INFORMATION reports.
    buf[44] = BASE_PRIORITY_NORMAL;
    engine
        .mem_write(info_va, &buf)
        .context("failed to write THREAD_BASIC_INFORMATION")?;
    if return_len_va != 0 {
        write_guest_u64(
            engine,
            return_len_va,
            u64::try_from(THREAD_BASIC_INFORMATION_SIZE).unwrap_or(48),
        )?;
    }
    ctx.finish(STATUS_SUCCESS)
}

/// Handles `NtQueryObject(HANDLE, OBJECT_INFORMATION_CLASS, PVOID, ULONG,
/// PULONG)`.
///
/// Every answerable class describes a real NT object's name, type or quota
/// counters; WIE's handles are integers into per-subsystem tables with none of
/// that, so this reports `STATUS_NOT_IMPLEMENTED` rather than a zeroed struct a
/// debugger would read as a valid object.
pub(super) fn handle_nt_query_object(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _handle = engine.read_rcx()?;
    let _info_class = engine.read_rdx()?;
    let _info_va = engine.read_r8()?;
    let _info_len = engine.read_r9()?;
    ctx.finish(STATUS_NOT_IMPLEMENTED)
}

/// Handles `RtlVirtualUnwind2` — the unwind step `msvcr110`/`msvcr120` import.
///
/// It returns an exception handler pointer or NULL, so there is no NTSTATUS to
/// report; WIE's existing `RtlVirtualUnwind` answers "no unwind info, no
/// handler" (NULL, with the frame out-parameter zeroed), which is the same
/// contract and the honest answer for frames no module has registered with
/// WIE's table-driven unwinder.
pub(super) fn handle_rtl_virtual_unwind2(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    crate::kernel32::handle_rtl_virtual_unwind(ctx)
}
