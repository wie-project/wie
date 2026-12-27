use super::{
    ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_NOT_ENOUGH_MEMORY, HandlerContext, Result,
    WinApiHandlerResult, ret_bool_true, ret_u64, write_guest_u32, write_guest_u64,
};
use crate::win64_args::arg;
use crate::xproc_mem::{self, RemoteMemoryOp};

use anyhow::Context;

/// `MEM_COMMIT` (VirtualAlloc type bit).
const MEM_COMMIT: u32 = 0x1000;
/// `MEM_RESERVE` (VirtualAlloc type bit).
const MEM_RESERVE: u32 = 0x2000;
/// `MEM_RELEASE` (VirtualFree type bit).
const MEM_RELEASE: u32 = 0x8000;
/// `PAGE_READWRITE` (page protection).
const PAGE_READWRITE: u32 = 0x04;
/// The other protections that make a section writable, and so let it extend
/// its file (`winnt.h`).
const PAGE_WRITECOPY: u32 = 0x08;
const PAGE_EXECUTE_READWRITE: u32 = 0x40;
const PAGE_EXECUTE_WRITECOPY: u32 = 0x80;
/// `FILE_MAP_WRITE` (`MapViewOfFile` access bit; `FILE_MAP_ALL_ACCESS` has it).
const FILE_MAP_WRITE: u64 = 0x2;
/// Byte size of `MEMORY_BASIC_INFORMATION` (winnt.h, Win64).
const MEMORY_BASIC_INFORMATION_SIZE: u64 = 48;

/// Answer an in-flight cross-process memory operation, if this dispatch is its
/// re-entry.
///
/// `None` means this is the handler's first entry and the call still has to be
/// validated and routed. `Some(result)` means the runtime already ran the
/// operation against the target session (the engine re-executes the fake-API
/// stop after a control signal, so this is the second pass): the outcome becomes
/// the return value and the last error, and the out-parameters are already
/// written — they belong to the operation, which is why
/// [`RemoteMemoryOp`] carries their VAs.
fn cross_memory_reentry(ctx: &mut HandlerContext<'_>) -> Result<Option<WinApiHandlerResult>> {
    let caller_tid = ctx.state.active_tid();
    let Some(pending) = ctx.state.window_state().take_cross_memory(caller_tid) else {
        return Ok(None);
    };
    let outcome = match pending.result {
        Some(Ok(value)) => {
            ctx.last_error().set_process_last_error(0);
            value
        }
        Some(Err(code)) => {
            ctx.last_error().set_process_last_error(code);
            0
        }
        // The runtime never answered (a teardown raced the request): fail closed
        // rather than report an address no process backs.
        None => {
            ctx.last_error()
                .set_process_last_error(ERROR_INVALID_PARAMETER);
            0
        }
    };
    Ok(Some(ctx.finish(outcome)?))
}

/// Hand `op` to the runtime, which alone can reach the target session's memory.
///
/// Records this thread's write-back slot and returns the control signal; the
/// engine re-executes the fake API and [`cross_memory_reentry`] answers it.
fn defer_cross_memory(
    ctx: &mut HandlerContext<'_>,
    target_pid: u32,
    op: RemoteMemoryOp,
) -> Result<WinApiHandlerResult> {
    let caller_tid = ctx.state.active_tid();
    if !ctx.state.window_state().begin_cross_memory(caller_tid) {
        // A second request on the same thread would collide with a slot the
        // first re-entry is about to read.
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    Err(crate::WinApiControlSignal::CrossProcessMemoryRequested { target_pid, op }.into())
}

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

    // A writable section larger than its file extends the file, zero-filled,
    // as `NtCreateSection` does. Chromium's disk cache maps the 8 KiB block
    // header over a block file that may still be empty and relies on it.
    let writable = fl_protect
        & (PAGE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY)
        != 0;
    if writable && size > file_size {
        if crate::kernel32::file_io::resize_open_file(ctx, file_handle, size)? == 0 {
            return ret_u64(&mut *ctx.engine, 0, "CreateFileMappingW");
        }
    }
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;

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
    let desired_access = engine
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
    map_view_of_file(
        ctx,
        mapping_handle,
        desired_access,
        offset_high,
        offset_low,
        num_bytes,
    )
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
    let desired_access = engine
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
    map_view_of_file(
        ctx,
        mapping_handle,
        desired_access,
        offset_high,
        offset_low,
        num_bytes,
    )
}

