use super::{
    Context, ERROR_FILE_NOT_FOUND, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, FAKE_DISK_GIB,
    FAKE_STDIN_HANDLE, HandlerContext, INVALID_FILE_ATTRIBUTES, INVALID_HANDLE_VALUE,
    LOGICAL_DRIVE_TCHARS, PATH_ARG_MAX, Result, WinApiHandlerResult, WinApiState, filetime_parts,
    finish_create_file_create_only, handle_move_file_w, is_open_file_handle, low_u32,
    read_ansi_string_from_cpu, read_full_path, read_wide_string_from_cpu, ret_bool_true, ret_u64,
    temp_name_id_u32, write_capped_string_a, write_capped_string_w, write_fixed_dir_a,
    write_fixed_dir_w, write_guest_u32, write_guest_u64, write_guest_utf16_units,
};
use crate::FileByteLock;
use crate::guest_layout::FileAttributeData;
use crate::guest_memory::with_typed_write;
use crate::kernel32::{ERROR_BAD_EXE_FORMAT, ERROR_HANDLE_EOF, ERROR_INVALID_FUNCTION};
use crate::win64_args::arg;

/// The free bytes and the size of the disk the bottle is on.
///
/// shortcut: drive D: answers for the same disk; look at the path when its
/// folder is on another one.
fn disk_space(ctx: &HandlerContext<'_>) -> (u64, u64) {
    let root = ctx.state.file_io.bottle_root.as_deref();
    root.and_then(crate::vfs::disk_space)
        .unwrap_or((50 * FAKE_DISK_GIB, 100 * FAKE_DISK_GIB))
}

