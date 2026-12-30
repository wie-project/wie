//! The `Nt*` file / thread / object calls Wine's DLLs import from ntdll, and
//! the one Rtl helper (`RtlVirtualUnwind2`) with no separate contract.
//!
//! `NtReadFile`/`NtWriteFile` forward to `ReadFile`/`WriteFile` and
//! `NtCancelIoFileEx` aborts what `CancelIoEx` does; the query calls answer from WIE's own
//! open-file record and handle tables. Nothing here reports a success it did
//! not perform: an unsupported class or code gets the NTSTATUS a real file
//! system would return, never `STATUS_SUCCESS` with zero bytes behind it.

use anyhow::{Context, Result};

use super::{
    STATUS_INFO_LENGTH_MISMATCH, STATUS_INVALID_HANDLE, STATUS_INVALID_INFO_CLASS,
    STATUS_INVALID_PARAMETER, STATUS_NOT_IMPLEMENTED, STATUS_SUCCESS,
};
use crate::guest_memory::{
    read_u16 as read_guest_u16, read_u64 as read_guest_u64, write_u32 as write_guest_u32,
    write_u64 as write_guest_u64,
};
use crate::kernel32::os_floor::cancel_pending;
use crate::kernel32::{find_open_file, find_open_file_mut, is_open_file_handle};
use crate::win64_args::arg;
use crate::ws2_32::afd::{IOCTL_AFD_POLL, Request, start_poll};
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
    // A ULONG stack slot: the caller leaves its upper half undefined.
    let length = arg(engine, 6).context("failed to read Nt*File Length")? & u64::from(u32::MAX);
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

    let original = (engine.read_rdx()?, engine.read_r8()?, engine.read_r9()?);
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

    // A context of its own keeps the lock throughout: the result is needed here.
    let forwarded = {
        let mut ctx = HandlerContext::new(&mut *ctx.engine, ctx.environment, &mut *ctx.state);
        match operation {
            FileIo::Read => crate::kernel32::handle_read_file(&mut ctx),
            FileIo::Write => crate::kernel32::handle_write_file(&mut ctx),
        }
    };
    let result = match forwarded {
        Ok(result) => result,
        // A blocking pipe parks by unwinding out of the handler, and the thread
        // then runs this call again from the top: give it its arguments back.
        Err(signal) => {
            let engine = &mut *ctx.engine;
            engine.write_rdx(original.0)?;
            engine.write_r8(original.1)?;
            engine.write_r9(original.2)?;
            engine.mem_write(stack_arg, &io_status_va.to_le_bytes())?;
            return Err(signal);
        }
    };
    let status = if result.return_value != 0 {
        STATUS_SUCCESS
    } else {
        crate::kernel32::os_floor::packet_ntstatus(ctx.state.process.last_error)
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

/// `FILE_INFORMATION_CLASS` values [`handle_nt_query_information_file`]
/// answers.
const FILE_BASIC_INFORMATION: u64 = 4;
const FILE_STANDARD_INFORMATION: u64 = 5;
const FILE_INTERNAL_INFORMATION: u64 = 6;
const FILE_ACCESS_INFORMATION: u64 = 8;
const FILE_NAME_INFORMATION: u64 = 9;
const FILE_POSITION_INFORMATION: u64 = 14;
const FILE_MODE_INFORMATION: u64 = 16;
const FILE_ALL_INFORMATION: u64 = 18;
const FILE_NETWORK_OPEN_INFORMATION: u64 = 34;
/// `FILE_PIPE_LOCAL_INFORMATION`, ten `ULONG`s: named-pipe ends only.
const FILE_PIPE_LOCAL_INFORMATION: u64 = 24;
/// Classes only [`handle_nt_set_information_file`] takes.
const FILE_RENAME_INFORMATION: u64 = 10;
const FILE_DISPOSITION_INFORMATION: u64 = 13;
const FILE_ALLOCATION_INFORMATION: u64 = 19;
const FILE_END_OF_FILE_INFORMATION: u64 = 20;
const FILE_DISPOSITION_INFORMATION_EX: u64 = 64;
const FILE_RENAME_INFORMATION_EX: u64 = 65;
const FILE_ATTRIBUTE_TAG_INFORMATION: u64 = 35;

/// `sizeof(FILE_BASIC_INFORMATION)`: four `LARGE_INTEGER` times, then
/// `FileAttributes` @32, padded to 8.
const FILE_BASIC_SIZE: usize = 40;
/// `sizeof(FILE_STANDARD_INFORMATION)`: `AllocationSize` @0, `EndOfFile` @8,
/// `NumberOfLinks` @16, `DeletePending` @20, `Directory` @21, padded to 8.
const FILE_STANDARD_SIZE: usize = 24;
/// `FILE_ALL_INFORMATION` offsets: Basic @0, Standard @40, Internal @64,
/// Ea @72, Access @76, Position @80, Mode @88, Alignment @92, Name @96.
const FILE_ALL_STANDARD: usize = 40;
const FILE_ALL_INTERNAL: usize = 64;
const FILE_ALL_POSITION: usize = 80;
const FILE_ALL_MODE: usize = 88;
const FILE_ALL_NAME: usize = 96;
/// `sizeof(FILE_ALL_INFORMATION)` with its one-`WCHAR` name tail, padded to 8.
const FILE_ALL_MIN_SIZE: usize = 104;
/// `sizeof(FILE_NETWORK_OPEN_INFORMATION)`: four times, `AllocationSize` @32,
/// `EndOfFile` @40, `FileAttributes` @48, padded to 8.
const FILE_NETWORK_OPEN_SIZE: usize = 56;
/// `FILE_SYNCHRONOUS_IO_NONALERT`: every WIE file handle is synchronous.
const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x20;
/// `FILE_ALL_ACCESS`: what the file handles WIE hands out grant.
const FILE_ALL_ACCESS: u32 = 0x001F_01FF;
/// `FILE_GENERIC_READ`, which includes `FILE_READ_DATA`.
const FILE_GENERIC_READ: u32 = 0x0012_0089;
/// `FILE_GENERIC_WRITE`, which includes `FILE_WRITE_DATA`.
const FILE_GENERIC_WRITE: u32 = 0x0012_0116;
/// The cluster size `AllocationSize` rounds up to.
const CLUSTER_SIZE: u64 = 4096;
/// `STATUS_BUFFER_OVERFLOW`: a warning, not an error — the fixed part was
/// written and the variable-length name was truncated to fit.
const STATUS_BUFFER_OVERFLOW: u64 = 0x8000_0005;
/// `STATUS_INVALID_DEVICE_REQUEST`: the file system does not handle this
/// control code.
const STATUS_INVALID_DEVICE_REQUEST: u64 = 0xC000_0010;
/// `STATUS_NOT_A_REPARSE_POINT`: what `FSCTL_GET_REPARSE_POINT` answers for an
/// ordinary file.
const STATUS_NOT_A_REPARSE_POINT: u64 = 0xC000_0275;
/// `FSCTL_GET_REPARSE_POINT`.
const FSCTL_GET_REPARSE_POINT: u64 = 0x0009_00A8;

/// What `NtQueryInformationFile` reports about an open file, gathered once so
/// every class reads the same values. Times and attributes match
/// `GetFileInformationByHandle`, so the Win32 and NT views of a handle agree.
struct FileFacts {
    size: u64,
    cursor: u64,
    /// `FILE_ATTRIBUTE_*`: a directory handle must `stat` as a directory.
    attributes: u32,
    times: crate::vfs::FileTimes,
    /// Names the file on its volume (`IndexNumber`).
    file_id: u64,
    /// The path without its drive, as `FileNameInformation` spells it.
    name_utf16: Vec<u8>,
}

impl FileFacts {
    fn allocation_size(&self) -> u64 {
        self.size
            .div_ceil(CLUSTER_SIZE)
            .saturating_mul(CLUSTER_SIZE)
    }

    /// `FILE_BASIC_INFORMATION` into `out[0..40]`.
    fn write_basic(&self, dest: &mut [u8]) {
        put_bytes(dest, 0, &time_fields(self.times));
        put_bytes(dest, 32, &self.attributes.to_le_bytes());
    }

    /// `FILE_STANDARD_INFORMATION` into `out[0..24]`.
    fn write_standard(&self, dest: &mut [u8]) {
        put_bytes(dest, 0, &self.allocation_size().to_le_bytes());
        put_bytes(dest, 8, &self.size.to_le_bytes());
        put_bytes(dest, 16, &1_u32.to_le_bytes()); // NumberOfLinks
        let directory = self.attributes & crate::vfs::FILE_ATTRIBUTE_DIRECTORY != 0;
        put_bytes(dest, 21, &[u8::from(directory)]);
    }

    /// `FILE_NAME_INFORMATION` into `out`: the byte length at @0, then as many
    /// name bytes as fit. Returns the bytes used and whether the name fit.
    fn write_name(&self, dest: &mut [u8]) -> (usize, bool) {
        let full = u32::try_from(self.name_utf16.len()).unwrap_or(u32::MAX);
        put_bytes(dest, 0, &full.to_le_bytes());
        let room = dest.len().saturating_sub(4);
        let copied = room.min(self.name_utf16.len()) & !1;
        put_bytes(dest, 4, self.name_utf16.get(..copied).unwrap_or_default());
        (4 + copied, copied == self.name_utf16.len())
    }
}

/// Creation, access, write and change time, as every NT file struct orders
/// them. WIE keeps no separate change time, so the write time stands in.
fn time_fields(times: crate::vfs::FileTimes) -> [u8; 32] {
    let mut out = [0_u8; 32];
    let fields = [times.creation, times.access, times.write, times.write];
    for (slot, time) in out.as_chunks_mut::<8>().0.iter_mut().zip(fields) {
        *slot = time.to_le_bytes();
    }
    out
}

/// Copy `bytes` into `out` at `offset`, ignoring what does not fit; every
/// caller sizes `out` first, so nothing is dropped in practice.
fn put_bytes(dest: &mut [u8], offset: usize, bytes: &[u8]) {
    if let Some(slot) = dest.get_mut(offset..offset.saturating_add(bytes.len())) {
        slot.copy_from_slice(bytes);
    }
}

/// `C:\dir\file` → `\dir\file`: NT file names are relative to the volume,
/// without the drive.
fn volume_relative(path: &str) -> &str {
    if path.as_bytes().get(1) == Some(&b':') {
        path.get(2..).unwrap_or_default()
    } else {
        path
    }
}

/// UTF-16LE bytes of `text`, the encoding every NT string field uses.
fn utf16_bytes(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

/// Handles `NtQueryInformationFile(HANDLE, PIO_STATUS_BLOCK, PVOID
/// FileInformation, ULONG Length, FILE_INFORMATION_CLASS)`.
///
/// Answers the classes the CRTs and the Win32 layer ask for — basic, standard,
/// internal, name, position, mode, all, network-open and attribute-tag — from
/// the open-file record, with the same times and attributes
/// `GetFileInformationByHandle` reports. Other classes are
/// `STATUS_INVALID_INFO_CLASS`, like a file system that does not support them.
pub(super) fn handle_nt_query_information_file(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let handle = engine.read_rcx()?;
    let io_status_va = engine.read_rdx()?;
    let info_va = engine.read_r8()?;
    let info_len = usize::try_from(engine.read_r9()? & u64::from(u32::MAX)).unwrap_or(0);
    let info_class = arg(engine, 4)? & u64::from(u32::MAX);

    let (status, written) =
        query_information_file(engine, ctx.state, handle, info_va, info_len, info_class)?;
    if written > 0 && io_status_va != 0 {
        write_guest_u64(
            engine,
            io_status_va.wrapping_add(IO_STATUS_INFORMATION),
            u64::try_from(written).unwrap_or(0),
        )?;
    }
    fill_io_status(engine, io_status_va, status)?;
    ctx.finish(status)
}

/// Granted access and `FILE_MODE_INFORMATION` of a pipe handle, `None` when
/// `handle` is no pipe end.
fn pipe_access_and_mode(state: &mut crate::WinApiState, handle: u64) -> Option<(u32, u32)> {
    if let Some(end) = state.kernel.sync.pipe_end(handle) {
        let access = match end.direction {
            crate::ipc::PipeDirection::Read => FILE_GENERIC_READ,
            crate::ipc::PipeDirection::Write => FILE_GENERIC_WRITE,
        };
        return Some((access, FILE_SYNCHRONOUS_IO_NONALERT));
    }
    let overlapped = crate::kernel32::os_floor::pipe_is_overlapped(state, handle)?;
    let mode = if overlapped {
        0
    } else {
        FILE_SYNCHRONOUS_IO_NONALERT
    };
    Some((FILE_GENERIC_READ | FILE_GENERIC_WRITE, mode))
}

/// The body of `NtQueryInformationFile`, shared with `GetFileInformationByHandleEx`
/// (whose basic, standard, name and attribute-tag classes have the NT layouts):
/// fill `info_va` with class `info_class` for `handle`, and answer the NTSTATUS
/// with the bytes written.
pub(crate) fn query_information_file(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut crate::WinApiState,
    handle: u64,
    info_va: u64,
    info_len: usize,
    info_class: u64,
) -> Result<(u64, usize)> {
    if let Some((access, mode)) = pipe_access_and_mode(state, handle) {
        if info_class == FILE_PIPE_LOCAL_INFORMATION
            && let Some(fields) = crate::kernel32::os_floor::pipe_local_info(state, handle)
        {
            let bytes: Vec<u8> = fields
                .iter()
                .flat_map(|field| field.to_le_bytes())
                .collect();
            if info_va == 0 || info_len < bytes.len() {
                return Ok((STATUS_INFO_LENGTH_MISMATCH, 0));
            }
            engine.mem_write(info_va, &bytes)?;
            return Ok((STATUS_SUCCESS, bytes.len()));
        }
        // What libuv asks a stdio pipe: which directions it has, and whether it
        // can go on a completion port.
        let value = match info_class {
            FILE_ACCESS_INFORMATION => access,
            FILE_MODE_INFORMATION => mode,
            _ => return Ok((STATUS_INVALID_INFO_CLASS, 0)),
        };
        if info_va == 0 || info_len < 4 {
            return Ok((STATUS_INFO_LENGTH_MISMATCH, 0));
        }
        write_guest_u32(engine, info_va, value)?;
        return Ok((STATUS_SUCCESS, 4));
    }
    let Some(open_file) = find_open_file(state, handle) else {
        return Ok((STATUS_INVALID_HANDLE, 0));
    };
    let facts = FileFacts {
        size: open_file.size(),
        cursor: open_file.cursor,
        attributes: open_file.attributes(),
        times: open_file.times(),
        file_id: open_file.file_id(),
        name_utf16: utf16_bytes(volume_relative(&open_file.path)),
    };

    let fixed_size = match info_class {
        FILE_BASIC_INFORMATION => FILE_BASIC_SIZE,
        FILE_STANDARD_INFORMATION => FILE_STANDARD_SIZE,
        FILE_INTERNAL_INFORMATION | FILE_POSITION_INFORMATION | FILE_ATTRIBUTE_TAG_INFORMATION => 8,
        FILE_ACCESS_INFORMATION | FILE_MODE_INFORMATION => 4,
        FILE_NAME_INFORMATION => 4,
        FILE_ALL_INFORMATION => FILE_ALL_MIN_SIZE,
        FILE_NETWORK_OPEN_INFORMATION => FILE_NETWORK_OPEN_SIZE,
        _ => return Ok((STATUS_INVALID_INFO_CLASS, 0)),
    };
    if info_va == 0 || info_len < fixed_size {
        return Ok((STATUS_INFO_LENGTH_MISMATCH, 0));
    }

    // The name classes fill up to the caller's length; the rest are fixed.
    let name_len = facts.name_utf16.len();
    let out_len = match info_class {
        FILE_NAME_INFORMATION => info_len.min(4 + name_len).max(fixed_size),
        FILE_ALL_INFORMATION => info_len.min(FILE_ALL_NAME + 4 + name_len).max(fixed_size),
        _ => fixed_size,
    };
    let mut dest = vec![0_u8; out_len];
    let mut status = STATUS_SUCCESS;
    let written = match info_class {
        FILE_BASIC_INFORMATION => {
            facts.write_basic(&mut dest);
            FILE_BASIC_SIZE
        }
        FILE_STANDARD_INFORMATION => {
            facts.write_standard(&mut dest);
            FILE_STANDARD_SIZE
        }
        FILE_INTERNAL_INFORMATION => {
            put_bytes(&mut dest, 0, &facts.file_id.to_le_bytes());
            8
        }
        FILE_POSITION_INFORMATION => {
            put_bytes(&mut dest, 0, &facts.cursor.to_le_bytes());
            8
        }
        FILE_ACCESS_INFORMATION => {
            let granted = find_open_file(state, handle)
                .map_or(FILE_ALL_ACCESS, |open_file| open_file.granted_access);
            put_bytes(&mut dest, 0, &granted.to_le_bytes());
            4
        }
        FILE_MODE_INFORMATION => {
            put_bytes(&mut dest, 0, &FILE_SYNCHRONOUS_IO_NONALERT.to_le_bytes());
            4
        }
        // FileAttributes, then ReparseTag 0: no WIE file is a reparse point.
        FILE_ATTRIBUTE_TAG_INFORMATION => {
            put_bytes(&mut dest, 0, &facts.attributes.to_le_bytes());
            8
        }
        FILE_NETWORK_OPEN_INFORMATION => {
            put_bytes(&mut dest, 0, &time_fields(facts.times));
            put_bytes(&mut dest, 32, &facts.allocation_size().to_le_bytes());
            put_bytes(&mut dest, 40, &facts.size.to_le_bytes());
            put_bytes(&mut dest, 48, &facts.attributes.to_le_bytes());
            FILE_NETWORK_OPEN_SIZE
        }
        FILE_NAME_INFORMATION => {
            let (used, complete) = facts.write_name(&mut dest);
            if !complete {
                status = STATUS_BUFFER_OVERFLOW;
            }
            used
        }
        FILE_ALL_INFORMATION => {
            facts.write_basic(&mut dest);
            if let Some(tail) = dest.get_mut(FILE_ALL_STANDARD..) {
                facts.write_standard(tail);
            }
            put_bytes(&mut dest, FILE_ALL_INTERNAL, &facts.file_id.to_le_bytes());
            // EaSize @72 and AccessFlags @76 stay 0: WIE keeps neither.
            put_bytes(&mut dest, FILE_ALL_POSITION, &facts.cursor.to_le_bytes());
            put_bytes(
                &mut dest,
                FILE_ALL_MODE,
                &FILE_SYNCHRONOUS_IO_NONALERT.to_le_bytes(),
            );
            // AlignmentRequirement @92 stays FILE_BYTE_ALIGNMENT (0).
            let (used, complete) = dest
                .get_mut(FILE_ALL_NAME..)
                .map_or((0, false), |tail| facts.write_name(tail));
            if !complete {
                status = STATUS_BUFFER_OVERFLOW;
            }
            FILE_ALL_NAME + used
        }
        _ => 0,
    };
    let written = written.min(dest.len());
    engine
        .mem_write(info_va, dest.get(..written).unwrap_or_default())
        .context("failed to write NtQueryInformationFile output")?;
    Ok((status, written))
}

/// Handles `NtFsControlFile(HANDLE, HANDLE Event, PIO_APC_ROUTINE, PVOID,
/// PIO_STATUS_BLOCK, ULONG FsControlCode, PVOID InputBuffer, ULONG
/// InputBufferLength, PVOID OutputBuffer, ULONG OutputBufferLength)`.
///
/// Answers the way a disk file system does for the handles WIE has, all of
/// which are ordinary files: `FSCTL_GET_REPARSE_POINT` is
/// `STATUS_NOT_A_REPARSE_POINT`, and every other code — including rpcrt4's
/// named-pipe transceive / wait codes, which a disk file does not accept — is
/// `STATUS_INVALID_DEVICE_REQUEST`.
pub(super) fn handle_nt_fs_control_file(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let handle = engine.read_rcx()?;
    let io_status_va = arg(engine, 4)?;
    let control_code = arg(engine, 5)? & u64::from(u32::MAX);
    let status = if !is_open_file_handle(ctx.state, handle) {
        STATUS_INVALID_HANDLE
    } else if control_code == FSCTL_GET_REPARSE_POINT {
        STATUS_NOT_A_REPARSE_POINT
    } else {
        STATUS_INVALID_DEVICE_REQUEST
    };
    if io_status_va != 0 {
        write_guest_u64(engine, io_status_va.wrapping_add(IO_STATUS_INFORMATION), 0)?;
    }
    fill_io_status(engine, io_status_va, status)?;
    ctx.finish(status)
}

/// Handles `NtDeviceIoControlFile(HANDLE FileHandle, HANDLE Event,
/// PIO_APC_ROUTINE ApcRoutine, PVOID ApcContext, PIO_STATUS_BLOCK,
/// ULONG IoControlCode, PVOID InputBuffer, ULONG InputBufferLength,
/// PVOID OutputBuffer, ULONG OutputBufferLength)`.
///
/// The one device is `\Device\Afd` with its readiness poll. Otherwise this is the
/// `DeviceIoControl` sibling of [`handle_nt_fs_control_file`]: a valid file handle answers
/// `STATUS_INVALID_DEVICE_REQUEST` — the status a real file system returns for
/// a code it does not implement — and an unknown handle
/// `STATUS_INVALID_HANDLE`. Both are honest "no such request", never a success
/// with zero bytes behind it.
///
/// Presence matters as much as behaviour: libuv (Electron's file system) resolves
/// this export once at startup and treats a NULL as fatal, so a missing
/// `NtDeviceIoControlFile` kills the guest before its first file call.
pub(super) fn handle_nt_device_io_control_file(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let handle = engine.read_rcx()?;
    let io_status_va = arg(engine, 4)?;
    let control_code = arg(engine, 5)? & u64::from(u32::MAX);
    if control_code == IOCTL_AFD_POLL && is_open_file_handle(ctx.state, handle) {
        let request = Request {
            device: handle,
            io_status: io_status_va,
            context: arg(engine, 3)?,
            input: arg(engine, 6)?,
            output: arg(engine, 8)?,
        };
        let mut length = |index| arg(engine, index).map(|value| value & u64::from(u32::MAX));
        let lengths = (length(7)?, length(9)?);
        let status = start_poll(engine, ctx.state, request, lengths)?;
        return ctx.finish(status);
    }
    let status = if is_open_file_handle(ctx.state, handle) {
        STATUS_INVALID_DEVICE_REQUEST
    } else {
        STATUS_INVALID_HANDLE
    };
    if io_status_va != 0 {
        write_guest_u64(engine, io_status_va.wrapping_add(IO_STATUS_INFORMATION), 0)?;
    }
    fill_io_status(engine, io_status_va, status)?;
    ctx.finish(status)
}

/// `FILE_FS_*` classes WIE answers for a volume.
const FILE_FS_VOLUME_INFORMATION: u64 = 1;
const FILE_FS_DEVICE_INFORMATION: u64 = 4;
/// `FILE_DEVICE_DISK` — guest `C:` is a host directory on a disk.
const FILE_DEVICE_DISK: u32 = 7;
/// `FILE_DEVICE_IS_MOUNTED` — the one characteristic WIE can honestly claim.
const FILE_DEVICE_IS_MOUNTED: u32 = 0x1;
/// `sizeof(FILE_FS_DEVICE_INFORMATION)`: `DeviceType` @0, `Characteristics` @4.
const FILE_FS_DEVICE_SIZE: usize = 8;
/// `sizeof(FILE_FS_VOLUME_INFORMATION)` with its one-`WCHAR` label tail:
/// `VolumeCreationTime` @0, `VolumeSerialNumber` @8, `VolumeLabelLength` @12,
/// `SupportsObjects` @16, padding, `VolumeLabel` @18, padded to 24.
const FILE_FS_VOLUME_SIZE: usize = 24;
/// The guest volume label WIE reports.
const VOLUME_LABEL: &[u16] = &[b'W' as u16, b'I' as u16, b'E' as u16];

/// Handles `NtQueryVolumeInformationFile(HANDLE FileHandle, PIO_STATUS_BLOCK,
/// PVOID FsInformation, ULONG Length, FS_INFORMATION_CLASS)`.
///
/// WIE answers the two classes it can state without inventing numbers: the
/// device type (a mounted disk) and the volume identity (a fixed label, the
/// fixed file clock as creation time). `FileFsSizeInformation` is deliberately
/// *not* answered — WIE has no host free-space source, and a fabricated capacity
/// would be worse than the `STATUS_INVALID_INFO_CLASS` a caller can report.
///
/// Present for the same reason as [`handle_nt_set_information_file`]: libuv
/// resolves this export once at startup and aborts the process when it is
/// missing.
pub(super) fn handle_nt_query_volume_information_file(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let handle = engine.read_rcx()?;
    let io_status_va = engine.read_rdx()?;
    let info_va = engine.read_r8()?;
    let info_len = usize::try_from(engine.read_r9()? & u64::from(u32::MAX)).unwrap_or(0);
    let info_class = arg(engine, 4)? & u64::from(u32::MAX);

    if !is_open_file_handle(ctx.state, handle) {
        fill_io_status(engine, io_status_va, STATUS_INVALID_HANDLE)?;
        return ctx.finish(STATUS_INVALID_HANDLE);
    }
    let fixed_size = match info_class {
        FILE_FS_DEVICE_INFORMATION => FILE_FS_DEVICE_SIZE,
        FILE_FS_VOLUME_INFORMATION => FILE_FS_VOLUME_SIZE,
        _ => {
            fill_io_status(engine, io_status_va, STATUS_INVALID_INFO_CLASS)?;
            return ctx.finish(STATUS_INVALID_INFO_CLASS);
        }
    };
    if info_va == 0 || info_len < fixed_size {
        fill_io_status(engine, io_status_va, STATUS_INFO_LENGTH_MISMATCH)?;
        return ctx.finish(STATUS_INFO_LENGTH_MISMATCH);
    }

    let mut out = vec![0_u8; fixed_size];
    match info_class {
        FILE_FS_DEVICE_INFORMATION => {
            put_bytes(&mut out, 0, &FILE_DEVICE_DISK.to_le_bytes());
            put_bytes(&mut out, 4, &FILE_DEVICE_IS_MOUNTED.to_le_bytes());
        }
        _ => {
            put_bytes(
                &mut out,
                0,
                &crate::kernel32::FIXED_SYSTEM_FILETIME.to_le_bytes(),
            );
            // A stable serial: the guest shares one C: volume per bottle, so a
            // constant is the truth rather than a random stand-in.
            put_bytes(&mut out, 8, &0x5749_4531_u32.to_le_bytes());
            let label_bytes = u32::try_from(VOLUME_LABEL.len() * 2).unwrap_or(0);
            put_bytes(&mut out, 12, &label_bytes.to_le_bytes());
            for (i, unit) in VOLUME_LABEL.iter().enumerate() {
                put_bytes(&mut out, 18 + i * 2, &unit.to_le_bytes());
            }
        }
    }
    engine.mem_write(info_va, &out)?;
    write_guest_u64(
        engine,
        io_status_va.wrapping_add(IO_STATUS_INFORMATION),
        u64::try_from(fixed_size).unwrap_or(0),
    )?;
    fill_io_status(engine, io_status_va, STATUS_SUCCESS)?;
    ctx.finish(STATUS_SUCCESS)
}

/// `FILE_INFORMATION_CLASS` values [`handle_nt_query_directory_file`] answers.
const FILE_DIRECTORY_INFORMATION: u64 = 1;
const FILE_FULL_DIRECTORY_INFORMATION: u64 = 2;
const FILE_BOTH_DIRECTORY_INFORMATION: u64 = 3;
const FILE_NAMES_INFORMATION: u64 = 12;
const FILE_ID_BOTH_DIRECTORY_INFORMATION: u64 = 37;
const FILE_ID_FULL_DIRECTORY_INFORMATION: u64 = 38;

/// Offset of `FileName` — and so the fixed header size — for each class above.
///
/// Every field offset is the WDK's x64 layout. The four `LARGE_INTEGER` times
/// are @8..@40, `EndOfFile` @40, `AllocationSize` @48, `FileAttributes` @56 and
/// `FileNameLength` @60 in all of them; the classes differ only in the tail
/// between @64 and the name:
///
/// ```text
/// 1  FileDirectoryInformation        name @64
/// 2  FileFullDirectoryInformation    EaSize @64,                        name @68
/// 3  FileBothDirectoryInformation    EaSize @64, ShortNameLength @68,
///                                    ShortName [WCHAR; 12] @70..@94,     name @94
/// 12 FileNamesInformation            name @12 (NextEntryOffset @0,
///                                    FileIndex @4, FileNameLength @8)
/// 37 FileIdBothDirectoryInformation  class 3's tail, pad @94..@96,
///                                    FileId @96,                        name @104
/// 38 FileIdFullDirectoryInformation  EaSize @64, pad @68..@72,
///                                    FileId @72,                        name @80
/// ```
const fn directory_entry_header(info_class: u64) -> Option<usize> {
    match info_class {
        FILE_DIRECTORY_INFORMATION => Some(64),
        FILE_FULL_DIRECTORY_INFORMATION => Some(68),
        FILE_BOTH_DIRECTORY_INFORMATION => Some(94),
        FILE_NAMES_INFORMATION => Some(12),
        FILE_ID_BOTH_DIRECTORY_INFORMATION => Some(104),
        FILE_ID_FULL_DIRECTORY_INFORMATION => Some(80),
        _ => None,
    }
}

/// `STATUS_NO_MORE_FILES` — the warning that ends an enumeration.
const STATUS_NO_MORE_FILES: u64 = 0x8000_0006;
/// `STATUS_NOT_A_DIRECTORY` — a file handle asked to enumerate.
const STATUS_NOT_A_DIRECTORY: u64 = 0xC000_0103;
/// `STATUS_NO_SUCH_FILE` — a mask that matched nothing at all.
const STATUS_NO_SUCH_FILE: u64 = 0xC000_000F;

/// Handles `NtQueryDirectoryFile(HANDLE FileHandle, HANDLE Event,
/// PIO_APC_ROUTINE ApcRoutine, PVOID ApcContext, PIO_STATUS_BLOCK,
/// PVOID FileInformation, ULONG Length, FILE_INFORMATION_CLASS
/// FileInformationClass, BOOLEAN ReturnSingleEntry, PUNICODE_STRING FileName,
/// BOOLEAN RestartScan)`.
///
/// NT's directory walk is a cursor API: the first call matches `FileName` (or
/// `*`) against the handle's directory and writes as many entries as fit, and
/// each later call continues where the last one stopped, answering
/// `STATUS_NO_MORE_FILES` once the cursor reaches the end. The matches and the
/// cursor live in [`crate::OpenGuestFile::scan`], so the
/// walk survives between calls and dies with `CloseHandle`; `RestartScan`
/// re-matches from the start.
///
/// The layouts libuv (`uv_fs_scandir`, so every `fs.readdirSync`) and the CRTs
/// ask for are written field for field; an entry the buffer cannot hold
/// stops the walk without consuming it, and a buffer too small for even the
/// first one is `STATUS_BUFFER_OVERFLOW` — the same warnings a disk file system
/// returns, never a success with entries the guest did not receive.
pub(super) fn handle_nt_query_directory_file(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let handle = engine.read_rcx()?;
    // `Event` (RDX) is signalled on completion; `ApcRoutine`/`ApcContext`
    // (R8/R9) name an APC WIE never has to queue, because its file handles are
    // synchronous and the call has already finished by the time it returns.
    let event = engine.read_rdx()?;
    let _apc_routine = engine.read_r8()?;
    let _apc_context = engine.read_r9()?;
    let io_status_va = arg(engine, 4)?;
    let info_va = arg(engine, 5)?;
    let info_len = usize::try_from(arg(engine, 6)? & u64::from(u32::MAX)).unwrap_or(0);
    let info_class = arg(engine, 7)? & u64::from(u32::MAX);
    let return_single = arg(engine, 8)? & 0xFF != 0;
    let file_name_va = arg(engine, 9)?;
    let restart_scan = arg(engine, 10)? & 0xFF != 0;

    // The block carries the byte count and status, and the buffer is where the
    // entries go: NT requires both.
    if io_status_va == 0 || info_va == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    if event != 0 {
        // Best-effort: an unknown or non-event handle is the caller's business,
        // and WIE's synchronous handles have nothing else to wait for.
        let _signalled = ctx.state.kernel.sync.signal_event(event);
    }

    let Some(open_file) = find_open_file(ctx.state, handle) else {
        write_io_information(engine, io_status_va, 0)?;
        fill_io_status(engine, io_status_va, STATUS_INVALID_HANDLE)?;
        return ctx.finish(STATUS_INVALID_HANDLE);
    };
    if !open_file.is_directory() {
        // Opened without `FILE_FLAG_BACKUP_SEMANTICS`: a real file system has
        // no directory behind the handle to enumerate.
        write_io_information(engine, io_status_va, 0)?;
        fill_io_status(engine, io_status_va, STATUS_NOT_A_DIRECTORY)?;
        return ctx.finish(STATUS_NOT_A_DIRECTORY);
    }
    let dir = open_file.path.clone();
    let Some(header) = directory_entry_header(info_class) else {
        write_io_information(engine, io_status_va, 0)?;
        fill_io_status(engine, io_status_va, STATUS_INVALID_INFO_CLASS)?;
        return ctx.finish(STATUS_INVALID_INFO_CLASS);
    };
    let answer = DirectoryAnswer {
        handle,
        io_status_va,
        info_va,
        info_len,
        info_class,
        header,
        return_single,
    };

    // `FileName` is a mask relative to the directory, not a path; absent (or
    // empty) means "everything".
    let mask = read_directory_mask(engine, file_name_va)?;
    if !restart_scan && open_file.scan.is_some() {
        return answer.write(ctx);
    }
    let paths = crate::vfs::ResolveCtx::of(ctx.state);
    ctx.unlocked(
        move |_| (crate::vfs::list_dir_filtered(&paths, &dir, &mask), mask),
        move |ctx, (entries, mask)| {
            if entries.is_empty() {
                // Nothing to enumerate: a mask that matched nothing is
                // `STATUS_NO_SUCH_FILE`, an empty directory is the end of the walk.
                if let Some(directory) = ctx.state.kernel.sync.file_mut(handle) {
                    directory.scan = None;
                }
                return answer.end(
                    ctx,
                    if matches!(mask.as_str(), "*" | "*.*") {
                        STATUS_NO_MORE_FILES
                    } else {
                        STATUS_NO_SUCH_FILE
                    },
                );
            }
            // The handle can have been closed while the host listed.
            let Some(directory) = ctx.state.kernel.sync.file_mut(handle) else {
                return answer.end(ctx, STATUS_INVALID_HANDLE);
            };
            directory.scan = Some(crate::state::DirScan { entries, cursor: 0 });
            answer.write(ctx)
        },
    )
}

/// Where one `NtQueryDirectoryFile` call wants its entries.
#[derive(Clone, Copy)]
struct DirectoryAnswer {
    handle: u64,
    io_status_va: u64,
    info_va: u64,
    info_len: usize,
    info_class: u64,
    header: usize,
    return_single: bool,
}

impl DirectoryAnswer {
    /// Answer with the entries at the scan's cursor.
    fn write(self, ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
        let Some(out) = write_directory_entries(
            ctx.state,
            self.handle,
            self.info_class,
            self.header,
            self.info_len,
            self.return_single,
        ) else {
            return self.end(ctx, STATUS_NO_MORE_FILES);
        };
        if out.is_empty() {
            // The cursor did not move: the next entry does not fit, so the caller
            // gets the same one again once it grows the buffer.
            return self.end(ctx, STATUS_BUFFER_OVERFLOW);
        }
        ctx.engine
            .mem_write(self.info_va, &out)
            .context("failed to write NtQueryDirectoryFile output")?;
        write_io_information(ctx.engine, self.io_status_va, out.len())?;
        fill_io_status(ctx.engine, self.io_status_va, STATUS_SUCCESS)?;
        ctx.finish(STATUS_SUCCESS)
    }

    /// Answer `status` and no entry.
    fn end(self, ctx: &mut HandlerContext<'_>, status: u64) -> Result<WinApiHandlerResult> {
        write_io_information(ctx.engine, self.io_status_va, 0)?;
        fill_io_status(ctx.engine, self.io_status_va, status)?;
        ctx.finish(status)
    }
}

/// Read `NtQueryDirectoryFile`'s optional `FileName` mask.
///
/// A `PUNICODE_STRING` (Length @0, MaximumLength @2, Buffer @8) holding a bare
/// wildcard such as `*.dll`, relative to the handle's directory. Absent, empty
/// or NUL-only all mean "*".
fn read_directory_mask(engine: &mut dyn wie_cpu::CpuEngine, string_va: u64) -> Result<String> {
    if string_va == 0 {
        return Ok("*".to_owned());
    }
    let length =
        usize::from(read_guest_u16(engine, string_va).context("failed to read FileName Length")?);
    let buffer_va = read_guest_u64(engine, string_va.wrapping_add(8))
        .context("failed to read FileName Buffer")?;
    if length == 0 || buffer_va == 0 {
        return Ok("*".to_owned());
    }
    // `Length` is a byte count; the reader counts UTF-16 units.
    let units = length / 2;
    let mask = crate::guest_string::read_utf16_lossy(engine, buffer_va, units)
        .context("failed to read the FileName mask")?;
    Ok(if mask.is_empty() {
        "*".to_owned()
    } else {
        mask
    })
}

/// Serialize the next entries of the handle's scan into `class`'s layout.
///
/// `None` means the cursor is already at the end of the walk, which the caller
/// reports as `STATUS_NO_MORE_FILES`; an empty `Some` means not even the first
/// remaining entry fits in `budget` bytes, which is `STATUS_BUFFER_OVERFLOW`.
/// Either way the cursor does not move, so the caller's next call with a larger
/// buffer gets the same entry again.
fn write_directory_entries(
    state: &mut crate::WinApiState,
    handle: u64,
    info_class: u64,
    header: usize,
    budget: usize,
    single: bool,
) -> Option<Vec<u8>> {
    let scan = state.kernel.sync.file_mut(handle)?.scan.as_mut()?;
    if scan.cursor >= scan.entries.len() {
        return None;
    }
    let mut out: Vec<u8> = Vec::new();
    let mut last = 0usize;
    while let Some(entry) = scan.entries.get(scan.cursor).cloned() {
        let name = utf16_bytes(&entry.name);
        let record_len = align8(header.saturating_add(name.len()));
        if out.len().saturating_add(record_len) > budget {
            break;
        }
        let file_index = u32::try_from(scan.cursor).unwrap_or(u32::MAX);
        let mut record = vec![0_u8; record_len];
        write_directory_entry(info_class, header, &name, &entry, file_index, &mut record);
        last = out.len();
        out.extend_from_slice(&record);
        scan.cursor = scan.cursor.saturating_add(1);
        if single {
            break;
        }
    }
    if out.is_empty() {
        return Some(out);
    }
    // The entry written last has no successor yet: its `NextEntryOffset` is the
    // zero every chained-layout consumer stops on.
    put_bytes(&mut out, last, &0_u32.to_le_bytes());
    Some(out)
}

/// Write one `FILE_*_DIRECTORY_INFORMATION` record into `record`.
///
/// `record.len()` is the entry's 8-byte-aligned size and goes out as
/// `NextEntryOffset`, which the caller zeroes on the record that ends the
/// buffer. `name` is the UTF-16LE `FileName` and `header` its offset in
/// `info_class`'s fixed part.
fn write_directory_entry(
    info_class: u64,
    header: usize,
    name: &[u8],
    entry: &crate::vfs::DirEntry,
    file_index: u32,
    record: &mut [u8],
) {
    let next_offset = u32::try_from(record.len()).unwrap_or(0);
    let name_length = u32::try_from(name.len()).unwrap_or(0);
    put_bytes(record, 0, &next_offset.to_le_bytes());
    put_bytes(record, 4, &file_index.to_le_bytes());
    if info_class == FILE_NAMES_INFORMATION {
        put_bytes(record, 8, &name_length.to_le_bytes());
    } else {
        put_bytes(record, 8, &time_fields(entry.times));
        put_bytes(record, 40, &entry.size.to_le_bytes());
        let allocation = entry
            .size
            .div_ceil(CLUSTER_SIZE)
            .saturating_mul(CLUSTER_SIZE);
        put_bytes(record, 48, &allocation.to_le_bytes());
        put_bytes(record, 56, &entry.attributes.to_le_bytes());
        put_bytes(record, 60, &name_length.to_le_bytes());
        // The tail between the attributes and the name stays 0 except for the
        // file id: `EaSize` @64 (no extended attributes), the @68 reserved word
        // of `FileIdFullDirectoryInformation` and the @94..@96 padding of
        // `FileIdBothDirectoryInformation`. `ShortNameLength` @68 with its
        // `ShortName` @70 is 0 too — WIE has no 8.3 names, and every consumer
        // reads length 0 as "none".
        let file_id = u64::from(file_index).saturating_add(1);
        match info_class {
            FILE_ID_BOTH_DIRECTORY_INFORMATION => put_bytes(record, 96, &file_id.to_le_bytes()),
            FILE_ID_FULL_DIRECTORY_INFORMATION => put_bytes(record, 72, &file_id.to_le_bytes()),
            _ => {}
        }
    }
    put_bytes(record, header, name);
}

/// Round `len` up to the 8-byte boundary each chained entry begins on.
fn align8(len: usize) -> usize {
    len.saturating_add(7) & !7
}

/// Write `information` into an `IO_STATUS_BLOCK`'s `Information` field.
fn write_io_information(
    engine: &mut dyn wie_cpu::CpuEngine,
    io_status_va: u64,
    information: usize,
) -> Result<()> {
    write_guest_u64(
        engine,
        io_status_va.wrapping_add(IO_STATUS_INFORMATION),
        u64::try_from(information).unwrap_or(0),
    )
    .context("failed to write IO_STATUS_BLOCK.Information")
}

/// Handles `NtSetInformationFile(HANDLE FileHandle, PIO_STATUS_BLOCK,
/// PVOID FileInformation, ULONG Length, FILE_INFORMATION_CLASS)`.
///
/// The classes that also have a `SetFileInformationByHandle` spelling run the
/// same code; libuv deletes, truncates and stamps files only through here. The
/// file position is the one class of its own. Any other class answers
/// `STATUS_INVALID_INFO_CLASS`.
pub(super) fn handle_nt_set_information_file(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let handle = engine.read_rcx()?;
    let io_status_va = engine.read_rdx()?;
    let info_va = engine.read_r8()?;
    let info_len = engine.read_r9()? & u64::from(u32::MAX);
    let info_class = arg(engine, 4)? & u64::from(u32::MAX);
    // `FILE_INFO_BY_HANDLE_CLASS` numbers the same structs differently.
    let win32_class = match info_class {
        FILE_BASIC_INFORMATION => Some(0),
        FILE_RENAME_INFORMATION | FILE_RENAME_INFORMATION_EX => Some(3),
        FILE_DISPOSITION_INFORMATION => Some(4),
        FILE_ALLOCATION_INFORMATION => Some(5),
        FILE_END_OF_FILE_INFORMATION => Some(6),
        FILE_DISPOSITION_INFORMATION_EX => Some(21),
        _ => None,
    };
    let status = if !is_open_file_handle(ctx.state, handle) {
        STATUS_INVALID_HANDLE
    } else if let Some(class) = win32_class {
        // An NT call reports through its status and leaves the last error alone.
        let last_error = ctx.state.process.last_error;
        let set =
            crate::kernel32::file_io::set_file_information(ctx, handle, class, info_va, info_len)?;
        let error = std::mem::replace(&mut ctx.state.process.last_error, last_error);
        if set != 0 {
            STATUS_SUCCESS
        } else {
            crate::kernel32::os_floor::packet_ntstatus(error)
        }
    } else if info_class == FILE_POSITION_INFORMATION {
        if info_va == 0 || info_len < 8 {
            STATUS_INFO_LENGTH_MISMATCH
        } else {
            let mut position = [0_u8; 8];
            ctx.engine.mem_read(info_va, &mut position)?;
            if let Some(open_file) = find_open_file_mut(ctx.state, handle) {
                open_file.cursor = u64::from_le_bytes(position);
            }
            crate::guest_io_host::sync_slot_from_host(ctx.engine, ctx.state, handle)?;
            STATUS_SUCCESS
        }
    } else {
        STATUS_INVALID_INFO_CLASS
    };
    let engine = &mut *ctx.engine;
    if io_status_va != 0 {
        write_guest_u64(engine, io_status_va.wrapping_add(IO_STATUS_INFORMATION), 0)?;
    }
    fill_io_status(engine, io_status_va, status)?;
    ctx.finish(status)
}

/// Handles `NtCancelIoFileEx(HANDLE FileHandle, PIO_STATUS_BLOCK
/// IoStatusBlockToCancel, PIO_STATUS_BLOCK IoStatusBlock)`, what `CancelIoEx`
/// is made of.
pub(super) fn handle_nt_cancel_io_file_ex(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let request = ctx.engine.read_rdx()?;
    let io_status_va = ctx.engine.read_r8()?;
    cancel_pending(
        ctx.engine,
        ctx.state,
        handle,
        (request != 0).then_some(request),
    );
    fill_io_status(&mut *ctx.engine, io_status_va, STATUS_SUCCESS)?;
    ctx.finish(STATUS_SUCCESS)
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
    let mut thread_info = [0_u8; THREAD_BASIC_INFORMATION_SIZE];
    thread_info[0..4].copy_from_slice(&STILL_ACTIVE.to_le_bytes());
    thread_info[8..16].copy_from_slice(&engine.gs_base().to_le_bytes());
    // `ClientId.UniqueProcess`: this session's own pid, the same value its TEB
    // carries — `thread_info` describes the thread, whose process is this one.
    thread_info[16..24].copy_from_slice(&u64::from(ctx.state.process.process_id).to_le_bytes());
    thread_info[24..32].copy_from_slice(&tid.to_le_bytes());
    thread_info[32..40].copy_from_slice(&crate::kernel32::processor_mask().to_le_bytes()); // AffinityMask
    // Priority stays 0 (NORMAL_PRIORITY_CLASS relative); BasePriority matches
    // what PROCESS_BASIC_INFORMATION reports.
    thread_info[44] = BASE_PRIORITY_NORMAL;
    engine
        .mem_write(info_va, &thread_info)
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

/// `OBJECT_INFORMATION_CLASS` values [`handle_nt_query_object`] answers.
const OBJECT_BASIC_INFORMATION: u64 = 0;
const OBJECT_NAME_INFORMATION: u64 = 1;
const OBJECT_TYPE_INFORMATION: u64 = 2;
const OBJECT_HANDLE_FLAG_INFORMATION: u64 = 4;
/// `sizeof(OBJECT_BASIC_INFORMATION)`: `Attributes` @0, `GrantedAccess` @4,
/// `HandleCount` @8, `PointerCount` @12, pool and info-length counters, then
/// `CreateTime` @48.
const OBJECT_BASIC_SIZE: usize = 56;
/// `sizeof(UNICODE_STRING)` on x64: `Length` @0, `MaximumLength` @2, `Buffer` @8.
const UNICODE_STRING_SIZE: usize = 16;
/// `sizeof(OBJECT_TYPE_INFORMATION)` on x64, before the type-name characters.
const OBJECT_TYPE_SIZE: usize = 104;
/// `ValidAccessMask` @84 inside `OBJECT_TYPE_INFORMATION`.
const OBJECT_TYPE_VALID_ACCESS: usize = 84;
/// `sizeof(OBJECT_HANDLE_FLAG_INFORMATION)`: `Inherit`, `ProtectFromClose`.
const OBJECT_HANDLE_FLAG_SIZE: usize = 2;
/// `(HANDLE)-1`, the current-process pseudo handle.
const CURRENT_PROCESS_PSEUDO_HANDLE: u64 = u64::MAX;

/// What `NtQueryObject` can say about a handle: its NT type name, the
/// `ValidAccessMask` of that type, and, for files, its object-manager name.
struct ObjectFacts {
    type_name: &'static str,
    valid_access: u32,
    name: Option<String>,
}

/// Classify a handle by the table that owns it. `None` is a handle no WIE
/// table knows, which the caller reports as `STATUS_INVALID_HANDLE`.
fn object_facts(state: &crate::WinApiState, handle: u64) -> Option<ObjectFacts> {
    use crate::kernel32::{FAKE_STDERR_HANDLE, FAKE_STDIN_HANDLE, FAKE_STDOUT_HANDLE};
    use crate::sync_obj::KernelObject;

    // `*_ALL_ACCESS` of each type, which is what the handles WIE hands out grant.
    const PROCESS_ALL_ACCESS: u32 = 0x001F_FFFF;
    const THREAD_ALL_ACCESS: u32 = 0x001F_FFFF;
    const EVENT_ALL_ACCESS: u32 = 0x001F_0003;
    const SEMAPHORE_ALL_ACCESS: u32 = 0x001F_0003;
    const SECTION_ALL_ACCESS: u32 = 0x000F_001F;
    let facts = |type_name, valid_access| ObjectFacts {
        type_name,
        valid_access,
        name: None,
    };

    if let Some(open_file) = find_open_file(state, handle) {
        return Some(ObjectFacts {
            name: Some(format!(
                r"\Device\HarddiskVolume1{}",
                volume_relative(&open_file.path)
            )),
            ..facts("File", open_file.granted_access)
        });
    }
    match handle {
        CURRENT_PROCESS_PSEUDO_HANDLE => return Some(facts("Process", PROCESS_ALL_ACCESS)),
        CURRENT_THREAD_PSEUDO_HANDLE => return Some(facts("Thread", THREAD_ALL_ACCESS)),
        // Console handles are `\Device\ConDrv` file objects since Windows 8.
        FAKE_STDIN_HANDLE | FAKE_STDOUT_HANDLE | FAKE_STDERR_HANDLE => {
            return Some(facts("File", FILE_ALL_ACCESS));
        }
        _ => {}
    }
    let object = state
        .kernel
        .sync
        .objects
        .get(&crate::KernelHandle::from(handle))?;
    Some(match object {
        KernelObject::Thread(_) => facts("Thread", THREAD_ALL_ACCESS),
        KernelObject::Event(_) => facts("Event", EVENT_ALL_ACCESS),
        KernelObject::Semaphore(_) => facts("Semaphore", SEMAPHORE_ALL_ACCESS),
        KernelObject::FileMapping(_) => facts("Section", SECTION_ALL_ACCESS),
        // A change-notification handle is a directory file object.
        KernelObject::DirectoryWatch(_) => facts("File", FILE_ALL_ACCESS),
        KernelObject::Process(_) => facts("Process", PROCESS_ALL_ACCESS),
        // Chromium checks a switch-carried shared-memory handle by its NT type
        // name and aborts the child when the name is not `Section`.
        KernelObject::Section(_) => facts("Section", SECTION_ALL_ACCESS),
        KernelObject::File(_) | KernelObject::PipeEnd(_) | KernelObject::NamedPipe(_) => {
            facts("File", FILE_ALL_ACCESS)
        }
        KernelObject::Port(_) => facts("IoCompletion", 0x001F_0003),
        KernelObject::Job(_) => facts("Job", 0x001F_003F),
        // Toolhelp keeps its snapshot in a section.
        KernelObject::ProcessSnapshot(_) => facts("Section", SECTION_ALL_ACCESS),
    })
}

/// Write a `UNICODE_STRING` header at `out[offset..]` whose characters follow
/// at `buffer_va`, then append those characters at `out[text_offset..]`.
fn put_unicode_string(
    dest: &mut [u8],
    offset: usize,
    buffer_va: u64,
    text_offset: usize,
    text: &[u8],
) {
    let length = u16::try_from(text.len()).unwrap_or(u16::MAX);
    put_bytes(dest, offset, &length.to_le_bytes());
    // MaximumLength counts the terminating NUL, which `out` already holds as 0.
    put_bytes(dest, offset + 2, &length.saturating_add(2).to_le_bytes());
    put_bytes(dest, offset + 8, &buffer_va.to_le_bytes());
    put_bytes(dest, text_offset, text);
}

/// Handles `NtQueryObject(HANDLE, OBJECT_INFORMATION_CLASS, PVOID, ULONG,
/// PULONG ReturnLength)`.
///
/// Answers basic, name, type and handle-flag information for every handle
/// kind WIE hands out — files, console handles, the process and thread pseudo
/// handles, the kernel objects in the sync table, and the file-mapping
/// sections in the IPC table — classified by the table that owns it. Files are named `\Device\HarddiskVolume1\…`; other
/// objects are anonymous in WIE, so their name is the empty string, as for
/// any unnamed NT object. `ObjectTypesInformation` (3) would enumerate the
/// whole object manager, so it is `STATUS_INVALID_INFO_CLASS`.
pub(super) fn handle_nt_query_object(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let handle = engine.read_rcx()?;
    let info_class = engine.read_rdx()? & u64::from(u32::MAX);
    let info_va = engine.read_r8()?;
    let info_len = usize::try_from(engine.read_r9()? & u64::from(u32::MAX)).unwrap_or(0);
    let return_len_va = arg(engine, 4)?;

    let Some(facts) = object_facts(ctx.state, handle) else {
        return ctx.finish(STATUS_INVALID_HANDLE);
    };

    let mut dest = match info_class {
        OBJECT_BASIC_INFORMATION => {
            let mut dest = vec![0_u8; OBJECT_BASIC_SIZE];
            put_bytes(&mut dest, 4, &facts.valid_access.to_le_bytes()); // GrantedAccess
            put_bytes(&mut dest, 8, &1_u32.to_le_bytes()); // HandleCount
            put_bytes(&mut dest, 12, &1_u32.to_le_bytes()); // PointerCount
            dest
        }
        OBJECT_NAME_INFORMATION => {
            let text = utf16_bytes(facts.name.as_deref().unwrap_or_default());
            // Unnamed objects return an empty UNICODE_STRING with a NULL buffer.
            let mut dest =
                vec![0_u8; UNICODE_STRING_SIZE + if text.is_empty() { 0 } else { text.len() + 2 }];
            if !text.is_empty() {
                let text_va = info_va.wrapping_add(UNICODE_STRING_SIZE as u64);
                put_unicode_string(&mut dest, 0, text_va, UNICODE_STRING_SIZE, &text);
            }
            dest
        }
        OBJECT_TYPE_INFORMATION => {
            let text = utf16_bytes(facts.type_name);
            let mut dest = vec![0_u8; OBJECT_TYPE_SIZE + text.len() + 2];
            let text_va = info_va.wrapping_add(OBJECT_TYPE_SIZE as u64);
            put_unicode_string(&mut dest, 0, text_va, OBJECT_TYPE_SIZE, &text);
            put_bytes(&mut dest, 16, &1_u32.to_le_bytes()); // TotalNumberOfObjects
            put_bytes(&mut dest, 20, &1_u32.to_le_bytes()); // TotalNumberOfHandles
            put_bytes(
                &mut dest,
                OBJECT_TYPE_VALID_ACCESS,
                &facts.valid_access.to_le_bytes(),
            );
            dest
        }
        // Neither inheritable nor protected from close: WIE tracks neither.
        OBJECT_HANDLE_FLAG_INFORMATION => vec![0_u8; OBJECT_HANDLE_FLAG_SIZE],
        _ => return ctx.finish(STATUS_INVALID_INFO_CLASS),
    };

    let needed = u32::try_from(dest.len()).unwrap_or(u32::MAX);
    if return_len_va != 0 {
        write_guest_u32(engine, return_len_va, needed)?;
    }
    if info_va == 0 || info_len < dest.len() {
        return ctx.finish(STATUS_INFO_LENGTH_MISMATCH);
    }
    dest.truncate(info_len);
    engine
        .mem_write(info_va, &dest)
        .context("failed to write NtQueryObject output")?;
    ctx.finish(STATUS_SUCCESS)
}

/// Handles `RtlVirtualUnwind2` — the unwind step `msvcr110`/`msvcr120` import.
///
/// The arguments `RtlVirtualUnwind` takes, with some of its own after them.
pub(super) fn handle_rtl_virtual_unwind2(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    crate::kernel32::context::handle_rtl_virtual_unwind(ctx)
}
