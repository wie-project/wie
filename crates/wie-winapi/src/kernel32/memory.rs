use super::{
    ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_NOT_ENOUGH_MEMORY, HandlerContext, Result,
    WinApiHandlerResult, ret_bool_true, ret_u64, write_guest_u32, write_guest_u64,
};
use crate::image_file::FileVersion;
use crate::state::{Answer, FreeHandler};
use crate::win64_args::arg;
use crate::xproc_mem::{self, RemoteMemoryOp};

use anyhow::Context;
use std::sync::{Arc, Mutex, PoisonError, Weak};

/// `MEM_COMMIT` (VirtualAlloc type bit).
const MEM_COMMIT: u32 = 0x1000;
/// `MEM_RESERVE` (VirtualAlloc type bit).
const MEM_RESERVE: u32 = 0x2000;
/// `MEM_RELEASE` (VirtualFree type bit).
const MEM_RELEASE: u32 = 0x8000;
/// `PAGE_READWRITE` (page protection).
const PAGE_READWRITE: u32 = 0x04;
const PAGE_READONLY: u32 = 0x02;
/// The other protections that make a section writable, and so let it extend
/// its file (`winnt.h`).
const PAGE_WRITECOPY: u32 = 0x08;
const PAGE_EXECUTE_READWRITE: u32 = 0x40;
const PAGE_EXECUTE_WRITECOPY: u32 = 0x80;
/// `FILE_MAP_COPY`: the view is written, but only for itself.
const FILE_MAP_COPY: u64 = 0x1;
/// `FILE_MAP_WRITE` (`MapViewOfFile` access bit; `FILE_MAP_ALL_ACCESS` has it).
const FILE_MAP_WRITE: u64 = 0x2;
/// `ERROR_MAPPED_ALIGNMENT`: a view's base is not at a 64 KiB boundary.
const ERROR_MAPPED_ALIGNMENT: u32 = 1132;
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

/// Run `op` in the process `process` names, or `None` when that is this one.
///
/// The answer's `return_value` is the Win32 one: 0 is a failure whose code is
/// the last error.
pub(crate) fn in_other_process(
    ctx: &mut HandlerContext<'_>,
    process: u64,
    op: RemoteMemoryOp,
) -> Result<Option<WinApiHandlerResult>> {
    if let Some(reentry) = cross_memory_reentry(ctx)? {
        return Ok(Some(reentry));
    }
    match xproc_mem::process_pid(ctx.state, process) {
        Ok(pid) if pid == ctx.state.process.process_id => Ok(None),
        Ok(pid) => defer_cross_memory(ctx, pid, op).map(Some),
        Err(code) => {
            ctx.last_error().set_process_last_error(code);
            ctx.finish(0).map(Some)
        }
    }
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
    let Some(open_file) = state.kernel.sync.file(file_handle) else {
        state.process.last_error = ERROR_INVALID_HANDLE;
        tracing::warn!(
            file_handle,
            "CreateFileMappingW: handle is not an open file"
        );
        return ret_u64(engine, 0, "CreateFileMappingW");
    };
    let guest_path = open_file.path.to_string();
    let file = open_file.file.clone();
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

    let (handle, _mapping) = state
        .kernel
        .sync
        .register_file_mapping(guest_path, file, size);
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
    let view = map_view_of_file(
        ctx,
        mapping_handle,
        desired_access,
        offset_high,
        offset_low,
        num_bytes,
        0,
    )?;
    ctx.finish(view)
}

/// Handles `KERNEL32.dll!MapViewOfFileEx`.
///
/// The same view as [`handle_map_view_of_file`], at `lpBaseAddress` if that is
/// not NULL. No view elsewhere if the address is taken, as on Windows: an
/// emulator maps one section at several distances from its base.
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
    let base = arg(engine, 5).context("failed to read lpBaseAddress for MapViewOfFileEx")?;
    let view = map_view_of_file(
        ctx,
        mapping_handle,
        desired_access,
        offset_high,
        offset_low,
        num_bytes,
        base,
    )?;
    ctx.finish(view)
}