pub fn handle_get_disk_free_space_ex_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (free, size) = disk_space(ctx);
    let engine = &mut *ctx.engine;
    let _path = engine.read_rcx()?;
    let free_caller = engine.read_rdx()?;
    let total = engine.read_r8()?;
    let free_total = engine.read_r9()?;
    if free_caller != 0 {
        write_guest_u64(engine, free_caller, free)?;
    }
    if total != 0 {
        write_guest_u64(engine, total, size)?;
    }
    if free_total != 0 {
        write_guest_u64(engine, free_total, free)?;
    }
    ret_bool_true(engine, "GetDiskFreeSpaceExW")
}
pub fn handle_get_disk_free_space_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const CLUSTER: u64 = 8 * 512;
    let (free, size) = disk_space(ctx);
    let clusters = |bytes: u64| u32::try_from(bytes / CLUSTER).unwrap_or(u32::MAX);
    let engine = &mut *ctx.engine;
    let _path = engine.read_rcx()?;
    let spc = engine.read_rdx()?; // sectors per cluster
    let bps = engine.read_r8()?; // bytes per sector
    let free_clusters = engine.read_r9()?;
    let total_clusters = arg(engine, 4).context("failed to read GetDiskFreeSpaceW total")?;
    if spc != 0 {
        write_guest_u32(engine, spc, 8)?;
    }
    if bps != 0 {
        write_guest_u32(engine, bps, 512)?;
    }
    if free_clusters != 0 {
        write_guest_u32(engine, free_clusters, clusters(free))?;
    }
    if total_clusters != 0 {
        write_guest_u32(engine, total_clusters, clusters(size))?;
    }
    ret_bool_true(engine, "GetDiskFreeSpaceW")
}
pub fn handle_get_logical_drive_strings_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let n_buffer = low_u32(engine.read_rcx()?, "GetLogicalDriveStringsW nBufferLength")?;
    let buffer = engine.read_rdx()?;
    if buffer == 0 || n_buffer == 0 || n_buffer < LOGICAL_DRIVE_TCHARS {
        return ret_u64(
            engine,
            u64::from(LOGICAL_DRIVE_TCHARS),
            "GetLogicalDriveStringsW",
        );
    }
    // C : \ \0 + extra terminator WCHAR
    let bytes: [u8; 10] = [
        0x43, 0x00, // C
        0x3A, 0x00, // :
        0x5C, 0x00, // \
        0x00, 0x00, // NUL
        0x00, 0x00, // final NUL
    ];
    engine
        .mem_write(buffer, &bytes)
        .context("GetLogicalDriveStringsW write")?;
    ret_u64(
        engine,
        u64::from(LOGICAL_DRIVE_TCHARS),
        "GetLogicalDriveStringsW",
    )
}
pub fn handle_set_file_attributes_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _path = engine.read_rcx()?;
    let _attrs = engine.read_rdx()?;
    // Best-effort success (VFS does not track Win32 attributes yet).
    ret_bool_true(engine, "SetFileAttributesW")
}
pub fn handle_set_file_time(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let handle = engine.read_rcx()?;
    let mut times = [engine.read_rdx()?, engine.read_r8()?, engine.read_r9()?];
    // Each argument points at a FILETIME; NULL leaves that time unchanged.
    for slot in &mut times {
        if *slot != 0 {
            let mut bytes = [0_u8; 8];
            engine.mem_read(*slot, &mut bytes)?;
            *slot = u64::from_le_bytes(bytes);
        }
    }
    let [creation, access, write] = times;
    let set = super::set_open_file_times(ctx.state, handle, creation, access, write);
    ctx.finish(set)
}
pub fn handle_move_file_with_progress_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    // Same first two args as MoveFileW (existing/new).
    handle_move_file_w(ctx)
}
pub fn handle_create_hard_link_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _ = (
        ctx.engine.read_rcx()?,
        ctx.engine.read_rdx()?,
        ctx.engine.read_r8()?,
    );
    ctx.last_error()
        .set_process_last_error(ERROR_INVALID_FUNCTION);
    ret_u64(&mut *ctx.engine, 0, "CreateHardLinkW")
}
pub fn handle_find_first_stream_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _ = (
        ctx.engine.read_rcx()?,
        ctx.engine.read_rdx()?,
        ctx.engine.read_r8()?,
    );
    ctx.last_error().set_process_last_error(ERROR_HANDLE_EOF);
    ret_u64(&mut *ctx.engine, INVALID_HANDLE_VALUE, "FindFirstStreamW")
}
pub fn handle_find_next_stream_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _ = (ctx.engine.read_rcx()?, ctx.engine.read_rdx()?);
    ctx.last_error().set_process_last_error(ERROR_HANDLE_EOF);
    ret_u64(&mut *ctx.engine, 0, "FindNextStreamW")
}
pub fn handle_device_io_control(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _ = (
        ctx.engine.read_rcx()?,
        ctx.engine.read_rdx()?,
        ctx.engine.read_r8()?,
        ctx.engine.read_r9()?,
    );
    ctx.last_error()
        .set_process_last_error(ERROR_INVALID_FUNCTION);
    ret_u64(&mut *ctx.engine, 0, "DeviceIoControl")
}
/// Cap for the `GetTempFileName` prefix buffer (`lpszPrefixString`, 3 chars
/// used of a small TCHAR buffer).
const TEMP_PREFIX_MAX: usize = 16;

/// Shared body of `GetCompressedFileSizeA/W` — return real uncompressed size via VFS.
fn get_compressed_file_size(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    let path_va = ctx.engine.read_rcx()?;
    let _high_va = ctx.engine.read_rdx()?;
    let Some(full) = read_full_path(ctx, path_va, wide)? else {
        return ctx.finish(INVALID_FILE_ATTRIBUTES);
    };
    let paths = crate::vfs::ResolveCtx::of(ctx.state);
    ctx.unlocked(
        move |_| crate::vfs::stat_path(&paths, &full),
        |ctx, stat| {
            if stat.kind == crate::vfs::PathKind::NotFound {
                ctx.state.process.last_error = ERROR_FILE_NOT_FOUND;
                return ctx.finish(INVALID_FILE_ATTRIBUTES);
            }
            ctx.state.process.last_error = 0;
            ctx.finish(stat.size)
        },
    )
}
/// Handles `KERNEL32.dll!GetCompressedFileSizeA`.
pub fn handle_get_compressed_file_size_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    get_compressed_file_size(ctx, false)
}
/// Handles `KERNEL32.dll!GetCompressedFileSizeW`.
pub fn handle_get_compressed_file_size_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    get_compressed_file_size(ctx, true)
}
/// Real `winnt.h` `FILE_*` flags the bottle volume claims — the honest set
/// for the host-bottle directory (macOS): case-preserved + unicode names,
/// persistent ACLs, named streams. Values must match the real headers; a
/// mismatch sends apps down the wrong feature path.
const FILE_CASE_PRESERVED_NAMES: u32 = 0x0000_0002;
const FILE_UNICODE_ON_DISK: u32 = 0x0000_0004;
const FILE_PERSISTENT_ACLS: u32 = 0x0000_0008;
const FILE_NAMED_STREAMS: u32 = 0x0004_0000;
const BOTTLE_FS_FLAGS: u32 =
    FILE_CASE_PRESERVED_NAMES | FILE_UNICODE_ON_DISK | FILE_PERSISTENT_ACLS | FILE_NAMED_STREAMS;