/// Shared `MapViewOfFile`/`MapViewOfFileEx` body: copy the mapping's bytes at
/// `offset_high:offset_low` into a fresh guest region and return its VA.
fn map_view_of_file(
    ctx: &mut HandlerContext<'_>,
    mapping_handle: u64,
    desired_access: u64,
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
    // Only a view mapped for writing has changes to find later: the others keep
    // no second copy (`FILE_MAP_COPY` changes stay private to the view).
    let snapshot = (desired_access & FILE_MAP_WRITE != 0).then(|| slice.to_vec());
    crate::kernel32::file_io::coherence::register_view(
        state,
        va,
        &mapping.guest_path,
        offset,
        view_len,
        snapshot,
    );
    state.process.last_error = 0;
    tracing::info!(mapping_handle, va, view_len, "MapViewOfFile");
    ret_u64(engine, va, "MapViewOfFile")
}

/// Handles `KERNEL32.dll!UnmapViewOfFile`.
///
/// Frees the guest region `MapViewOfFile` returned. A view of a *file* is a
/// private guest copy, so the bytes the guest changed in it are written back to
/// the file first (Windows' lazy writer would persist them). A named-section
/// view is the section's own pages (see
/// [`crate::kernel32::ipc::try_map_section_view`]) and needs nothing. Best-effort:
/// an unknown base address is not an error (the guest-visible return is always
/// TRUE).
pub fn handle_unmap_view_of_file(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let base = engine
        .read_rcx()
        .context("failed to read RCX for UnmapViewOfFile")?;
    if state.file_io.file_views.contains_key(&base) {
        crate::kernel32::file_io::coherence::write_back_view(engine, state, base)?;
        state.file_io.file_views.remove(&base);
    }
    let _unused = engine.virtual_free(base, 0, MEM_RELEASE);
    ret_bool_true(engine, "UnmapViewOfFile")
}

/// Handles `KERNEL32.dll!FlushViewOfFile(lpBaseAddress, dwNumberOfBytesToFlush)`.
///
/// Writes the guest's changes in the file view containing `lpBaseAddress` back
/// to the file. The whole view is flushed, not just the requested range: only
/// changed bytes are written, so the extra range costs a compare and nothing
/// else. An address in no file view (a named-section view, whose pages are
/// already shared) has nothing to flush and succeeds, as on Windows.
pub fn handle_flush_view_of_file(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let address = engine
        .read_rcx()
        .context("failed to read RCX for FlushViewOfFile")?;
    if let Some(view) = crate::kernel32::file_io::coherence::view_containing(state, address) {
        crate::kernel32::file_io::coherence::write_back_view(engine, state, view)?;
    }
    state.process.last_error = 0;
    ret_bool_true(engine, "FlushViewOfFile")
}
pub(crate) fn handle_virtual_alloc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let addr = ctx.engine.read_rcx()?;
    let size = ctx.engine.read_rdx()?;
    let alloc_type = u32::try_from(ctx.engine.read_r8()? & 0xffff_ffff).unwrap_or(0);
    let protect = u32::try_from(ctx.engine.read_r9()? & 0xffff_ffff).unwrap_or(0);
    virtual_alloc_local(ctx, addr, size, alloc_type, protect)
}

/// Handles `KERNEL32.dll!VirtualAllocEx` — `VirtualAlloc` in `hProcess`.
///
/// The sandbox broker of a multi-process guest allocates in its child to write
/// the interception data the child reads before it executes a byte: the child
/// must see the allocation in ITS address space, so a same-process shortcut
/// would hand it an address it cannot read. `hProcess` therefore decides the
/// path: the caller (pseudo-handle, own pid, own handle) is the local body
/// below, any other live session is deferred to the runtime
/// ([`crate::xproc_mem::RemoteMemoryOp::Alloc`]), a dead or unknown one is
/// `ERROR_INVALID_HANDLE`.
pub(crate) fn handle_virtual_alloc_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    if let Some(reentry) = cross_memory_reentry(ctx)? {
        return Ok(reentry);
    }
    let engine = &mut *ctx.engine;
    let process = engine.read_rcx()?;
    let addr = engine.read_rdx()?;
    let size = engine.read_r8()?;
    let alloc_type = u32::try_from(engine.read_r9()? & 0xffff_ffff).unwrap_or(0);
    let protect = u32::try_from(arg(engine, 4)? & 0xffff_ffff).unwrap_or(0);

    let own_pid = ctx.state.process.process_id;
    let target = match xproc_mem::process_pid(ctx.state, process) {
        Ok(pid) => pid,
        Err(code) => {
            ctx.last_error().set_process_last_error(code);
            return ctx.finish(0);
        }
    };
    if target != own_pid {
        let op = match usize::try_from(size) {
            Ok(size) => RemoteMemoryOp::Alloc {
                addr,
                size,
                alloc_type,
                protect,
            },
            Err(_) => {
                ctx.last_error()
                    .set_process_last_error(ERROR_INVALID_PARAMETER);
                return ctx.finish(0);
            }
        };
        return defer_cross_memory(ctx, target, op);
    }
    virtual_alloc_local(ctx, addr, size, alloc_type, protect)
}