/// Shared `MapViewOfFile`/`MapViewOfFileEx` body: copy the mapping's bytes at
/// `offset_high:offset_low` into a guest region, at `base` if that is not 0, and
/// return its VA, or 0 with the last error set.
pub(crate) fn map_view_of_file(
    ctx: &mut HandlerContext<'_>,
    mapping_handle: u64,
    desired_access: u64,
    offset_high: u64,
    offset_low: u64,
    num_bytes: u64,
    base: u64,
) -> Result<u64> {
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
            base,
        )?
        else {
            state.process.last_error = ERROR_INVALID_HANDLE;
            return Ok(0);
        };
        return Ok(view);
    }

    let Some(crate::KernelObject::FileMapping(mapping)) =
        state.kernel.sync.object(mapping_handle).cloned()
    else {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return Ok(0);
    };

    // The view shows the file as it is now, not as it was when the mapping was
    // created. A virtual file has only its bytes to show.
    let bytes = match &mapping.file {
        Some(_) => Vec::new(),
        None => crate::kernel32::resolve_guest_file_bytes(state, &mapping.guest_path)
            .unwrap_or_default(),
    };
    let file_len = match &mapping.file {
        Some(file) => file.metadata().map_or(0, |meta| meta.len()),
        None => u64::try_from(bytes.len()).unwrap_or(0),
    };
    if offset > file_len {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        return Ok(0);
    }
    let view_len = if num_bytes == 0 {
        file_len - offset
    } else {
        num_bytes.min(file_len - offset)
    };
    let view_len_usize = usize::try_from(view_len).unwrap_or(0);
    if view_len_usize == 0 {
        state.process.last_error = ERROR_NOT_ENOUGH_MEMORY;
        return Ok(0);
    }

    // A view nobody can write is one copy for every process that maps it.
    if view_len >= wie_cpu::GUEST_ALLOC_GRANULARITY
        && desired_access & (FILE_MAP_WRITE | FILE_MAP_COPY) == 0
        && let Some(file) = &mapping.file
        && let Some(pages) = shared_file_pages(file, offset, view_len_usize)
    {
        let va = match engine.map_shared(base, &pages, 0, view_len_usize, PAGE_READONLY) {
            Ok(va) => va,
            Err(error) => {
                state.process.last_error = memory_error(&error);
                return Ok(0);
            }
        };
        crate::kernel32::file_io::coherence::register_view(
            state,
            va,
            &mapping.guest_path,
            offset,
            view_len,
            crate::state::ViewBytes::Shared(pages),
        );
        state.process.last_error = 0;
        tracing::info!(mapping_handle, va, view_len, "MapViewOfFile, shared");
        return Ok(va);
    }

    // Allocate a private guest region and copy the file's bytes into it.
    if !base.is_multiple_of(wie_cpu::GUEST_ALLOC_GRANULARITY) {
        state.process.last_error = ERROR_MAPPED_ALIGNMENT;
        return Ok(0);
    }
    let va = match engine.virtual_alloc(
        base,
        view_len_usize,
        MEM_RESERVE | MEM_COMMIT,
        PAGE_READWRITE,
    ) {
        Ok(va) => va,
        Err(error) => {
            state.process.last_error = memory_error(&error);
            return Ok(0);
        }
    };
    let read = match (&mapping.file, engine.host_slice_mut(va, view_len_usize)) {
        (Some(file), Some(view)) => crate::vfs::read_file_at(file, offset, view),
        (Some(file), None) => {
            let mut copy = vec![0_u8; view_len_usize];
            let read = crate::vfs::read_file_at(file, offset, &mut copy);
            engine.mem_write(va, &copy)?;
            read
        }
        (None, _) => {
            let start = usize::try_from(offset).unwrap_or(usize::MAX);
            engine
                .mem_write(
                    va,
                    bytes
                        .get(start..)
                        .unwrap_or_default()
                        .get(..view_len_usize)
                        .unwrap_or_default(),
                )
                .context("failed to copy mapped file bytes into guest memory")?;
            Ok(view_len_usize)
        }
    };
    if let Err(error) = read {
        tracing::warn!(path = %mapping.guest_path, %error, "MapViewOfFile could not read the file");
        let _unused = engine.virtual_free(va, 0, MEM_RELEASE);
        state.process.last_error = crate::kernel32::ERROR_READ_FAULT;
        return Ok(0);
    }
    // Only a view mapped for writing has changes to find later: the others keep
    // no second copy (`FILE_MAP_COPY` changes stay private to the view).
    let snapshot = if desired_access & FILE_MAP_WRITE != 0 {
        let mut snapshot = vec![0_u8; view_len_usize];
        engine.mem_read(va, &mut snapshot)?;
        crate::state::ViewBytes::Written(snapshot)
    } else {
        crate::state::ViewBytes::Private
    };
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
    Ok(va)
}