/// Shared body of `GetVolumeInformationA/W` — real bottle volume info.
///
/// The trailing outputs are POINTERS stored in the caller's stack arg slots —
/// read each slot, then write through the pointed-to guest buffer.
fn get_volume_information(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let api = if wide {
        "GetVolumeInformationW"
    } else {
        "GetVolumeInformationA"
    };
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let _root = engine.read_rcx()?;
    let vol_name = engine.read_rdx()?;
    let vol_name_len = engine.read_r8()?;
    let serial_va = engine.read_r9()?;
    let max_comp_va = arg(engine, 4)
        .with_context(|| format!("failed to read lpMaximumComponentLength for {api}"))?;
    let flags_va =
        arg(engine, 5).with_context(|| format!("failed to read lpFileSystemFlags for {api}"))?;
    let name_va = arg(engine, 6)
        .with_context(|| format!("failed to read lpFileSystemNameBuffer for {api}"))?;
    let fs_len_va =
        arg(engine, 7).with_context(|| format!("failed to read nFileSystemNameSize for {api}"))?;

    // Derive volume label from the bottle root name, or use a default.
    let label = state
        .file_io
        .bottle_root
        .as_ref()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("Bottle")
        .to_owned();
    if wide {
        write_capped_string_w(engine, state, &label, vol_name, vol_name_len)?;
    } else {
        write_capped_string_a(engine, state, &label, vol_name, vol_name_len)?;
    }

    // Same fake volume serial the BY_HANDLE_FILE_INFORMATION path reports.
    if serial_va != 0 {
        let _unused = write_guest_u32(engine, serial_va, 0x1234_abcd);
    }
    // MaximumComponentLength = 255 (NTFS)
    if max_comp_va != 0 {
        let _unused = write_guest_u32(engine, max_comp_va, 255);
    }
    let fs_flags: u32 = BOTTLE_FS_FLAGS;
    if flags_va != 0 {
        let _unused = write_guest_u32(engine, flags_va, fs_flags);
    }
    // FileSystemName = "NTFS"; nFileSystemNameSize receives the character
    // count excluding NUL (or the required count when the buffer is NULL).
    let fs_name_written = if name_va == 0 {
        4
    } else if wide {
        write_capped_string_w(engine, state, "NTFS", name_va, 16)?
    } else {
        write_capped_string_a(engine, state, "NTFS", name_va, 16)?
    };
    if fs_len_va != 0 {
        let _unused = write_guest_u32(
            engine,
            fs_len_va,
            u32::try_from(fs_name_written).unwrap_or(0),
        );
    }

    state.process.last_error = 0;
    ctx.finish(1)
}
/// Handles `KERNEL32.dll!GetVolumeInformationW`.
pub fn handle_get_volume_information_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    get_volume_information(ctx, true)
}
/// Handles `KERNEL32.dll!GetVolumeInformationA`.
pub fn handle_get_volume_information_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    get_volume_information(ctx, false)
}
/// Handles `KERNEL32.dll!SetVolumeLabelW`: the label is the bottle's name.
pub fn handle_set_volume_label_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.set_last_error(super::ERROR_ACCESS_DENIED);
    ctx.finish(0)
}