/// `VirtualAlloc`'s body in THIS address space.
///
/// Shared with `VirtualAllocEx`'s own-process path — `VirtualAllocEx
/// (GetCurrentProcess(), …)` is documented to be the same call.
fn virtual_alloc_local(
    ctx: &mut HandlerContext<'_>,
    addr: u64,
    size: u64,
    alloc_type: u32,
    protect: u32,
) -> Result<WinApiHandlerResult> {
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
    virtual_free_local(ctx, addr, size, free_type)
}

/// Handles `KERNEL32.dll!VirtualFreeEx` — `VirtualFree` in `hProcess`.
///
/// The mirror of `VirtualAllocEx`: the range was reserved in the target's
/// address space, so releasing it in the caller's would leave the target's
/// region allocated forever (and the caller's allocator confused by a base it
/// never handed out).
pub(crate) fn handle_virtual_free_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    if let Some(reentry) = cross_memory_reentry(ctx)? {
        return Ok(reentry);
    }
    let engine = &mut *ctx.engine;
    let process = engine.read_rcx()?;
    let addr = engine.read_rdx()?;
    let size = engine.read_r8()?;
    let free_type = u32::try_from(engine.read_r9()? & 0xffff_ffff).unwrap_or(0);

    let own_pid = ctx.state.process.process_id;
    let target = match xproc_mem::process_pid(ctx.state, process) {
        Ok(pid) => pid,
        Err(code) => {
            ctx.last_error().set_process_last_error(code);
            return ctx.finish(0);
        }
    };
    if target != own_pid {
        // `MEM_RELEASE` requires `dwSize == 0`; the target's allocator is the
        // one that enforces it, so the size goes over as the guest stated it.
        let op = match usize::try_from(size) {
            Ok(size) => RemoteMemoryOp::Free {
                addr,
                size,
                free_type,
            },
            Err(_) => {
                ctx.last_error()
                    .set_process_last_error(ERROR_INVALID_PARAMETER);
                return ctx.finish(0);
            }
        };
        return defer_cross_memory(ctx, target, op);
    }
    virtual_free_local(ctx, addr, size, free_type)
}

/// `VirtualFree`'s body in THIS address space.
fn virtual_free_local(
    ctx: &mut HandlerContext<'_>,
    addr: u64,
    size: u64,
    free_type: u32,
) -> Result<WinApiHandlerResult> {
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
    virtual_protect_local(ctx, addr, size, new_protect, old_prot)
}