/// The `len` bytes of `file` at `offset`, in pages every guest process maps: an
/// Electron app has seven that each map 17 MB of the same resources.
///
/// `None` when they cannot be read. A file that changed has other pages.
fn shared_file_pages(
    file: &std::fs::File,
    offset: u64,
    len: usize,
) -> Option<Arc<wie_cpu::SharedPages>> {
    type Part = (FileVersion, u64, usize);
    static MAPPED: Mutex<Vec<(Part, Weak<wie_cpu::SharedPages>)>> = Mutex::new(Vec::new());
    let part = (FileVersion::of(file).ok()?, offset, len);
    // Held while the file is read: whoever waits wants the same bytes.
    let mut mapped = MAPPED.lock().unwrap_or_else(PoisonError::into_inner);
    mapped.retain(|(_, pages)| pages.strong_count() > 0);
    let known = mapped.iter().find(|(known, _)| *known == part);
    if let Some(pages) = known.and_then(|(_, pages)| pages.upgrade()) {
        return Some(pages);
    }
    let pages = wie_cpu::SharedPages::new(len).ok()?;
    let mut chunk = vec![0_u8; len.min(1 << 20)];
    let mut done = 0;
    while done < len {
        let chunk = chunk.get_mut(..(len - done).min(1 << 20))?;
        let at = u64::try_from(done).ok()?;
        let read = crate::vfs::read_file_at(file, offset + at, chunk).ok()?;
        // The file may have shrunk since its length was asked for.
        chunk.get_mut(read..)?.fill(0);
        pages.write(at, chunk);
        done += chunk.len();
    }
    mapped.push((part, Arc::downgrade(&pages)));
    Some(pages)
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
    unmap_view_of_file(engine, state, base)?;
    ret_bool_true(engine, "UnmapViewOfFile")
}