/// `Wow64DisableWow64FsRedirection` / `Wow64RevertWow64FsRedirection`: only a
/// 32-bit program has a redirection.
pub fn handle_wow64_fs_redirection(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.set_last_error(ERROR_INVALID_FUNCTION);
    ctx.finish(0)
}

/// Handles `KERNEL32.dll!GetBinaryTypeW(LPCWSTR Name, LPDWORD BinaryType)`.
pub fn handle_get_binary_type_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const SCS_32BIT_BINARY: u32 = 0;
    const SCS_64BIT_BINARY: u32 = 6;
    let name_va = ctx.engine.read_rcx()?;
    let type_va = ctx.engine.read_rdx()?;
    let name = read_wide_string_from_cpu(ctx.engine, name_va, PATH_ARG_MAX)?;
    let file_io = &ctx.state.file_io;
    let full = super::resolve_full_windows_path(&file_io.cwd_utf8(), &name);
    let head = crate::vfs::guest_path_to_host(&file_io.volumes, &full)
        .filter(|map| map.host.is_file())
        .and_then(|map| std::fs::File::open(map.host).ok());
    let Some(head) = head else {
        ctx.state.set_last_error(ERROR_FILE_NOT_FOUND);
        return ctx.finish(0);
    };
    let kind = match image_machine(&head) {
        Some(0x8664) => SCS_64BIT_BINARY,
        Some(0x014C) => SCS_32BIT_BINARY,
        _ => {
            ctx.state.set_last_error(ERROR_BAD_EXE_FORMAT);
            return ctx.finish(0);
        }
    };
    write_guest_u32(ctx.engine, type_va, kind)?;
    ctx.finish(1)
}

/// `IMAGE_FILE_HEADER::Machine` of a PE program that is not a DLL.
fn image_machine(file: &std::fs::File) -> Option<u16> {
    const IMAGE_FILE_DLL: u16 = 0x2000;
    let read = |offset: u64| {
        let mut bytes = [0_u8; 24];
        let got = crate::vfs::read_file_at(file, offset, &mut bytes).ok()?;
        (got == bytes.len()).then_some(bytes)
    };
    let dos = read(0)?;
    let mut offset = [0_u8; 4];
    let got = crate::vfs::read_file_at(file, 0x3C, &mut offset).ok()?;
    if !dos.starts_with(b"MZ") || got != offset.len() {
        return None;
    }
    let nt = read(u64::from(u32::from_le_bytes(offset)))?;
    let word = |at: usize| {
        nt.get(at..)?
            .first_chunk::<2>()
            .copied()
            .map(u16::from_le_bytes)
    };
    let dll = word(22)? & IMAGE_FILE_DLL != 0;
    (nt.starts_with(b"PE\0\0") && !dll).then(|| word(4))?
}

// ── Byte-range locks ────────────────────────────────────────────────────────

/// `LOCKFILE_FAIL_IMMEDIATELY` — report a conflicting range instead of waiting.
const LOCKFILE_FAIL_IMMEDIATELY: u32 = 0x1;
/// `LOCKFILE_EXCLUSIVE_LOCK` — no other lock may cover the range.
const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x2;
/// Win32 `ERROR_LOCK_VIOLATION` — the range is held by an incompatible lock.
const ERROR_LOCK_VIOLATION: u32 = 33;
/// Win32 `ERROR_NOT_LOCKED` — the caller holds no lock on that range.
const ERROR_NOT_LOCKED: u32 = 158;
/// `OVERLAPPED.Offset` / `OVERLAPPED.OffsetHigh` — the 64-bit range start.
const OVERLAPPED_OFFSET: u64 = 0x10;
const OVERLAPPED_OFFSET_HIGH: u64 = 0x14;

/// What a lock request should do once the table has been consulted.
enum LockReply {
    /// Complete the call with this return value; the last error is already set.
    Immediate(u64),
    /// A blocking request lost the race: park and re-enter.
    Park,
}