/// Handles `KERNEL32.dll!VirtualProtectEx` — `VirtualProtect` in `hProcess`.
///
/// `lpflOldProtect` is an out-pointer in the CALLER while the range is the
/// TARGET's, which is exactly why the operation type carries both: the
/// cross-process path writes the old protection into this process's buffer
/// after the target's pages changed.
pub(crate) fn handle_virtual_protect_ex(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    if let Some(reentry) = cross_memory_reentry(ctx)? {
        return Ok(reentry);
    }
    let engine = &mut *ctx.engine;
    let process = engine.read_rcx()?;
    let addr = engine.read_rdx()?;
    let size = engine.read_r8()?;
    let new_protect = u32::try_from(engine.read_r9()? & 0xffff_ffff).unwrap_or(0);
    let old_prot = arg(engine, 4)?;

    // Microsoft Learn: if lpflOldProtect is NULL or invalid, the function
    // fails — either process.
    if old_prot == 0 {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let own_pid = ctx.state.process.process_id;
    let target = match xproc_mem::process_pid(ctx.state, process) {
        Ok(pid) => pid,
        Err(code) => {
            ctx.last_error().set_process_last_error(code);
            return ctx.finish(0);
        }
    };
    if target != own_pid {
        let op = match usize::try_from(size) {
            Ok(size) => RemoteMemoryOp::Protect {
                addr,
                size,
                new_protect,
                old_protect_va: old_prot,
            },
            Err(_) => {
                ctx.last_error()
                    .set_process_last_error(ERROR_INVALID_PARAMETER);
                return ctx.finish(0);
            }
        };
        return defer_cross_memory(ctx, target, op);
    }
    virtual_protect_local(ctx, addr, size, new_protect, old_prot)
}

/// `VirtualProtect`'s body in THIS address space.
///
/// Both callers validate `lpflOldProtect` first: Microsoft Learn says a NULL
/// or invalid `lpflOldProtect` fails the call, and that refusal has to come
/// before the cross-process path hands the range to another session.
fn virtual_protect_local(
    ctx: &mut HandlerContext<'_>,
    addr: u64,
    size: u64,
    new_protect: u32,
    old_prot: u64,
) -> Result<WinApiHandlerResult> {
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
    virtual_query_local(ctx, address, buffer, length)
}

/// `VirtualQuery`'s body: describe one page into `buffer`, in THIS address
/// space.
///
/// Shared with `VirtualQueryEx`'s own-process path. Note which side each
/// address is on for the cross-process caller: the QUERY is the target's, the
/// BUFFER is always the caller's.
fn virtual_query_local(
    ctx: &mut HandlerContext<'_>,
    address: u64,
    buffer: u64,
    length: u64,
) -> Result<WinApiHandlerResult> {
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

/// `ERROR_PARTIAL_COPY` — `ReadProcessMemory`/`WriteProcessMemory` stopped at
/// an unmapped page.
const ERROR_PARTIAL_COPY: u32 = 299;

/// Handles `KERNEL32.dll!ReadProcessMemory`.
///
/// Reading "process memory" is reading guest memory: copy `n_size` bytes from
/// `base` to `buffer` one page at a time, so a read that walks off a mapping
/// reports the bytes it did copy and fails with `ERROR_PARTIAL_COPY` — the same
/// partial-copy contract Windows gives a debugger. Wine's `dbghelp` reads the
/// PEB, the process parameters and each module's headers this way (the PEB read
/// is fatal, the environment and header reads are best-effort), so the count
/// must be honest.
///
/// `hProcess` selects the address space: this process (pseudo-handle, own pid,
/// own handle) is the local copy below, another live session is deferred to the
/// runtime — a sandbox broker reading its child's interception buffer needs the
/// CHILD's bytes, which a local read would never produce.
pub fn handle_read_process_memory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    if let Some(reentry) = cross_memory_reentry(ctx)? {
        return Ok(reentry);
    }
    let engine = &mut *ctx.engine;
    let process = engine.read_rcx()?;
    let base = engine.read_rdx()?;
    let buffer = engine.read_r8()?;
    let size = engine.read_r9()?;
    let read_out = arg(engine, 4)?;

    let own_pid = ctx.state.process.process_id;
    let target = match xproc_mem::process_pid(ctx.state, process) {
        Ok(pid) => pid,
        Err(code) => {
            ctx.last_error().set_process_last_error(code);
            return ctx.finish(0);
        }
    };
    if target != own_pid {
        return defer_cross_memory(
            ctx,
            target,
            RemoteMemoryOp::Read {
                base,
                buffer,
                size,
                read_va: read_out,
            },
        );
    }
    read_process_memory_local(ctx, base, buffer, size, read_out)
}

/// `ReadProcessMemory`'s body in THIS address space.
fn read_process_memory_local(
    ctx: &mut HandlerContext<'_>,
    base: u64,
    buffer: u64,
    size: u64,
    read_out: u64,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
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

/// Handles `KERNEL32.dll!WriteProcessMemory`.
///
/// `ReadProcessMemory`'s mirror, and the one that matters most for a sandboxed
/// guest: the broker writes the child's interception data (and later its
/// patched return values) into the CHILD's address space, and a local write
/// would land in the broker's own pages — the child would then read zeroes
/// where a jump table should be.
pub fn handle_write_process_memory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    if let Some(reentry) = cross_memory_reentry(ctx)? {
        return Ok(reentry);
    }
    let engine = &mut *ctx.engine;
    let process = engine.read_rcx()?;
    let base = engine.read_rdx()?;
    let buffer = engine.read_r8()?;
    let size = engine.read_r9()?;
    let written_out = arg(engine, 4)?;

    let own_pid = ctx.state.process.process_id;
    let target = match xproc_mem::process_pid(ctx.state, process) {
        Ok(pid) => pid,
        Err(code) => {
            ctx.last_error().set_process_last_error(code);
            return ctx.finish(0);
        }
    };
    if target != own_pid {
        return defer_cross_memory(
            ctx,
            target,
            RemoteMemoryOp::Write {
                base,
                buffer,
                size,
                written_va: written_out,
            },
        );
    }
    write_process_memory_local(ctx, base, buffer, size, written_out)
}

/// `WriteProcessMemory`'s body in THIS address space.
fn write_process_memory_local(
    ctx: &mut HandlerContext<'_>,
    base: u64,
    buffer: u64,
    size: u64,
    written_out: u64,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    // An unreadable source is what the guest asked to write; Windows reports it
    // as a partial copy after writing what it could, never as a crash.
    if base == 0 || buffer == 0 {
        if written_out != 0 {
            write_guest_u64(engine, written_out, 0)?;
        }
        ctx.last_error().set_process_last_error(ERROR_PARTIAL_COPY);
        return ctx.finish(0);
    }
    if size == 0 {
        if written_out != 0 {
            write_guest_u64(engine, written_out, 0)?;
        }
        ctx.last_error().set_process_last_error(0);
        return ctx.finish(1);
    }

    let mut page = [0_u8; 0x1000];
    let mut copied = 0_u64;
    let mut complete = true;
    while copied < size {
        let source = buffer.wrapping_add(copied);
        // Same one-page-at-a-time rule as the read: a write that walks off a
        // mapping has already committed the pages before the hole.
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
        if engine.mem_write(base.wrapping_add(copied), chunk).is_err() {
            complete = false;
            break;
        }
        copied = copied.saturating_add(u64::try_from(take).unwrap_or(0));
    }
    if written_out != 0 {
        write_guest_u64(engine, written_out, copied)?;
    }
    ctx.last_error()
        .set_process_last_error(if complete { 0 } else { ERROR_PARTIAL_COPY });
    ctx.finish(u64::from(complete))
}

/// Handles `KERNEL32.dll!PrefetchVirtualMemory`.
///
/// Advisory on Windows: it asks the memory manager to pull a list of ranges
/// into the process's working set, and a `TRUE` means "the request was
/// understood", not "the pages are resident". So the honest model is a no-op —
/// WIE's guest pages are host pages that fault in the same way — with the
/// argument checks Windows performs:
///
/// * `NumberOfEntries == 0` is a failure (`ERROR_INVALID_PARAMETER`);
/// * a non-`NULL` `NumberOfEntries` needs a `VirtualAddresses` array, and the
///   array's byte size must not overflow;
/// * `Flags` must be `0` (no flag is defined).
///
/// `hProcess` is validated against the live sessions (a dead one is
/// `ERROR_INVALID_HANDLE`) but never reached into: prefetching another
/// process's pages is a hint the target does not observe.
pub(crate) fn handle_prefetch_virtual_memory(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let process = engine.read_rcx()?;
    let entries = engine.read_rdx()?;
    let addresses = engine.read_r8()?;
    let flags = u32::try_from(engine.read_r9()? & 0xffff_ffff).unwrap_or(0);

    if xproc_mem::process_pid(ctx.state, process).is_err() {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    }
    // `WIN32_MEMORY_RANGE_ENTRY` is (PVOID VirtualAddress, SIZE_T NumberOfBytes)
    // — 16 bytes on x64. The array has to exist and its size has to fit.
    if entries == 0
        || addresses == 0
        || flags != 0
        || entries.checked_mul(WIN32_MEMORY_RANGE_ENTRY_SIZE).is_none()
    {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    ctx.last_error().set_process_last_error(0);
    ctx.finish(1)
}

/// Byte size of `WIN32_MEMORY_RANGE_ENTRY` (winnt.h, Win64).
const WIN32_MEMORY_RANGE_ENTRY_SIZE: u64 = 16;

/// Handles `KERNEL32.dll!VirtualQueryEx` — `VirtualQuery` against the one
/// process WIE runs, so the process handle is validated and otherwise ignored.
pub(crate) fn handle_virtual_query_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    if let Some(reentry) = cross_memory_reentry(ctx)? {
        return Ok(reentry);
    }
    let engine = &mut *ctx.engine;
    let process = engine.read_rcx()?;
    let address = engine.read_rdx()?;
    let buffer = engine.read_r8()?;
    let length = engine.read_r9()?;

    if buffer == 0 || length < MEMORY_BASIC_INFORMATION_SIZE {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let own_pid = ctx.state.process.process_id;
    let target = match xproc_mem::process_pid(ctx.state, process) {
        Ok(pid) => pid,
        Err(code) => {
            ctx.last_error().set_process_last_error(code);
            return ctx.finish(0);
        }
    };
    if target != own_pid {
        return defer_cross_memory(
            ctx,
            target,
            RemoteMemoryOp::Query {
                addr: address,
                info_va: buffer,
            },
        );
    }
    virtual_query_local(ctx, address, buffer, length)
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