/// Release the view at `base`, writing the guest's changes back first.
pub(crate) fn unmap_view_of_file(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut crate::WinApiState,
    base: u64,
) -> Result<()> {
    if state.file_io.file_views.contains_key(&base) {
        crate::kernel32::file_io::coherence::write_back_view(engine, state, base)?;
        state.file_io.file_views.remove(&base);
    }
    let _unused = engine.virtual_free(base, 0, MEM_RELEASE);
    Ok(())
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
/// The memory calls that need only guest memory (see [`FreeHandler`]).
pub(crate) fn free_handler(name: &str) -> Option<FreeHandler> {
    const HANDLERS: &[(&str, FreeHandler)] = &[
        ("VirtualAlloc", virtual_alloc),
        ("VirtualFree", virtual_free),
        ("VirtualProtect", virtual_protect),
        ("VirtualQuery", virtual_query),
        ("DiscardVirtualMemory", discard_virtual_memory),
    ];
    HANDLERS
        .iter()
        .find(|(known, _)| known.eq_ignore_ascii_case(name))
        .map(|&(_, handler)| handler)
}
/// Handles `KERNEL32.dll!VirtualAlloc`.
fn virtual_alloc(engine: &mut dyn wie_cpu::CpuEngine) -> Result<Answer> {
    let addr = engine.read_rcx()?;
    let size = engine.read_rdx()?;
    let alloc_type = u32::try_from(engine.read_r8()? & 0xffff_ffff).unwrap_or(0);
    let protect = u32::try_from(engine.read_r9()? & 0xffff_ffff).unwrap_or(0);
    Ok(virtual_alloc_local(engine, addr, size, alloc_type, protect))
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
    let answer = virtual_alloc_local(ctx.engine, addr, size, alloc_type, protect);
    ctx.answer(answer)
}

/// `VirtualAlloc`'s body in THIS address space.
///
/// Shared with `VirtualAllocEx`'s own-process path — `VirtualAllocEx
/// (GetCurrentProcess(), …)` is documented to be the same call.
fn virtual_alloc_local(
    engine: &mut dyn wie_cpu::CpuEngine,
    addr: u64,
    size: u64,
    alloc_type: u32,
    protect: u32,
) -> Answer {
    let Some(size_usize) = usize::try_from(size)
        .ok()
        .filter(|&size| size != usize::MAX)
    else {
        return refused(ERROR_INVALID_PARAMETER);
    };
    match engine.virtual_alloc(addr, size_usize, alloc_type, protect) {
        Ok(base) => {
            tracing::debug!(addr, size, alloc_type, protect, base, "VirtualAlloc ok");
            done(base)
        }
        Err(error) => {
            tracing::debug!(addr, size, alloc_type, protect, %error, "VirtualAlloc failed");
            refused(memory_error(&error))
        }
    }
}

/// The call failed with `error`, and answers 0.
fn refused(error: u32) -> Answer {
    Answer {
        value: 0,
        last_error: Some(error),
    }
}

/// The call succeeded with `value`.
fn done(value: u64) -> Answer {
    Answer {
        value,
        last_error: Some(0),
    }
}

pub(super) fn memory_error(error: &wie_cpu::CpuError) -> u32 {
    wie_cpu::win32_from_cpu_error(error).unwrap_or(ERROR_INVALID_PARAMETER)
}

/// Handles `KERNEL32.dll!VirtualFree`.
fn virtual_free(engine: &mut dyn wie_cpu::CpuEngine) -> Result<Answer> {
    let addr = engine.read_rcx()?;
    let size = engine.read_rdx()?;
    let free_type = u32::try_from(engine.read_r8()? & 0xffff_ffff).unwrap_or(0);
    Ok(virtual_free_local(engine, addr, size, free_type))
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
    let answer = virtual_free_local(ctx.engine, addr, size, free_type);
    ctx.answer(answer)
}

/// `VirtualFree`'s body in THIS address space.
fn virtual_free_local(
    engine: &mut dyn wie_cpu::CpuEngine,
    addr: u64,
    size: u64,
    free_type: u32,
) -> Answer {
    let Some(size_usize) = usize::try_from(size)
        .ok()
        .filter(|&size| size != usize::MAX)
    else {
        return refused(ERROR_INVALID_PARAMETER);
    };
    match engine.virtual_free(addr, size_usize, free_type) {
        Ok(()) => done(1),
        Err(error) => refused(memory_error(&error)),
    }
}
/// Handles `KERNEL32.dll!VirtualProtect`.
fn virtual_protect(engine: &mut dyn wie_cpu::CpuEngine) -> Result<Answer> {
    let addr = engine.read_rcx()?;
    let size = engine.read_rdx()?;
    let new_protect = u32::try_from(engine.read_r8()? & 0xffff_ffff).unwrap_or(0);
    let old_prot = engine.read_r9()?;
    // Microsoft Learn: if lpflOldProtect is NULL or invalid, the function fails.
    if old_prot == 0 {
        return Ok(refused(ERROR_INVALID_PARAMETER));
    }
    virtual_protect_local(engine, addr, size, new_protect, old_prot)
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
    let answer = virtual_protect_local(ctx.engine, addr, size, new_protect, old_prot)?;
    ctx.answer(answer)
}

/// `VirtualProtect`'s body in THIS address space.
///
/// Both callers validate `lpflOldProtect` first: Microsoft Learn says a NULL
/// or invalid `lpflOldProtect` fails the call, and that refusal has to come
/// before the cross-process path hands the range to another session.
fn virtual_protect_local(
    engine: &mut dyn wie_cpu::CpuEngine,
    addr: u64,
    size: u64,
    new_protect: u32,
    old_prot: u64,
) -> Result<Answer> {
    let size_usize = usize::try_from(size).unwrap_or(usize::MAX);
    if size_usize == 0 || size_usize == usize::MAX {
        return Ok(refused(ERROR_INVALID_PARAMETER));
    }
    Ok(
        match engine.virtual_protect(addr, size_usize, new_protect) {
            Ok(old) => {
                write_guest_u32(engine, old_prot, old)?;
                done(1)
            }
            Err(error) => refused(memory_error(&error)),
        },
    )
}
fn virtual_query(engine: &mut dyn wie_cpu::CpuEngine) -> Result<Answer> {
    let address = engine.read_rcx()?;
    let buffer = engine.read_rdx()?;
    let length = engine.read_r8()?;
    virtual_query_local(engine, address, buffer, length)
}

/// `VirtualQuery`'s body: describe one page into `buffer`, in THIS address
/// space.
///
/// Shared with `VirtualQueryEx`'s own-process path. Note which side each
/// address is on for the cross-process caller: the QUERY is the target's, the
/// BUFFER is always the caller's.
fn virtual_query_local(
    engine: &mut dyn wie_cpu::CpuEngine,
    address: u64,
    buffer: u64,
    length: u64,
) -> Result<Answer> {
    if buffer == 0 || length < MEMORY_BASIC_INFORMATION_SIZE {
        return Ok(refused(ERROR_INVALID_PARAMETER));
    }
    let bytes = engine.virtual_query(address).to_bytes();
    engine.mem_write(buffer, &bytes)?;
    Ok(done(MEMORY_BASIC_INFORMATION_SIZE))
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
    let answer = virtual_query_local(ctx.engine, address, buffer, length)?;
    ctx.answer(answer)
}

/// Handles `KERNEL32.dll!DiscardVirtualMemory`.
///
/// The range stays committed, and its contents are undefined until the guest
/// writes them, as on Windows. Chromium discards the backing store of large
/// caches with it.
fn discard_virtual_memory(engine: &mut dyn wie_cpu::CpuEngine) -> Result<Answer> {
    let address = engine.read_rcx()?;
    let size = usize::try_from(engine.read_rdx()?).unwrap_or(0);
    if size == 0 || address == 0 {
        // The error is the return value too.
        return Ok(Answer {
            value: u64::from(ERROR_INVALID_PARAMETER),
            last_error: Some(ERROR_INVALID_PARAMETER),
        });
    }
    // Only advice, and PartitionAlloc can name a range with guard or read-only
    // pages in it: what cannot be discarded as one span keeps its contents.
    if !engine.mem_discard(address, size) {
        tracing::debug!(address, size, "DiscardVirtualMemory left the range alone");
    }
    Ok(done(0))
}

#[cfg(test)]
mod tests {
    use super::shared_file_pages;
    use std::sync::Arc;

    #[test]
    fn equal_parts_of_an_unchanged_file_share_their_pages() {
        let path = std::env::temp_dir().join(format!("wie-shared-view-{}", std::process::id()));
        let bytes: Vec<u8> = (0..0x2_0000_u32).map(|at| (at / 7) as u8).collect();
        std::fs::write(&path, &bytes).expect("write");
        let open = || std::fs::File::open(&path).expect("open");

        let first = shared_file_pages(&open(), 0x1_0000, 0x8000).expect("pages");
        assert!(first.read(0, 0x8000) == bytes[0x1_0000..0x1_8000]);
        let again = shared_file_pages(&open(), 0x1_0000, 0x8000).expect("pages");
        assert!(Arc::ptr_eq(&first, &again));
        let other = shared_file_pages(&open(), 0, 0x8000).expect("pages");
        assert!(!Arc::ptr_eq(&first, &other), "another part");

        std::fs::write(&path, vec![9; 0x1_4000]).expect("change");
        let changed = shared_file_pages(&open(), 0x1_0000, 0x8000).expect("pages");
        assert!(!Arc::ptr_eq(&first, &changed), "another version");
        assert!(changed.read(0, 0x4000) == [9; 0x4000]);
        assert!(changed.read(0x4000, 0x4000) == [0; 0x4000], "past the end");
        std::fs::remove_file(&path).expect("clean up");
    }
}