/// Read an `OVERLAPPED`'s 64-bit range start.
fn overlapped_offset(engine: &mut dyn wie_cpu::CpuEngine, overlapped: u64) -> u64 {
    let low =
        u64::from(crate::kernel32::read_u32(engine, overlapped + OVERLAPPED_OFFSET).unwrap_or(0));
    let high = u64::from(
        crate::kernel32::read_u32(engine, overlapped + OVERLAPPED_OFFSET_HIGH).unwrap_or(0),
    );
    (high << 32) | low
}

/// Whether two handles are open on one file, which is what a lock guards.
fn same_file(state: &WinApiState, one: u64, other: u64) -> bool {
    if one == other {
        return true;
    }
    let files = &state.kernel.sync;
    let (Some(one), Some(other)) = (files.file(one), files.file(other)) else {
        return false;
    };
    match (one.host_id, other.host_id) {
        (Some(one), Some(other)) => one == other,
        _ => one.path.eq_ignore_ascii_case(&other.path),
    }
}

/// Take one byte-range lock, honouring `LOCKFILE_*` semantics.
///
/// A request that duplicates a lock this handle already holds succeeds without
/// recording a second row — Windows rejects re-locking a covered range, but
/// nothing a caller can observe distinguishes that from the idempotent answer,
/// and merging the two keeps a re-entered blocking request from deadlocking
/// against itself.
fn take_file_lock(
    state: &mut WinApiState,
    handle: u64,
    offset: u64,
    length: u64,
    flags: u32,
) -> LockReply {
    let request = FileByteLock {
        handle,
        offset,
        length: if length == 0 { u64::MAX } else { length },
        exclusive: flags & LOCKFILE_EXCLUSIVE_LOCK != 0,
    };
    if state.file_io.file_locks.contains(&request) {
        state.process.last_error = 0;
        return LockReply::Immediate(1);
    }
    if state
        .file_io
        .file_locks
        .iter()
        .any(|held| held.conflicts_with(&request) && same_file(state, held.handle, handle))
    {
        if flags & LOCKFILE_FAIL_IMMEDIATELY != 0 {
            state.process.last_error = ERROR_LOCK_VIOLATION;
            return LockReply::Immediate(0);
        }
        // A blocking `LockFile` cannot sleep inside the handler: the caller
        // holds the shared WinAPI state lock, and the thread that would release
        // the range needs it to run. Parking is the same mechanism the pipe and
        // pthread waits use — the lock is dropped, the host yields, and the
        // handler is re-entered against the (now possibly free) table.
        return LockReply::Park;
    }
    state.file_io.file_locks.push(request);
    state.process.last_error = 0;
    LockReply::Immediate(1)
}

/// Release every lock `handle` holds inside `[offset, offset + length)`.
fn release_file_lock(state: &mut WinApiState, handle: u64, offset: u64, length: u64) -> LockReply {
    let span = FileByteLock {
        handle,
        offset,
        length: if length == 0 { u64::MAX } else { length },
        exclusive: false,
    };
    let before = state.file_io.file_locks.len();
    state
        .file_io
        .file_locks
        .retain(|held| held.handle != handle || !span.overlaps(held) || !contains(&span, held));
    let released = state.file_io.file_locks.len() != before;
    if released {
        state.process.last_error = 0;
        LockReply::Immediate(1)
    } else {
        state.process.last_error = ERROR_NOT_LOCKED;
        LockReply::Immediate(0)
    }
}

/// Whether `span` fully contains `held`.
///
/// `UnlockFile` releases a range, and a lock that is only partly inside it must
/// survive: Windows has no way to split a lock, so the caller has to unlock
/// exactly what it took.
fn contains(span: &FileByteLock, held: &FileByteLock) -> bool {
    held.offset >= span.offset
        && held.offset.saturating_add(held.length) <= span.offset.saturating_add(span.length)
}

/// Finish a [`LockReply`], parking for the blocking-and-contended case.
fn finish_lock_reply(
    ctx: &mut HandlerContext<'_>,
    reply: LockReply,
) -> Result<WinApiHandlerResult> {
    match reply {
        LockReply::Immediate(value) => ctx.finish(value),
        LockReply::Park => Err(crate::WinApiControlSignal::HostPark {
            reason: crate::HostParkReason::PthreadWait,
        }
        .into()),
    }
}

