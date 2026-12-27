use super::{
    ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_NOT_ENOUGH_MEMORY, HandlerContext, Result,
    WinApiHandlerResult, ret_bool_true, ret_u64, write_guest_u32, write_guest_u64,
};
use crate::win64_args::arg;

use anyhow::Context;

/// `MEM_COMMIT` (VirtualAlloc type bit).
const MEM_COMMIT: u32 = 0x1000;
/// `MEM_RESERVE` (VirtualAlloc type bit).
const MEM_RESERVE: u32 = 0x2000;
/// `MEM_RELEASE` (VirtualFree type bit).
const MEM_RELEASE: u32 = 0x8000;
/// `PAGE_READWRITE` (page protection).
const PAGE_READWRITE: u32 = 0x04;
/// Byte size of `MEMORY_BASIC_INFORMATION` (winnt.h, Win64).
const MEMORY_BASIC_INFORMATION_SIZE: u64 = 48;

/// Handles `KERNEL32.dll!CreateFileMappingW`.
///
/// Creates a file-mapping object bound to an open file handle. The mapping
/// records the file's guest path and size; `MapViewOfFile` later copies the
/// file's bytes into guest memory (notepad reads opened files exclusively
/// through a mapped view — it imports no ReadFile).
pub fn handle_create_file_mapping_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    create_file_mapping(ctx, true)
}

/// Handles `KERNEL32.dll!CreateFileMappingA`.
pub fn handle_create_file_mapping_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    create_file_mapping(ctx, false)
}

/// Shared `CreateFileMappingA/W` body.
///
/// Two shapes share one API: a **file-backed** mapping (a real file handle, the
/// notepad path) snapshots the file's bytes into a `FileMapping` kernel object,
/// while a **named** section (`lpName != NULL`, or the `INVALID_HANDLE_VALUE`
/// file handle that means pagefile-backed) is a registry object in
/// [`crate::ipc`] so a child process opening the same name sees the same bytes.
fn create_file_mapping(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let file_handle = engine
        .read_rcx()
        .context("failed to read RCX for CreateFileMapping")?;
    // lpAttributes (RDX) is ignored: WIE mapping views are host-copied, so no
    // host security descriptor is needed. flProtect (R8) decides whether the
    // handle grants writable views, which a guest can observe through
    // `DuplicateHandle`.
    let fl_protect = u32::try_from(engine.read_r8()? & 0xffff_ffff).unwrap_or(0);
    let size_high = engine
        .read_r9()
        .context("failed to read R9 for CreateFileMapping")?;
    let size_low =
        arg(engine, 4).context("failed to read dwMaximumSizeLow for CreateFileMapping")?;
    let name_va = arg(engine, 5).unwrap_or(0);

    if name_va != 0 || file_handle == crate::kernel32::INVALID_HANDLE_VALUE {
        return crate::kernel32::ipc::create_named_section_mapping(
            ctx, wide, fl_protect, size_high, size_low, name_va,
        );
    }

    let state = &mut *ctx.state;
    let Some(open_file) = state.file_io.open_files.get(&file_handle) else {
        state.process.last_error = ERROR_INVALID_HANDLE;
        tracing::warn!(
            file_handle,
            "CreateFileMappingW: handle is not an open file"
        );
        return ret_u64(engine, 0, "CreateFileMappingW");
    };
    let guest_path = open_file.path.to_string();
    let file_size = open_file.size();
    // dwMaximumSize 0 = the file's current size (the documented contract);
    // a nonzero size overrides it.
    let size = if size_high == 0 && size_low == 0 {
        file_size
    } else {
        (size_high << 32) | (size_low & 0xffff_ffff)
    };

    let (handle, _mapping) = state.kernel.sync.register_file_mapping(guest_path, size);
    state.process.last_error = 0;
    tracing::info!(file_handle, size, handle, "CreateFileMappingW");
    ret_u64(engine, handle, "CreateFileMappingW")
}