/// Handles `KERNEL32.dll!LockFile` — an exclusive, blocking whole-range lock.
pub fn handle_lock_file(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine.read_rcx()?;
    let offset_low = engine.read_rdx()?;
    let offset_high = engine.read_r8()?;
    let length_low = engine.read_r9()?;
    let length_high = arg(engine, 4).unwrap_or(0);
    if !is_open_file_handle(state, handle) && handle != FAKE_STDIN_HANDLE {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return ctx.finish(0);
    }
    let offset = ((offset_high & 0xffff_ffff) << 32) | (offset_low & 0xffff_ffff);
    let length = ((length_high & 0xffff_ffff) << 32) | (length_low & 0xffff_ffff);
    let reply = take_file_lock(state, handle, offset, length, LOCKFILE_EXCLUSIVE_LOCK);
    finish_lock_reply(ctx, reply)
}

/// Handles `KERNEL32.dll!UnlockFile`.
pub fn handle_unlock_file(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine.read_rcx()?;
    let offset_low = engine.read_rdx()?;
    let offset_high = engine.read_r8()?;
    let length_low = engine.read_r9()?;
    let length_high = arg(engine, 4).unwrap_or(0);
    if !is_open_file_handle(state, handle) && handle != FAKE_STDIN_HANDLE {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return ctx.finish(0);
    }
    let offset = ((offset_high & 0xffff_ffff) << 32) | (offset_low & 0xffff_ffff);
    let length = ((length_high & 0xffff_ffff) << 32) | (length_low & 0xffff_ffff);
    let reply = release_file_lock(state, handle, offset, length);
    finish_lock_reply(ctx, reply)
}

/// Handles `KERNEL32.dll!LockFileEx`.
///
/// The range comes from an `OVERLAPPED`, not from arguments, and the two flags
/// are the whole difference from `LockFile`: exclusive versus shared, and
/// "report the conflict" versus "wait for it".
pub fn handle_lock_file_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine.read_rcx()?;
    let flags = low_u32(engine.read_rdx()?, "LockFileEx flags")?;
    let _reserved = engine.read_r8()?;
    let length_low = engine.read_r9()?;
    let length_high = arg(engine, 4).unwrap_or(0);
    let overlapped = arg(engine, 5).unwrap_or(0);
    if !is_open_file_handle(state, handle) {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return ctx.finish(0);
    }
    if overlapped == 0 {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }
    let offset = overlapped_offset(engine, overlapped);
    let length = ((length_high & 0xffff_ffff) << 32) | (length_low & 0xffff_ffff);
    let reply = take_file_lock(state, handle, offset, length, flags);
    finish_lock_reply(ctx, reply)
}

/// Handles `KERNEL32.dll!UnlockFileEx`.
pub fn handle_unlock_file_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine.read_rcx()?;
    let _reserved = engine.read_rdx()?;
    let length_low = engine.read_r8()?;
    let length_high = engine.read_r9()?;
    let overlapped = arg(engine, 4).unwrap_or(0);
    if !is_open_file_handle(state, handle) {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return ctx.finish(0);
    }
    if overlapped == 0 {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }
    let offset = overlapped_offset(engine, overlapped);
    let length = ((length_high & 0xffff_ffff) << 32) | (length_low & 0xffff_ffff);
    let reply = release_file_lock(state, handle, offset, length);
    finish_lock_reply(ctx, reply)
}
/// Handles `KERNEL32.dll!SetFileValidData` — validate file handle and return TRUE.
pub fn handle_set_file_valid_data(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine.read_rcx()?;
    if !is_open_file_handle(state, handle) {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return ctx.finish(0);
    }
    state.process.last_error = 0;
    ctx.finish(1)
}
/// Handles `KERNEL32.dll!GetFileAttributesExW` — real extended attributes via VFS.
pub fn handle_get_file_attributes_ex_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    get_file_attributes_ex(ctx, true)
}
/// Handles `KERNEL32.dll!GetFileAttributesExA` — real extended attributes via VFS.
pub fn handle_get_file_attributes_ex_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    get_file_attributes_ex(ctx, false)
}
fn get_file_attributes_ex(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let path_va = ctx.engine.read_rcx()?;
    let _info_level = ctx.engine.read_rdx()?;
    let info_va = ctx.engine.read_r8()?;
    let Some(full) = read_full_path(ctx, path_va, wide)? else {
        return ctx.finish(0);
    };
    let paths = crate::vfs::ResolveCtx::of(ctx.state);
    ctx.unlocked(
        move |_| crate::vfs::stat_path(&paths, &full),
        move |ctx, stat| {
            if stat.kind == crate::vfs::PathKind::NotFound {
                ctx.state.process.last_error = ERROR_FILE_NOT_FOUND;
                return ctx.finish(0);
            }
            if info_va != 0 {
                write_attribute_data(ctx.engine, info_va, &stat)?;
            }
            ctx.state.process.last_error = 0;
            ctx.finish(1)
        },
    )
}
fn write_attribute_data(
    engine: &mut dyn wie_cpu::CpuEngine,
    info_va: u64,
    stat: &crate::vfs::PathStat,
) -> Result<()> {
    with_typed_write::<FileAttributeData, _, _>(engine, info_va, |data| {
        data.dw_file_attributes = stat.attributes;
        (data.ft_creation_time_low, data.ft_creation_time_high) =
            filetime_parts(stat.times.creation);
        (data.ft_last_access_time_low, data.ft_last_access_time_high) =
            filetime_parts(stat.times.access);
        (data.ft_last_write_time_low, data.ft_last_write_time_high) =
            filetime_parts(stat.times.write);
        data.n_file_size_high = u32::try_from(stat.size >> 32).unwrap_or(0);
        data.n_file_size_low = u32::try_from(stat.size & 0xFFFF_FFFF).unwrap_or(0);
        Ok(())
    })
    .context("failed to write WIN32_FILE_ATTRIBUTE_DATA")
}
pub fn handle_get_temp_path_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let buffer_len = ctx.engine.read_rcx()?;
    let buffer_va = ctx.engine.read_rdx()?;
    // Trailing backslash per Microsoft Learn.
    let temp = format!("{}\\", crate::vfs::GUEST_TEMP_PATH.trim_end_matches('\\'));
    let units: Vec<u16> = temp.encode_utf16().collect();
    let required = u64::try_from(units.len().saturating_add(1)).unwrap_or(0);
    let return_value = if buffer_va == 0 || buffer_len < required {
        required
    } else {
        let mut terminated = units;
        terminated.push(0);
        write_guest_utf16_units(&mut *ctx.engine, buffer_va, &terminated)?;
        u64::try_from(terminated.len().saturating_sub(1)).unwrap_or(0)
    };
    ctx.last_error().set_process_last_error(0);
    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!GetTempPathA`.
pub fn handle_get_temp_path_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let buffer_len = ctx.engine.read_rcx()?;
    let buffer_va = ctx.engine.read_rdx()?;
    let temp = format!("{}\\", crate::vfs::GUEST_TEMP_PATH.trim_end_matches('\\'));
    let bytes = crate::vfs::encode_acp(&temp);
    let required = u64::try_from(bytes.len().saturating_add(1)).unwrap_or(0);
    let return_value = if buffer_va == 0 || buffer_len < required {
        required
    } else {
        let mut out = bytes;
        out.push(0);
        ctx.engine.mem_write(buffer_va, &out)?;
        u64::try_from(out.len().saturating_sub(1)).unwrap_or(0)
    };
    ctx.last_error().set_process_last_error(0);
    ctx.finish(return_value)
}
/// Shared body of `GetTempFileNameA/W` (unique name under path; creates a
/// 0-byte file). A NULL path falls back to the guest temp directory and a
/// NULL prefix to `"WIE"`, per Microsoft Learn defaults.
fn get_temp_file_name(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let path_va = engine.read_rcx()?;
    let prefix_va = engine.read_rdx()?;
    let unique = engine.read_r8()?;
    let buffer_va = engine.read_r9()?;
    let path = if path_va == 0 {
        crate::vfs::GUEST_TEMP_PATH.to_owned()
    } else if wide {
        read_wide_string_from_cpu(engine, path_va, PATH_ARG_MAX)?
    } else {
        read_ansi_string_from_cpu(engine, path_va, PATH_ARG_MAX)?
    };
    let prefix = if prefix_va == 0 {
        "WIE".to_owned()
    } else if wide {
        read_wide_string_from_cpu(engine, prefix_va, TEMP_PREFIX_MAX)?
    } else {
        read_ansi_string_from_cpu(engine, prefix_va, TEMP_PREFIX_MAX)?
    };
    let prefix: String = prefix.chars().take(3).collect();
    let id = if unique == 0 {
        state.window_state().tick_count = state.window_state().tick_count.wrapping_add(1);
        state.window_state().tick_count
    } else {
        unique
    };
    let id_u32 = temp_name_id_u32(id);
    let name = format!(
        "{}\\{}{:04X}.tmp",
        path.trim_end_matches('\\'),
        prefix,
        id_u32
    );
    finish_create_file_create_only(state, &name);
    if buffer_va != 0 {
        if wide {
            let mut units: Vec<u16> = name.encode_utf16().collect();
            units.push(0);
            write_guest_utf16_units(engine, buffer_va, &units)?;
        } else {
            let mut out = crate::vfs::encode_acp(&name);
            out.push(0);
            engine.mem_write(buffer_va, &out)?;
        }
    }
    state.process.last_error = 0;
    let return_value = u64::from(id_u32).max(1);
    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!GetTempFileNameW`.