/// Handles `KERNEL32.dll!MapViewOfFile`.
///
/// Copies the mapped file's bytes (at `dwFileOffsetHigh/Low`) into a fresh
/// guest `VirtualAlloc` region and returns its VA. `dwNumberOfBytesToMap == 0`
/// maps through the end of the file. The view's guest VA is what the guest
/// reads the file content from; `UnmapViewOfFile` frees it.
pub fn handle_map_view_of_file(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let mapping_handle = engine
        .read_rcx()
        .context("failed to read RCX for MapViewOfFile")?;
    let _desired_access = engine
        .read_rdx()
        .context("failed to read RDX for MapViewOfFile")?;
    let offset_high = engine
        .read_r8()
        .context("failed to read R8 for MapViewOfFile")?;
    let offset_low = engine
        .read_r9()
        .context("failed to read R9 for MapViewOfFile")?;
    let num_bytes =
        arg(engine, 4).context("failed to read dwNumberOfBytesToMap for MapViewOfFile")?;
    map_view_of_file(ctx, mapping_handle, offset_high, offset_low, num_bytes)
}

/// Handles `KERNEL32.dll!MapViewOfFileEx`.
///
/// The same view as [`handle_map_view_of_file`]. `lpBaseAddress` is only a hint
/// on Windows, and WIE cannot honour it either: the view is a host copy in a
/// guest region `virtual_alloc` picked, so the requested base is ignored rather
/// than refusing to map.
pub fn handle_map_view_of_file_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let mapping_handle = engine
        .read_rcx()
        .context("failed to read RCX for MapViewOfFileEx")?;
    let _desired_access = engine
        .read_rdx()
        .context("failed to read RDX for MapViewOfFileEx")?;
    let offset_high = engine
        .read_r8()
        .context("failed to read R8 for MapViewOfFileEx")?;
    let offset_low = engine
        .read_r9()
        .context("failed to read R9 for MapViewOfFileEx")?;
    let num_bytes =
        arg(engine, 4).context("failed to read dwNumberOfBytesToMap for MapViewOfFileEx")?;
    map_view_of_file(ctx, mapping_handle, offset_high, offset_low, num_bytes)
}

/// Shared `MapViewOfFile`/`MapViewOfFileEx` body: copy the mapping's bytes at
/// `offset_high:offset_low` into a fresh guest region and return its VA.
fn map_view_of_file(
    ctx: &mut HandlerContext<'_>,
    mapping_handle: u64,
    offset_high: u64,
    offset_low: u64,
    num_bytes: u64,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;

    let offset = (offset_high << 32) | (offset_low & 0xffff_ffff);
    // A named section is a registry object, not a file snapshot: map a private
    // guest copy of its bytes and remember the view so `UnmapViewOfFile` can
    // write the guest's changes back.
    if crate::kernel32::ipc::section_for_handle(state, mapping_handle).is_some() {
        let Some(view) = crate::kernel32::ipc::try_map_section_view(
            engine,
            state,
            mapping_handle,
            offset,
            num_bytes,
        )?
        else {
            state.process.last_error = ERROR_INVALID_HANDLE;
            return ret_u64(engine, 0, "MapViewOfFile");
        };
        return ret_u64(engine, view, "MapViewOfFile");
    }

    let Some(crate::KernelObject::FileMapping(mapping)) =
        state.kernel.sync.object(mapping_handle).cloned()
    else {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return ret_u64(engine, 0, "MapViewOfFile");
    };

    // Resolve the mapped file's current bytes (the file may have been written
    // through the same open handle after the mapping was created).
    let bytes =
        crate::kernel32::resolve_guest_file_bytes(state, &mapping.guest_path).unwrap_or_default();
    let file_len = u64::try_from(bytes.len()).unwrap_or(0);
    if offset > file_len {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        return ret_u64(engine, 0, "MapViewOfFile");
    }
    let view_len = if num_bytes == 0 {
        file_len - offset
    } else {
        num_bytes.min(file_len - offset)
    };
    let view_len_usize = usize::try_from(view_len).unwrap_or(0);
    if view_len_usize == 0 {
        state.process.last_error = ERROR_NOT_ENOUGH_MEMORY;
        return ret_u64(engine, 0, "MapViewOfFile");
    }

    // Allocate a private guest region and copy the file's bytes into it.
    let va = engine
        .virtual_alloc(0, view_len_usize, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE)
        .map_err(|e| anyhow::anyhow!("MapViewOfFile guest allocation failed: {e}"))?;
    let offset_usize = usize::try_from(offset).unwrap_or(0);
    let end = offset_usize
        .checked_add(view_len_usize)
        .context("MapViewOfFile byte range overflow")?;
    let slice = bytes
        .get(offset_usize..end)
        .context("MapViewOfFile byte slice out of range")?;
    engine
        .mem_write(va, slice)
        .context("failed to copy mapped file bytes into guest memory")?;
    state.process.last_error = 0;
    tracing::info!(mapping_handle, va, view_len, "MapViewOfFile");
    ret_u64(engine, va, "MapViewOfFile")
}