pub fn handle_get_temp_file_name_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    get_temp_file_name(ctx, true)
}
/// Handles `KERNEL32.dll!GetTempFileNameA`.
pub fn handle_get_temp_file_name_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    get_temp_file_name(ctx, false)
}
/// Handles `KERNEL32.dll!GetDriveTypeW`.
pub fn handle_get_drive_type_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let path_va = engine.read_rcx()?;
    let path = read_wide_string_from_cpu(engine, path_va, 16)?;
    let return_value = u64::from(crate::vfs::get_drive_type(&state.file_io.volumes, &path));
    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!GetDriveTypeA`.
pub fn handle_get_drive_type_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let path_va = engine.read_rcx()?;
    let path = read_ansi_string_from_cpu(engine, path_va, 16)?;
    let return_value = u64::from(crate::vfs::get_drive_type(&state.file_io.volumes, &path));
    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!GetLogicalDrives`.
pub fn handle_get_logical_drives(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let state = &mut *ctx.state;
    let return_value = u64::from(crate::vfs::logical_drives_mask(&state.file_io.volumes));
    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!GetSystemDirectoryW`.
pub fn handle_get_system_directory_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    write_fixed_dir_w(ctx, crate::vfs::GUEST_SYSTEM_DIR)
}
/// Handles `KERNEL32.dll!GetSystemDirectoryA`.
pub fn handle_get_system_directory_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    write_fixed_dir_a(ctx, crate::vfs::GUEST_SYSTEM_DIR)
}
/// `UINT GetSystemWow64DirectoryW(LPWSTR, UINT)`: Windows without the 32-bit
/// subsystem has none.
pub fn handle_get_system_wow64_directory_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    const ERROR_CALL_NOT_IMPLEMENTED: u32 = 120;
    ctx.state.set_last_error(ERROR_CALL_NOT_IMPLEMENTED);
    ctx.finish(0)
}
/// Handles `KERNEL32.dll!GetWindowsDirectoryW` and `GetSystemWindowsDirectoryW`,
/// which differ only on a terminal server.
pub fn handle_get_windows_directory_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    write_fixed_dir_w(ctx, crate::vfs::GUEST_WINDOWS_DIR)
}
/// Handles `KERNEL32.dll!GetWindowsDirectoryA`.
pub fn handle_get_windows_directory_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    write_fixed_dir_a(ctx, crate::vfs::GUEST_WINDOWS_DIR)
}