/// Handles `KERNEL32.dll!UnmapViewOfFile`.
///
/// Frees the guest region `MapViewOfFile` returned. Best-effort: an unknown
/// base address is not an error (the guest-visible return is always TRUE).
pub fn handle_unmap_view_of_file(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let base = engine
        .read_rcx()
        .context("failed to read RCX for UnmapViewOfFile")?;
    // A section view is written back before it goes away — that copy is what
    // makes the bytes visible to the other process that mapped the section.
    crate::kernel32::ipc::write_back_section_view(engine, state, base);
    let _unused = engine.virtual_free(base, 0, MEM_RELEASE);
    ret_bool_true(engine, "UnmapViewOfFile")
}
pub(crate) fn handle_virtual_alloc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let addr = ctx.engine.read_rcx()?;
    let size = ctx.engine.read_rdx()?;
    let alloc_type = u32::try_from(ctx.engine.read_r8()? & 0xffff_ffff).unwrap_or(0);
    let protect = u32::try_from(ctx.engine.read_r9()? & 0xffff_ffff).unwrap_or(0);
    let size_usize = usize::try_from(size).unwrap_or(usize::MAX);
    if size_usize == usize::MAX {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    // The allocation result is bound before the match so the engine reborrow
    // ends before the arms take the last-error capability.
    let allocation = ctx
        .engine
        .virtual_alloc(addr, size_usize, alloc_type, protect);
    match allocation {
        Ok(base) => {
            ctx.last_error().set_process_last_error(0);
            tracing::debug!(addr, size, alloc_type, protect, base, "VirtualAlloc ok");
            ctx.finish(base)
        }
        Err(e) => {
            let last_error = wie_cpu::win32_from_cpu_error(&e).unwrap_or(ERROR_INVALID_PARAMETER);
            ctx.last_error().set_process_last_error(last_error);
            tracing::debug!(
                addr,
                size,
                alloc_type,
                protect,
                error = %e,
                last_error,
                "VirtualAlloc failed"
            );
            ctx.finish(0)
        }
    }
}
pub(crate) fn handle_virtual_free(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let addr = ctx.engine.read_rcx()?;
    let size = ctx.engine.read_rdx()?;
    let free_type = u32::try_from(ctx.engine.read_r8()? & 0xffff_ffff).unwrap_or(0);
    let size_usize = usize::try_from(size).unwrap_or(usize::MAX);
    if size_usize == usize::MAX {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let freed = ctx.engine.virtual_free(addr, size_usize, free_type);
    match freed {
        Ok(()) => {
            ctx.last_error().set_process_last_error(0);
            ctx.finish(1)
        }
        Err(e) => {
            let last_error = wie_cpu::win32_from_cpu_error(&e).unwrap_or(ERROR_INVALID_PARAMETER);
            ctx.last_error().set_process_last_error(last_error);
            ctx.finish(0)
        }
    }
}
pub(crate) fn handle_virtual_protect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let addr = ctx.engine.read_rcx()?;
    let size = ctx.engine.read_rdx()?;
    let new_protect = u32::try_from(ctx.engine.read_r8()? & 0xffff_ffff).unwrap_or(0);
    let old_prot = ctx.engine.read_r9()?;
    // Microsoft Learn: if lpflOldProtect is NULL or invalid, the function fails.
    if old_prot == 0 {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let size_usize = usize::try_from(size).unwrap_or(usize::MAX);
    if size_usize == 0 || size_usize == usize::MAX {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let protection = ctx.engine.virtual_protect(addr, size_usize, new_protect);
    match protection {
        Ok(old) => {
            write_guest_u32(&mut *ctx.engine, old_prot, old)?;
            ctx.last_error().set_process_last_error(0);
            ctx.finish(1)
        }
        Err(e) => {
            let last_error = wie_cpu::win32_from_cpu_error(&e).unwrap_or(ERROR_INVALID_PARAMETER);
            ctx.last_error().set_process_last_error(last_error);
            ctx.finish(0)
        }
    }
}
pub(crate) fn handle_virtual_query(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let address = ctx.engine.read_rcx()?;
    let buffer = ctx.engine.read_rdx()?;
    let length = ctx.engine.read_r8()?;

    if buffer == 0 || length < MEMORY_BASIC_INFORMATION_SIZE {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }

    let mbi = ctx.engine.virtual_query(address);
    let bytes = mbi.to_bytes();
    ctx.engine.mem_write(buffer, &bytes)?;
    ctx.last_error().set_process_last_error(0);
    ctx.finish(MEMORY_BASIC_INFORMATION_SIZE)
}

/// `ERROR_PARTIAL_COPY` — `ReadProcessMemory` stopped at an unmapped page.
const ERROR_PARTIAL_COPY: u32 = 299;
/// `HANDLE` the guest gets from `GetCurrentProcess()`; the one process WIE has.
const CURRENT_PROCESS_PSEUDO_HANDLE: u64 = u64::MAX;
/// `GetCurrentProcessId()`'s value — also accepted as "this process".
const CURRENT_PROCESS_ID: u64 = 0x1234;

/// Handles `KERNEL32.dll!ReadProcessMemory`.
///
/// WIE runs one address space, so reading "process memory" is reading guest
/// memory: copy `n_size` bytes from `base` to `buffer` one page at a time, so a
/// read that walks off a mapping reports the bytes it did copy and fails with
/// `ERROR_PARTIAL_COPY` — the same partial-copy contract Windows gives a
/// debugger. Wine's `dbghelp` reads the PEB, the process parameters and each
/// module's headers this way (the PEB read is fatal, the environment and
/// header reads are best-effort), so the count must be honest.
pub fn handle_read_process_memory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let process = engine.read_rcx()?;
    let base = engine.read_rdx()?;
    let buffer = engine.read_r8()?;
    let size = engine.read_r9()?;
    let read_out = arg(engine, 4)?;

    if process != CURRENT_PROCESS_PSEUDO_HANDLE && process != CURRENT_PROCESS_ID {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    }
    if base == 0 || buffer == 0 || size == 0 {
        if read_out != 0 {
            write_guest_u64(engine, read_out, 0)?;
        }
        ctx.last_error()
            .set_process_last_error(if base == 0 || buffer == 0 {
                ERROR_PARTIAL_COPY
            } else {
                0
            });
        return ctx.finish(u64::from(base != 0 && buffer != 0));
    }

    let mut page = [0_u8; 0x1000];
    let mut copied = 0_u64;
    let mut complete = true;
    while copied < size {
        let source = base.wrapping_add(copied);
        // Never cross a page boundary in one read: the tail of the request may
        // land on an unmapped page and every byte before it still counts.
        let page_room = 0x1000_u64.saturating_sub(source & 0xfff);
        let take = usize::try_from((size - copied).min(page_room)).unwrap_or(0);
        if take == 0 {
            complete = false;
            break;
        }
        let Some(chunk) = page.get_mut(..take) else {
            complete = false;
            break;
        };
        if engine.mem_read(source, chunk).is_err() {
            complete = false;
            break;
        }
        if engine
            .mem_write(buffer.wrapping_add(copied), chunk)
            .is_err()
        {
            complete = false;
            break;
        }
        copied = copied.saturating_add(u64::try_from(take).unwrap_or(0));
    }
    if read_out != 0 {
        write_guest_u64(engine, read_out, copied)?;
    }
    ctx.last_error()
        .set_process_last_error(if complete { 0 } else { ERROR_PARTIAL_COPY });
    ctx.finish(u64::from(complete))
}

/// Handles `KERNEL32.dll!VirtualQueryEx` — `VirtualQuery` against the one
/// process WIE runs, so the process handle is validated and otherwise ignored.
pub(crate) fn handle_virtual_query_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let process = engine.read_rcx()?;
    let address = engine.read_rdx()?;
    let buffer = engine.read_r8()?;
    let length = engine.read_r9()?;

    if process != CURRENT_PROCESS_PSEUDO_HANDLE && process != CURRENT_PROCESS_ID {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    }
    if buffer == 0 || length < MEMORY_BASIC_INFORMATION_SIZE {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let bytes = engine.virtual_query(address).to_bytes();
    engine.mem_write(buffer, &bytes)?;
    ctx.last_error().set_process_last_error(0);
    ctx.finish(MEMORY_BASIC_INFORMATION_SIZE)
}

/// Byte size of the zero-fill chunk `DiscardVirtualMemory` writes, so a large
/// discard does not need one guest-sized host buffer.
const DISCARD_CHUNK: usize = 64 * 1024;

/// Handles `KERNEL32.dll!DiscardVirtualMemory`.
///
/// The Windows contract: the range stays committed and reserved, but its
/// contents are discarded and read back as zeroes, which lets the kernel drop
/// the physical pages behind a buffer whose contents nobody needs. Chromium
/// discards the backing store of large caches with it, so the honest model of
/// "still mapped, reads zero" is a zero-fill of the range: the pages stay
/// readable, no access faults, and a guest that still holds a stale pointer
/// sees the same bytes it would see on Windows.
pub(crate) fn handle_discard_virtual_memory(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let address = engine.read_rcx().context("DiscardVirtualMemory RCX")?;
    let size = engine.read_rdx().context("DiscardVirtualMemory RDX")?;
    let size_usize = usize::try_from(size).context("DiscardVirtualMemory size")?;
    if size_usize == 0 || address == 0 {
        // `ERROR_INVALID_PARAMETER` — the documented refusal.
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(u64::from(ERROR_INVALID_PARAMETER));
    }
    let zeros = [0_u8; DISCARD_CHUNK];
    let mut done = 0_usize;
    while done < size_usize {
        let chunk = (size_usize - done).min(DISCARD_CHUNK);
        let Some(chunk_bytes) = zeros.get(..chunk) else {
            break;
        };
        let offset = u64::try_from(done).context("DiscardVirtualMemory offset")?;
        // `DiscardVirtualMemory` is an advisory hint — Windows may leave pages
        // untouched, and Chromium/PartitionAlloc can pass ranges that straddle
        // guard or read-only pages. Best-effort zero-fill without failing the
        // host handler (propagating an error would kill the calling worker).
        drop(engine.mem_write(address.saturating_add(offset), chunk_bytes));
        done += chunk;
    }
    ctx.last_error().set_process_last_error(0);
    ctx.finish(0)
}
