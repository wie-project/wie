use super::{
    Context, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, GlobalAtomRecord, HEAP_SIZE_FAILURE,
    HEAP_ZERO_MEMORY, HandlerContext, Result, WinApiHandlerResult, read_ansi_string_from_cpu,
    read_guest_utf16_lossy, ret_bool_true, ret_u64, write_guest_utf16_units,
};

/// Win32 `ERROR_NOT_ENOUGH_MEMORY` — a heap could not be created or grown.
const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
/// Win32 `ERROR_CALL_NOT_IMPLEMENTED` — reported by the APIs whose Windows
/// contract this allocator cannot honour.
const ERROR_CALL_NOT_IMPLEMENTED: u32 = 120;

/// Dispatch on the heap handle.
///
/// Returns `Some(info)` for a live `HeapCreate` heap, `None` for the process
/// heap or for a handle that names no heap at all (the caller tells the two
/// apart with [`is_process_heap`]).
fn created_heap(
    ctx: &mut HandlerContext<'_>,
    heap_handle: u64,
) -> Option<crate::guest_heap::CreatedHeapInfo> {
    crate::GuestHeap::created_heap_info(ctx.engine, heap_handle)
}

/// Whether `heap_handle` is the process heap.
///
/// The process heap is the one heap without a control-block header: its handle
/// is a layout constant, and its allocator runs through `ctx.heap`.
fn is_process_heap(ctx: &HandlerContext<'_>, heap_handle: u64) -> bool {
    heap_handle != 0 && heap_handle == ctx.environment.process_heap_handle
}

/// Handles `KERNEL32.dll!HeapAlloc`.
///
/// Hot path: locks only the heap shard (`Arc<Mutex<GuestHeap>>`) and the
/// engine. The global `WinApiState` is not touched on the success path.
///
/// Dispatch is by handle: the process heap allocates through `GuestHeap`, and a
/// `HeapCreate` heap through its own control block. A handle that names neither
/// is refused with `ERROR_INVALID_HANDLE` rather than silently answered from
/// the process heap, which is what the in-guest stub does too (it hands any
/// handle it cannot validate back here).
pub fn handle_heap_alloc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let heap_handle = ctx.engine.read_rcx()?;
    let flags = ctx.engine.read_rdx()?;
    let size = ctx.engine.read_r8()?;

    if heap_handle == 0 {
        return ctx.finish(0);
    }
    let alloc_size = if size == 0 { 1 } else { size };

    if !is_process_heap(ctx, heap_handle) {
        let Some(info) = created_heap(ctx, heap_handle) else {
            ctx.last_error()
                .set_process_last_error(ERROR_INVALID_HANDLE);
            return ctx.finish(0);
        };
        // The heap's own creation flags join the call's: a heap created with
        // `HEAP_ZERO_MEMORY` zeroes every block its callers get.
        let zero = (flags | info.flags) & HEAP_ZERO_MEMORY != 0;
        let (addr, virgin) = {
            let mut heap = ctx.heap.lock().unwrap_or_else(|e| e.into_inner());
            heap.created_heap_alloc(ctx.engine, &info, alloc_size)
        };
        let return_value = if addr == 0 {
            ctx.last_error()
                .set_process_last_error(ERROR_NOT_ENOUGH_MEMORY);
            0
        } else {
            if zero && !virgin {
                let block_size = crate::GuestHeap::created_heap_size(ctx.engine, &info, addr)
                    .unwrap_or(alloc_size);
                let len = usize::try_from(block_size).unwrap_or(0);
                zero_guest(ctx.engine, addr, len)?;
            }
            ctx.last_error().set_process_last_error(0);
            addr
        };
        return ctx.finish(return_value);
    }

    let (addr, virgin) = {
        let mut heap = ctx.heap.lock().unwrap_or_else(|e| e.into_inner());
        heap.alloc_coherent_virgin(ctx.engine, alloc_size)
    };
    // Virgin bump space is demand-zero and was never written, so it is
    // already the zeros `HEAP_ZERO_MEMORY` asks for: memsetting it would
    // only materialise pages the guest may never read.
    if addr != 0 && !virgin && (flags & HEAP_ZERO_MEMORY) != 0 {
        let zero_len = {
            let heap = ctx.heap.lock().unwrap_or_else(|e| e.into_inner());
            heap.size_of(addr).unwrap_or(alloc_size)
        };
        let len = usize::try_from(zero_len).unwrap_or(0);
        zero_guest(ctx.engine, addr, len)?;
    }

    ctx.finish(addr)
}

/// Zero `len` guest bytes at `addr`, through the engine's bulk fill when it has
/// one and a bounce buffer when it does not.
fn zero_guest(engine: &mut dyn wie_cpu::CpuEngine, addr: u64, len: usize) -> Result<()> {
    if len == 0 || engine.mem_fill(addr, 0, len) {
        return Ok(());
    }
    let zeros = vec![0_u8; len];
    engine.mem_write(addr, &zeros)?;
    Ok(())
}
/// Handles `KERNEL32.dll!HeapFree`.
///
/// Hot path: locks only the heap shard. A free that names the wrong heap, an
/// unknown block, or an already-freed one is exactly what Windows reports as
/// `FALSE` + `ERROR_INVALID_PARAMETER`; the in-guest stub sends all three here
/// rather than deciding on its own.
pub fn handle_heap_free(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let heap_handle = ctx.engine.read_rcx()?;
    let _flags = ctx.engine.read_rdx()?;
    let memory = ctx.engine.read_r8()?;

    if memory == 0 {
        return ctx.finish(1);
    }

    let freed = if is_process_heap(ctx, heap_handle) {
        let mut heap = ctx.heap.lock().unwrap_or_else(|e| e.into_inner());
        heap.free_coherent(ctx.engine, memory)
    } else if let Some(info) = created_heap(ctx, heap_handle) {
        let mut heap = ctx.heap.lock().unwrap_or_else(|e| e.into_inner());
        heap.created_heap_free(ctx.engine, &info, memory)
    } else {
        false
    };
    let return_value = if freed {
        1
    } else {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        0
    };

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!HeapReAlloc`.
///
/// Hot path: heap shard only. In place when the block is already big enough,
/// else allocate on the same heap, copy, and free — and on the move path the
/// original block stays live if the new one cannot be had, as Windows
/// documents.
pub fn handle_heap_realloc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let heap_handle = ctx.engine.read_rcx()?;
    let flags = ctx.engine.read_rdx()?;
    let memory = ctx.engine.read_r8()?;
    let new_size = ctx.engine.read_r9()?;

    if heap_handle == 0 || memory == 0 {
        return ctx.finish(0);
    }

    let created = if is_process_heap(ctx, heap_handle) {
        None
    } else {
        match created_heap(ctx, heap_handle) {
            Some(info) => Some(info),
            None => {
                ctx.last_error()
                    .set_process_last_error(ERROR_INVALID_HANDLE);
                return ctx.finish(0);
            }
        }
    };

    if new_size == 0 {
        // `HeapReAlloc(heap, flags, block, 0)` frees the block, and the shard
        // guard has to be gone before the last-error capability is taken.
        let freed = {
            let mut heap = ctx.heap.lock().unwrap_or_else(|e| e.into_inner());
            match &created {
                Some(info) => heap.created_heap_free(ctx.engine, info, memory),
                None => heap.free_coherent(ctx.engine, memory),
            }
        };
        if !freed {
            ctx.last_error()
                .set_process_last_error(ERROR_INVALID_PARAMETER);
        }
        return ctx.finish(0);
    }

    let (new_addr, old_size) = {
        let mut heap = ctx.heap.lock().unwrap_or_else(|e| e.into_inner());
        match &created {
            Some(info) => heap.created_heap_realloc(ctx.engine, info, memory, new_size),
            None => heap.realloc_coherent(ctx.engine, memory, new_size)?,
        }
    };
    if new_addr == 0 {
        return ctx.finish(0);
    }
    if (flags & HEAP_ZERO_MEMORY) != 0 && new_size > old_size {
        let zero_start = new_addr.wrapping_add(old_size);
        let zero_len = usize::try_from(new_size.saturating_sub(old_size)).unwrap_or(0);
        zero_guest(ctx.engine, zero_start, zero_len)?;
    }
    ctx.finish(new_addr)
}

/// Handles `KERNEL32.dll!HeapCreate`.
///
/// The returned handle is the guest VA of a control block in the heap-control
/// window — Windows' own `HANDLE` is the heap base too — so `HeapAlloc` on it
/// needs no host lookup. The arena behind it is a reserved window, committed in
/// segments as it grows; `dwMaximumSize == 0` means growable.
pub fn handle_heap_create(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let flags = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for HeapCreate")?;
    let initial_size = ctx
        .engine
        .read_rdx()
        .context("failed to read RDX for HeapCreate")?;
    let maximum_size = ctx
        .engine
        .read_r8()
        .context("failed to read R8 for HeapCreate")?;

    let created = {
        let mut heap = ctx.heap.lock().unwrap_or_else(|e| e.into_inner());
        heap.create_heap(ctx.engine, flags, initial_size, maximum_size)
    };
    let return_value = match created {
        Ok(handle) => {
            ctx.last_error().set_process_last_error(0);
            tracing::debug!(
                handle = format_args!("{handle:#x}"),
                flags,
                initial_size,
                maximum_size,
                "HeapCreate"
            );
            handle
        }
        Err(crate::guest_heap::HeapCreateError::InvalidParameter) => {
            ctx.last_error()
                .set_process_last_error(ERROR_INVALID_PARAMETER);
            0
        }
        Err(crate::guest_heap::HeapCreateError::OutOfMemory) => {
            ctx.last_error()
                .set_process_last_error(ERROR_NOT_ENOUGH_MEMORY);
            0
        }
    };

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!HeapDestroy`.
///
/// A created heap is released: its magic is cleared first, so a stub still
/// holding the handle falls back here and fails cleanly instead of reading
/// released memory, then its arena and control block go back to the system.
///
/// Destroying the process heap is refused: WIE's process heap is session state
/// (GDI/D3D handles and the CRT's own allocations live in it), and Windows
/// documents passing it as incorrect. It is a no-op `TRUE`, which is what a CRT
/// tearing down a scratch heap observes.
pub fn handle_heap_destroy(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let heap_handle = ctx.engine.read_rcx()?;
    if heap_handle == 0 {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    }
    if is_process_heap(ctx, heap_handle) {
        ctx.last_error().set_process_last_error(0);
        return ctx.finish(1);
    }
    let destroyed = {
        let mut heap = ctx.heap.lock().unwrap_or_else(|e| e.into_inner());
        heap.destroy_created_heap(ctx.engine, heap_handle)
    };
    if destroyed {
        ctx.last_error().set_process_last_error(0);
        ctx.finish(1)
    } else {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_HANDLE);
        ctx.finish(0)
    }
}

/// Handles `KERNEL32.dll!HeapSetInformation`.
///
/// Every documented information class is accepted for a live heap and ignored:
/// there is one allocator (no LFH to turn on), corruption terminates the guest
/// the way Windows' heap already does, and there are no compressed resources to
/// optimise. Refusing them would only make startup-time probes fail.
pub fn handle_heap_set_information(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let heap_handle = ctx.engine.read_rcx()?;
    let _heap_information_class = ctx
        .engine
        .read_rdx()
        .context("failed to read RDX for HeapSetInformation")?;
    let _heap_information = ctx
        .engine
        .read_r8()
        .context("failed to read R8 for HeapSetInformation")?;

    if !heap_names_a_heap(ctx, heap_handle) {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    ctx.finish(1)
}

/// Handles `KERNEL32.dll!HeapSize`.
///
/// Hot path: heap shard only. The block's own size header is the authority, so
/// the answer is the same whether the block came from an in-guest stub or from
/// a host handler.
pub fn handle_heap_size(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let heap_handle = ctx.engine.read_rcx()?;
    let _flags = ctx.engine.read_rdx()?;
    let memory = ctx.engine.read_r8()?;

    if memory == 0 {
        return ctx.finish(HEAP_SIZE_FAILURE);
    }
    let size = if is_process_heap(ctx, heap_handle) {
        let heap = ctx.heap.lock().unwrap_or_else(|e| e.into_inner());
        heap.size_from_header(ctx.engine, memory)
    } else if let Some(info) = created_heap(ctx, heap_handle) {
        crate::GuestHeap::created_heap_size(ctx.engine, &info, memory)
    } else {
        None
    };

    ctx.finish(size.filter(|&size| size != 0).unwrap_or(HEAP_SIZE_FAILURE))
}

/// Handles `KERNEL32.dll!GetProcessHeaps`.
///
/// The process heap first, then every live created heap in creation order. The
/// returned count is the number of heaps regardless of how many fit in the
/// caller's buffer, which is what lets a caller size it in one call.
pub fn handle_get_process_heaps(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let slots = ctx.engine.read_rcx()?;
    let buffer = ctx.engine.read_rdx()?;

    let mut handles = vec![ctx.environment.process_heap_handle];
    {
        let heap = ctx.heap.lock().unwrap_or_else(|e| e.into_inner());
        handles.extend_from_slice(heap.created().handles());
    }
    let count = handles.len();
    if buffer != 0 {
        let fits = usize::try_from(slots.min(count as u64)).unwrap_or(0);
        for (index, handle) in handles.iter().take(fits).enumerate() {
            let at = buffer.wrapping_add(u64::try_from(index).unwrap_or(0) * 8);
            crate::guest_memory::write_u64(ctx.engine, at, *handle)
                .context("failed to write GetProcessHeaps handle")?;
        }
    }

    ctx.finish(count as u64)
}

/// Handles `KERNEL32.dll!HeapValidate`.
///
/// With `lpMem` NULL this walks every size-class list of the heap: each block
/// must lie inside the heap's arena and still carry the freed marker, which is
/// what a corrupted list breaks first. With a block it answers whether that
/// block belongs to this heap and is still allocated — the wrong-heap case
/// included, so a caller can tell "mine" from "somebody else's".
pub fn handle_heap_validate(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let heap_handle = ctx.engine.read_rcx()?;
    let _flags = ctx.engine.read_rdx()?;
    let block = ctx.engine.read_r8()?;

    let bounds = if is_process_heap(ctx, heap_handle) {
        let heap = ctx.heap.lock().unwrap_or_else(|e| e.into_inner());
        heap.guest_control().map(|ctrl| (ctrl, heap.base, heap.end))
    } else {
        created_heap(ctx, heap_handle).map(|info| (info.handle, info.lo, info.limit))
    };
    let Some((ctrl, lo, hi)) = bounds else {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    };

    let valid = if block == 0 {
        crate::GuestHeap::validate_lists(ctx.engine, ctrl, lo, hi)
    } else {
        block >= lo
            && block < hi
            && crate::guest_heap::HeapCore::block_size(ctx.engine, block).is_some()
    };
    ctx.finish(u64::from(valid))
}

/// Handles `KERNEL32.dll!HeapQueryInformation`.
///
/// `HeapCompatibilityInformation` (class 0) is the one class callers act on:
/// Chromium and UCRT probe it to decide whether the low-fragmentation heap is
/// available. WIE's allocator has no LFH, so the answer is 2 ("incompatible"),
/// which makes those callers take their generic path. Every other class is
/// `FALSE` + `ERROR_INVALID_PARAMETER`, as Windows reports an unsupported one.
pub fn handle_heap_query_information(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const HEAP_COMPATIBILITY_INFORMATION: u64 = 0;
    const LFH_UNAVAILABLE: u32 = 2;

    let heap_handle = ctx.engine.read_rcx()?;
    let information_class = ctx.engine.read_rdx()?;
    let buffer = ctx.engine.read_r8()?;
    let length = ctx.engine.read_r9()?;

    if !heap_names_a_heap(ctx, heap_handle) {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    if information_class != HEAP_COMPATIBILITY_INFORMATION {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    if buffer != 0 && length >= 4 {
        ctx.engine
            .mem_write(buffer, &LFH_UNAVAILABLE.to_le_bytes())
            .context("failed to write HeapCompatibilityInformation")?;
    }
    ctx.finish(1)
}

/// Handles `KERNEL32.dll!HeapLock`.
///
/// `TRUE` for a live heap and a no-op: the allocator has no lock to take (every
/// path is a compare-and-swap loop), so there is nothing a serialized heap's
/// take could exclude. `HEAP_NO_SERIALIZE` heaps report the same, which is what
/// Windows does — it ignores the call for them.
pub fn handle_heap_lock(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let heap_handle = ctx.engine.read_rcx()?;
    if heap_names_a_heap(ctx, heap_handle) {
        ctx.finish(1)
    } else {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_HANDLE);
        ctx.finish(0)
    }
}

/// Handles `KERNEL32.dll!HeapUnlock` — see [`handle_heap_lock`].
pub fn handle_heap_unlock(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_heap_lock(ctx)
}

/// Handles `KERNEL32.dll!HeapCompact`.
///
/// Reports the largest block the heap could hand out without growing it: the
/// unallocated tail of the arena, which is the honest number for a bump
/// allocator with no coalescing. `HeapCompact` is a hint for callers deciding
/// whether to bother freeing, so an under-estimate is the safe direction.
pub fn handle_heap_compact(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let heap_handle = ctx.engine.read_rcx()?;
    let _flags = ctx.engine.read_rdx()?;

    let bounds = if is_process_heap(ctx, heap_handle) {
        let heap = ctx.heap.lock().unwrap_or_else(|e| e.into_inner());
        heap.guest_control().map(|ctrl| (ctrl, heap.end))
    } else {
        created_heap(ctx, heap_handle).map(|info| (info.handle, info.limit))
    };
    let Some((ctrl, hi)) = bounds else {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    };
    let cursor = crate::guest_memory::read_u64(
        ctx.engine,
        ctrl.wrapping_add(wie_cpu::guest_layout::HEAP_CTRL_BUMP_OFFSET),
    )
    .unwrap_or(hi);
    ctx.finish(hi.saturating_sub(cursor))
}

/// Handles `KERNEL32.dll!HeapWalk`.
///
/// Not implemented: a walk enumerates the heap's blocks one at a time, and this
/// allocator keeps no block map (a block's size lives in its own header, and a
/// freed block's header is the freed marker, so a linear scan cannot step over
/// one). `FALSE` + `ERROR_CALL_NOT_IMPLEMENTED` is what Windows reports for a
/// heap it cannot walk, and `HeapValidate` is the check callers actually need.
pub fn handle_heap_walk(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _heap_handle = ctx.engine.read_rcx()?;
    let _entry = ctx.engine.read_rdx()?;
    ctx.last_error()
        .set_process_last_error(ERROR_CALL_NOT_IMPLEMENTED);
    ctx.finish(0)
}

/// Whether `heap_handle` names a heap this process can allocate from: the
/// process heap, or a live created heap.
fn heap_names_a_heap(ctx: &mut HandlerContext<'_>, heap_handle: u64) -> bool {
    is_process_heap(ctx, heap_handle) || created_heap(ctx, heap_handle).is_some()
}

/// Mock `dwMemoryLoad` reported by the memory-status structs (25% busy).
const MEM_LOAD_PERCENT: u32 = 25;
/// Mock `dwTotalPhys`: 8 GiB of physical memory.
const MEM_TOTAL_PHYS: u64 = 8 * 1024 * 1024 * 1024;
/// Mock `dwAvailPhys`: 6 GiB of physical memory available.
const MEM_AVAIL_PHYS: u64 = 6 * 1024 * 1024 * 1024;
/// Mock `dwTotalPageFile`: 16 GiB committed-page limit.
const MEM_TOTAL_PAGEFILE: u64 = 16 * 1024 * 1024 * 1024;
/// Mock `dwAvailPageFile`: 12 GiB available for commit.
const MEM_AVAIL_PAGEFILE: u64 = 12 * 1024 * 1024 * 1024;
/// Mock `dwTotalVirtual`: 128 GiB of user-mode address space.
const MEM_TOTAL_VIRTUAL: u64 = 128 * 1024 * 1024 * 1024;
/// Mock `dwAvailVirtual`: 120 GiB of address space available.
const MEM_AVAIL_VIRTUAL: u64 = 120 * 1024 * 1024 * 1024;
/// Byte size of `MEMORYSTATUS` (Win64).
const MEMORYSTATUS_SIZE: usize = 56;
/// Byte size of `MEMORYSTATUSEX` (Win64).
const MEMORYSTATUSEX_SIZE: usize = 64;

/// Handles `KERNEL32.dll!GlobalMemoryStatus`.
pub fn handle_global_memory_status(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let memory_status_va = engine
        .read_rcx()
        .context("failed to read RCX for GlobalMemoryStatus")?;

    if memory_status_va != 0 {
        // MEMORYSTATUS on Win64 (56 bytes) — build once and push in a single
        // mem_write to avoid 8 separate scalar writes (each locking guest mem
        // and page-walking).
        // Layout:
        //   +0  dwLength         u32
        //   +4  dwMemoryLoad     u32
        //   +8  dwTotalPhys      u64
        //   +16 dwAvailPhys      u64
        //   +24 dwTotalPageFile  u64
        //   +32 dwAvailPageFile  u64
        //   +40 dwTotalVirtual   u64
        //   +48 dwAvailVirtual   u64
        let mut buf = [0_u8; MEMORYSTATUS_SIZE];
        buf[0..4].copy_from_slice(&u32::try_from(MEMORYSTATUS_SIZE).unwrap_or(0).to_le_bytes());
        buf[4..8].copy_from_slice(&MEM_LOAD_PERCENT.to_le_bytes());
        buf[8..16].copy_from_slice(&MEM_TOTAL_PHYS.to_le_bytes());
        buf[16..24].copy_from_slice(&MEM_AVAIL_PHYS.to_le_bytes());
        buf[24..32].copy_from_slice(&MEM_TOTAL_PAGEFILE.to_le_bytes());
        buf[32..40].copy_from_slice(&MEM_AVAIL_PAGEFILE.to_le_bytes());
        buf[40..48].copy_from_slice(&MEM_TOTAL_VIRTUAL.to_le_bytes());
        buf[48..56].copy_from_slice(&MEM_AVAIL_VIRTUAL.to_le_bytes());
        engine
            .mem_write(memory_status_va, &buf)
            .context("failed to write MEMORYSTATUS")?;
    }

    ctx.finish(0)
}
pub fn handle_global_memory_status_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let ptr = engine.read_rcx().context("GlobalMemoryStatusEx RCX")?;
    if ptr == 0 {
        return ret_u64(engine, 0, "GlobalMemoryStatusEx");
    }
    // Read dwLength from guest (caller must set it); we fill the rest.
    let length = {
        let mut length_bytes = [0_u8; 4];
        engine.mem_read(ptr, &mut length_bytes)?;
        u32::from_le_bytes(length_bytes)
    };
    if length < 64 {
        return ret_u64(engine, 0, "GlobalMemoryStatusEx");
    }
    // MEMORYSTATUSEX (64 bytes) — build on host stack, push in one mem_write:
    //   +0  dwLength         u32
    //   +4  dwMemoryLoad     u32
    //   +8  ullTotalPhys     u64
    //   +16 ullAvailPhys     u64
    //   +24 ullTotalPageFile u64
    //   +32 ullAvailPageFile u64
    //   +40 ullTotalVirtual  u64
    //   +48 ullAvailVirtual  u64
    //   +56 ullAvailExtVirt  u64
    let mut buf = [0_u8; MEMORYSTATUSEX_SIZE];
    buf[0..4].copy_from_slice(
        &u32::try_from(MEMORYSTATUSEX_SIZE)
            .unwrap_or(0)
            .to_le_bytes(),
    );
    buf[4..8].copy_from_slice(&MEM_LOAD_PERCENT.to_le_bytes());
    buf[8..16].copy_from_slice(&MEM_TOTAL_PHYS.to_le_bytes());
    buf[16..24].copy_from_slice(&MEM_AVAIL_PHYS.to_le_bytes());
    buf[24..32].copy_from_slice(&MEM_TOTAL_PAGEFILE.to_le_bytes());
    buf[32..40].copy_from_slice(&MEM_AVAIL_PAGEFILE.to_le_bytes());
    buf[40..48].copy_from_slice(&MEM_TOTAL_VIRTUAL.to_le_bytes());
    buf[48..56].copy_from_slice(&MEM_AVAIL_VIRTUAL.to_le_bytes());
    // ullAvailExtendedVirtual at [56..64] already zero.
    engine
        .mem_write(ptr, &buf)
        .context("failed to write MEMORYSTATUSEX")?;
    ret_bool_true(engine, "GlobalMemoryStatusEx")
}
/// Handles `KERNEL32.dll!LocalAlloc`.
pub fn handle_local_alloc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let flags = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for LocalAlloc")?;

    let size = ctx
        .engine
        .read_rdx()
        .context("failed to read RDX for LocalAlloc")?;

    let return_value = alloc_local_or_global(ctx, flags, size)?;

    ctx.finish(return_value)
}

/// `LMEM_ZEROINIT` and `GMEM_ZEROINIT`: the same bit in both APIs.
const MEM_ZEROINIT: u64 = 0x0040;

/// The `LocalAlloc` / `GlobalAlloc` block, zeroed when the caller asked.
///
/// A reused size-class block still holds its previous owner's bytes, and
/// callers such as Wine's shell folders rely on `LMEM_ZEROINIT` for every
/// field their constructor leaves unset.
fn alloc_local_or_global(ctx: &mut HandlerContext<'_>, flags: u64, size: u64) -> Result<u64> {
    let size = if size == 0 { 1 } else { size };
    let (addr, virgin) = ctx
        .heap
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .alloc_coherent_virgin(ctx.engine, size);
    // Virgin bump space is demand-zero already; see `handle_heap_alloc`.
    if addr != 0 && !virgin && flags & MEM_ZEROINIT != 0 {
        let zero_len = ctx
            .heap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .size_of(addr)
            .unwrap_or(size);
        zero_guest(ctx.engine, addr, usize::try_from(zero_len).unwrap_or(0))?;
    }
    Ok(addr)
}
/// Handles `KERNEL32.dll!LocalFree`.
pub fn handle_local_free(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let memory = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for LocalFree")?;

    if memory == 0 {
        return ctx.finish(0);
    }

    let was_live = ctx
        .heap
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .free_coherent(ctx.engine, memory);

    // LocalFree returns NULL on success and the original handle on failure.
    let return_value = if was_live { 0 } else { memory };

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!LocalLock`.
///
/// WIE's guest heap is a flat bump allocator: the `HLOCAL` value IS the
/// payload pointer, so locking is a liveness check that returns the same
/// address (real Windows returns a pointer into the memory object's data —
/// identical semantics for a fixed heap). Invalid handles return NULL (0).
pub fn handle_local_lock(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let memory = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for LocalLock")?;

    let is_live = ctx
        .heap
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_live(memory);
    let return_value = if memory != 0 && is_live { memory } else { 0 };

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!LocalUnlock`.
///
/// A live handle always unlocks successfully (TRUE). Real Windows with
/// `LMEM_MOVEABLE` blocks returns FALSE when the lock count reaches zero;
/// WIE's heap is fixed (handles are direct pointers, no lock counts), so that
/// distinction cannot arise — documented deviation.
pub fn handle_local_unlock(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let memory = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for LocalUnlock")?;

    let live = {
        let heap = ctx.heap.lock().unwrap_or_else(|e| e.into_inner());
        memory != 0 && heap.is_live(memory)
    };
    if !live {
        ctx.state.process.last_error = ERROR_INVALID_HANDLE;
    }

    let return_value = u64::from(live);
    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!GlobalAlloc`.
pub fn handle_global_alloc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let flags = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for GlobalAlloc")?;

    let size = ctx
        .engine
        .read_rdx()
        .context("failed to read RDX for GlobalAlloc")?;

    let return_value = alloc_local_or_global(ctx, flags, size)?;

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!GlobalFree`.
pub fn handle_global_free(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let memory = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for GlobalFree")?;

    if memory == 0 {
        return ctx.finish(0);
    }

    let was_live = ctx
        .heap
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .free_coherent(ctx.engine, memory);

    // GlobalFree returns NULL on success and the original handle on failure.
    let return_value = if was_live { 0 } else { memory };

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!GlobalLock`.
pub fn handle_global_lock(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let memory = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for GlobalLock")?;

    let is_live = ctx
        .heap
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_live(memory);
    let return_value = if is_live { memory } else { 0 };

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!GlobalUnlock`.
pub fn handle_global_unlock(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let memory = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for GlobalUnlock")?;

    let was_live = ctx
        .heap
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_live(memory);

    ctx.state.process.last_error = if was_live { 0 } else { ERROR_INVALID_HANDLE };

    let return_value = 0;

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!GlobalSize`.
pub fn handle_global_size(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let memory = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for GlobalSize")?;

    let return_value = ctx
        .heap
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .size_of(memory)
        .unwrap_or(0);

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!GlobalFlags` — the `GMEM_*` status word for a block.
///
/// Only `GMEM_LOCKCOUNT` (`0x00FF`) is meaningful for WIE's fixed heap: handles
/// are direct pointers with no movable-block machinery, so a live block reports
/// a lock count of 1 (the always-locked state `GlobalLock`'s liveness check
/// models) and a dead one reports 0. `GMEM_DISCARDABLE` (`0x0100`) and
/// `GMEM_DISCARDED` (`0x4000`) are never set.
pub fn handle_global_flags(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let memory = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for GlobalFlags")?;

    let is_live = ctx
        .heap
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_live(memory);
    let lock_count = if is_live { 1_u64 } else { 0 };

    ctx.finish(lock_count)
}
/// Handles `KERNEL32.dll!GlobalReAlloc` — `(hMem, dwBytes, uFlags)`.
///
/// The block is reallocated in place through the guest heap and freed when
/// `dwBytes` is 0, mirroring `HeapReAlloc`; `GMEM_ZEROINIT` (`0x40`) zeroes the
/// grown tail. WIE's heap has no movable blocks, so `GMEM_MOVEABLE` cannot fail
/// to move and is otherwise ignored — the returned handle is always a usable
/// pointer, which is what every caller does with it.
pub fn handle_global_realloc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const GMEM_ZEROINIT: u64 = 0x0040;

    let memory = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for GlobalReAlloc")?;
    let new_size = ctx
        .engine
        .read_rdx()
        .context("failed to read RDX for GlobalReAlloc")?;
    let flags = ctx
        .engine
        .read_r8()
        .context("failed to read R8 for GlobalReAlloc")?;

    let return_value = if memory == 0 {
        0
    } else if new_size == 0 {
        let freed = ctx
            .heap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .free_coherent(ctx.engine, memory);
        // GlobalReAlloc(ptr, 0, _) frees and reports the original handle as
        // the failure value only when the free failed.
        if freed { 0 } else { memory }
    } else {
        let (new_addr, zero_tail) = {
            let mut heap = ctx.heap.lock().unwrap_or_else(|e| e.into_inner());
            let old_size = heap.size_of(memory).unwrap_or(0);
            let (new_addr, _) = heap.realloc_coherent(ctx.engine, memory, new_size)?;
            let zero_tail = ((flags & GMEM_ZEROINIT) != 0 && new_addr != 0 && new_size > old_size)
                .then(|| (new_addr.wrapping_add(old_size), new_size - old_size));
            (new_addr, zero_tail)
        };
        if let Some((start, tail_len)) = zero_tail {
            let len = usize::try_from(tail_len).unwrap_or(0);
            if len > 0 && !ctx.engine.mem_fill(start, 0, len) {
                let zeros = vec![0_u8; len];
                ctx.engine.mem_write(start, &zeros)?;
            }
        }
        // A failed realloc reports the original handle, which is still live.
        if new_addr == 0 { memory } else { new_addr }
    };

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!GlobalAddAtomA`.
pub fn handle_global_add_atom_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let name_va = engine
        .read_rcx()
        .context("failed to read RCX for GlobalAddAtomA")?;

    let return_value = if name_va == 0 {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        0
    } else {
        let name = read_ansi_string_from_cpu(engine, name_va, 255)
            .context("failed to read GlobalAddAtomA name")?;

        if let Some(existing) = state
            .window_state()
            .global_atoms
            .iter()
            .find(|record| record.name.eq_ignore_ascii_case(&name))
            .cloned()
        {
            state.process.last_error = 0;
            u64::from(existing.atom)
        } else {
            let atom = state.window_state().next_global_atom;

            state.window_state().next_global_atom = state
                .window_state()
                .next_global_atom
                .checked_add(1)
                .context("global atom identifier overflow")?;

            state
                .window_state()
                .global_atoms
                .push(GlobalAtomRecord { atom, name });
            state.process.last_error = 0;

            u64::from(atom)
        }
    };

    ctx.finish(return_value)
}
/// Handles `KERNEL32.dll!GlobalDeleteAtom`.
pub fn handle_global_delete_atom(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let atom_raw = engine
        .read_rcx()
        .context("failed to read RCX for GlobalDeleteAtom")?;

    let atom_low = atom_raw & u64::from(u16::MAX);
    let atom = u16::try_from(atom_low).context("GlobalDeleteAtom identifier does not fit u16")?;

    let was_live = state
        .window_state()
        .global_atoms
        .iter()
        .any(|record| record.atom == atom);

    if was_live {
        state
            .window_state()
            .global_atoms
            .retain(|record| record.atom != atom);

        state.process.last_error = 0;
    } else {
        state.process.last_error = ERROR_INVALID_PARAMETER;
    }

    // GlobalDeleteAtom returns zero on success, otherwise the original atom.
    let return_value = if was_live { 0 } else { u64::from(atom) };

    ctx.finish(return_value)
}

/// Handles `KERNEL32.dll!GlobalAddAtomW`.
///
/// Same table as [`handle_global_add_atom_a`]: one atom namespace, so an atom
/// added as ANSI resolves by its wide name too.
pub fn handle_global_add_atom_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name_va = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for GlobalAddAtomW")?;
    if name_va == 0 {
        ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }
    let name = read_guest_utf16_lossy(ctx.engine, name_va, 255)
        .context("failed to read GlobalAddAtomW name")?;
    let atom = add_atom(ctx.state, name).context("GlobalAddAtomW")?;
    ctx.finish(atom)
}

/// Handles `KERNEL32.dll!AddAtomW` — the per-process atom table.
///
/// WIE keeps a single atom table: local and global atoms are the same objects
/// to every guest in the suite, and one table keeps `GetAtomNameW` total.
pub fn handle_add_atom_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name_va = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for AddAtomW")?;
    if name_va == 0 {
        ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }
    let name =
        read_guest_utf16_lossy(ctx.engine, name_va, 255).context("failed to read AddAtomW name")?;
    let atom = add_atom(ctx.state, name).context("AddAtomW")?;
    ctx.finish(atom)
}

/// Handles `KERNEL32.dll!GetAtomNameW(ATOM nAtom, LPWSTR lpBuffer, int nSize)`.
///
/// Writes `nSize - 1` units plus a terminator and returns the full name length,
/// or 0 with `ERROR_INVALID_PARAMETER` for an unknown atom.
pub fn handle_get_atom_name_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let atom_raw = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for GetAtomNameW")?;
    let buffer = ctx
        .engine
        .read_rdx()
        .context("failed to read RDX for GetAtomNameW")?;
    let size = ctx
        .engine
        .read_r8()
        .context("failed to read R8 for GetAtomNameW")?;

    let atom = u16::try_from(atom_raw & u64::from(u16::MAX))
        .context("GetAtomNameW atom does not fit u16")?;
    let name = ctx
        .state
        .window_state()
        .global_atoms
        .iter()
        .find(|record| record.atom == atom)
        .map(|record| record.name.clone());

    let Some(name) = name else {
        ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    };

    let units: Vec<u16> = name.encode_utf16().collect();
    let capacity = usize::try_from(size)
        .unwrap_or(0)
        .saturating_sub(1)
        .min(units.len());
    let mut out = units.get(..capacity).unwrap_or(&[]).to_vec();
    out.push(0);
    if buffer != 0 {
        write_guest_utf16_units(ctx.engine, buffer, &out)
            .context("failed to write GetAtomNameW buffer")?;
    }
    ctx.state.process.last_error = 0;
    let full_len = u64::try_from(units.len()).context("atom name length exceeds a u64")?;
    ctx.finish(full_len)
}

/// Register `name` in the shared atom table, returning its atom.
///
/// Re-adding an existing name returns the existing atom, as Windows does. The
/// empty string is a valid atom name (`uxtheme` uses one to tag a window with
/// the default theme), so only a NULL pointer is an error, which the callers
/// check before calling here.
fn add_atom(state: &mut super::WinApiState, name: String) -> Result<u64> {
    if let Some(existing) = state
        .window_state()
        .global_atoms
        .iter()
        .find(|record| record.name.eq_ignore_ascii_case(&name))
        .cloned()
    {
        state.process.last_error = 0;
        return Ok(u64::from(existing.atom));
    }
    let atom = state.window_state().next_global_atom;
    state.window_state().next_global_atom = state
        .window_state()
        .next_global_atom
        .checked_add(1)
        .context("atom identifier overflow")?;
    state
        .window_state()
        .global_atoms
        .push(GlobalAtomRecord { atom, name });
    state.process.last_error = 0;
    Ok(u64::from(atom))
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    unused_variables,
    unused_imports
)]
mod tests {
    use super::*;
    use crate::sync_obj::SyncState;
    use crate::test_support::{
        test_engine, test_environment_with_process_heap, test_state, test_state_with_bump_heap,
    };
    use crate::vfs::VolumeConfig;
    use crate::{
        FileHandle, FindFileHandle, GuestHeap, GuestStdinMode, HeapState, KernelState,
        ModuleHandle, ModuleState, ProcessState, RegistryKeyHandle, ResourceHandle, ThreadState,
        WinApiEnvironment, WinApiState,
    };
    use foldhash::HashMap;
    use foldhash::HashMapExt;
    use std::sync::{Arc, Mutex};
    use wie_cpu::{CpuEngine, IcedCpu, RwxPerms};

    const STACK_TOP: u64 = 0x100_FF00;

    fn write_regs(cpu: &mut IcedCpu, rcx: u64, rdx: u64, r8: u64, r9: u64) {
        cpu.write_rcx(rcx).ok();
        cpu.write_rdx(rdx).ok();
        cpu.write_r8(r8).ok();
        cpu.write_r9(r9).ok();
        cpu.write_rsp(STACK_TOP).ok();
    }

    fn test_heap() -> Arc<Mutex<GuestHeap>> {
        let heap = std::sync::Arc::new(std::sync::Mutex::new(crate::guest_heap::GuestHeap::new(
            0x2000, 0x10000,
        )));
        heap.lock()
            .unwrap_or_else(|e| e.into_inner())
            .attach_guest_control(0x2000);
        heap
    }

    /// Allocate a block through the LocalAlloc handler and return its handle.
    fn alloc_local(engine: &mut IcedCpu, state: &mut WinApiState, size: u64) -> u64 {
        // Initialise the guest heap control bump cursor (0x2000 is the ctrl va),
        // otherwise `alloc_coherent` sees bump=0 < base.
        engine
            .mem_write(0x2000, &0x2000_u64.to_le_bytes())
            .expect("write heap bump cursor");
        write_regs(engine, 0, size, 0, 0);
        let result = handle_local_alloc(&mut HandlerContext::new(
            engine,
            test_environment_with_process_heap(),
            state,
        ))
        .expect("LocalAlloc should succeed");
        result.return_value
    }

    #[test]
    fn local_lock_returns_pointer_for_live_block() {
        let mut engine = test_engine();
        let mut state = test_state();
        let heap = test_heap();
        let handle = alloc_local(&mut engine, &mut state, 64);
        assert_ne!(handle, 0, "LocalAlloc must yield a handle");

        write_regs(&mut engine, handle, 0, 0, 0);
        let result = handle_local_lock(&mut HandlerContext::new(
            &mut engine,
            test_environment_with_process_heap(),
            &mut state,
        ))
        .expect("LocalLock should succeed");
        // Flat heap: the locked pointer IS the handle.
        assert_eq!(result.return_value, handle);

        write_regs(&mut engine, handle, 0, 0, 0);
        let result = handle_local_unlock(&mut HandlerContext::new(
            &mut engine,
            test_environment_with_process_heap(),
            &mut state,
        ))
        .expect("LocalUnlock should succeed");
        assert_eq!(result.return_value, 1, "unlock of a live handle is TRUE");
    }

    #[test]
    fn local_lock_zero_returns_null() {
        let mut engine = test_engine();
        let mut state = test_state();
        let heap = test_heap();
        write_regs(&mut engine, 0, 0, 0, 0);
        let result = handle_local_lock(&mut HandlerContext::new(
            &mut engine,
            test_environment_with_process_heap(),
            &mut state,
        ))
        .expect("LocalLock should succeed");
        assert_eq!(result.return_value, 0, "NULL handle locks to NULL");
    }

    #[test]
    fn local_lock_freed_block_returns_null() {
        let mut engine = test_engine();
        let mut state = test_state();
        let heap = test_heap();
        let handle = alloc_local(&mut engine, &mut state, 64);
        assert_ne!(handle, 0);

        write_regs(&mut engine, handle, 0, 0, 0);
        handle_local_free(&mut HandlerContext::new(
            &mut engine,
            test_environment_with_process_heap(),
            &mut state,
        ))
        .expect("LocalFree should succeed");

        write_regs(&mut engine, handle, 0, 0, 0);
        let result = handle_local_lock(&mut HandlerContext::new(
            &mut engine,
            test_environment_with_process_heap(),
            &mut state,
        ))
        .expect("LocalLock should succeed");
        assert_eq!(result.return_value, 0, "freed block locks to NULL");
    }

    #[test]
    fn local_unlock_invalid_handle_returns_false() {
        let mut engine = test_engine();
        let mut state = test_state();
        let heap = test_heap();
        write_regs(&mut engine, 0xdead_beef, 0, 0, 0);
        let result = handle_local_unlock(&mut HandlerContext::new(
            &mut engine,
            test_environment_with_process_heap(),
            &mut state,
        ))
        .expect("LocalUnlock should succeed");
        assert_eq!(result.return_value, 0, "invalid handle unlocks to FALSE");
        assert_eq!(state.process.last_error, ERROR_INVALID_HANDLE);
    }

    /// `HeapCreate` hands back a real heap: a block allocated on that handle
    /// never comes out of the process heap's arena, a free names the heap it
    /// belongs to, and `HeapDestroy` invalidates the handle.
    #[test]
    fn heap_create_allocates_on_its_own_heap() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        // Plant the process heap's bump cursor so its own allocations work.
        engine
            .mem_write(0x2000, &0x2000_u64.to_le_bytes())
            .expect("write heap bump cursor");

        write_regs(&mut engine, 0, 0, 0, 0);
        let handle = handle_heap_create(&mut HandlerContext::new(
            &mut engine,
            test_environment_with_process_heap(),
            &mut state,
        ))
        .expect("HeapCreate")
        .return_value;
        assert_ne!(handle, 0, "HeapCreate must yield a handle");

        write_regs(&mut engine, handle, 0, 64, 0);
        let block = handle_heap_alloc(&mut HandlerContext::new(
            &mut engine,
            test_environment_with_process_heap(),
            &mut state,
        ))
        .expect("HeapAlloc on the created heap")
        .return_value;
        assert_ne!(block, 0);
        let arena =
            crate::GuestHeap::created_heap_info(&mut engine, handle).expect("created heap info");
        assert!(
            block >= arena.lo && block < arena.limit,
            "the block comes from the created heap's own arena ({:#x}..{:#x}), not the fixture's",
            arena.lo,
            arena.limit
        );

        // The block belongs to this heap, so the created heap sizes and frees it.
        write_regs(&mut engine, handle, 0, block, 0);
        let size = handle_heap_size(&mut HandlerContext::new(
            &mut engine,
            test_environment_with_process_heap(),
            &mut state,
        ))
        .expect("HeapSize")
        .return_value;
        assert_eq!(size, 64);

        // `HeapFree` with the process heap's handle is the wrong-heap case.
        write_regs(&mut engine, 1, 0, block, 0);
        let wrong_heap = handle_heap_free(&mut HandlerContext::new(
            &mut engine,
            test_environment_with_process_heap(),
            &mut state,
        ))
        .expect("HeapFree")
        .return_value;
        assert_eq!(wrong_heap, 0, "a block of another heap is not ours to free");
        assert_eq!(state.process.last_error, ERROR_INVALID_PARAMETER);

        write_regs(&mut engine, handle, 0, block, 0);
        let freed = handle_heap_free(&mut HandlerContext::new(
            &mut engine,
            test_environment_with_process_heap(),
            &mut state,
        ))
        .expect("HeapFree on the created heap")
        .return_value;
        assert_eq!(freed, 1);

        write_regs(&mut engine, handle, 0, 0, 0);
        let destroyed = handle_heap_destroy(&mut HandlerContext::new(
            &mut engine,
            test_environment_with_process_heap(),
            &mut state,
        ))
        .expect("HeapDestroy")
        .return_value;
        assert_eq!(destroyed, 1);
        // A stale handle is refused rather than answered from the process heap.
        write_regs(&mut engine, handle, 0, 64, 0);
        let stale = handle_heap_alloc(&mut HandlerContext::new(
            &mut engine,
            test_environment_with_process_heap(),
            &mut state,
        ))
        .expect("HeapAlloc on a destroyed heap")
        .return_value;
        assert_eq!(stale, 0);
        assert_eq!(state.process.last_error, ERROR_INVALID_HANDLE);
    }

    /// `GetProcessHeaps` lists the process heap and every live created heap,
    /// with or without a buffer to write them into.
    #[test]
    fn get_process_heaps_lists_the_process_heap_first() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        engine
            .mem_write(0x2000, &0x2000_u64.to_le_bytes())
            .expect("write heap bump cursor");

        write_regs(&mut engine, 0, 0, 0, 0);
        let first = handle_heap_create(&mut HandlerContext::new(
            &mut engine,
            test_environment_with_process_heap(),
            &mut state,
        ))
        .expect("first HeapCreate")
        .return_value;
        write_regs(&mut engine, 0, 0, 0, 0);
        let second = handle_heap_create(&mut HandlerContext::new(
            &mut engine,
            test_environment_with_process_heap(),
            &mut state,
        ))
        .expect("second HeapCreate")
        .return_value;
        assert!(first != 0 && second != 0 && first != second);

        // A NULL buffer answers the count.
        write_regs(&mut engine, 0, 0, 0, 0);
        let count = handle_get_process_heaps(&mut HandlerContext::new(
            &mut engine,
            test_environment_with_process_heap(),
            &mut state,
        ))
        .expect("GetProcessHeaps count")
        .return_value;
        assert_eq!(count, 3, "the process heap plus two created heaps");

        let buffer = 0x1000;
        write_regs(&mut engine, count, buffer, 0, 0);
        let written = handle_get_process_heaps(&mut HandlerContext::new(
            &mut engine,
            test_environment_with_process_heap(),
            &mut state,
        ))
        .expect("GetProcessHeaps write")
        .return_value;
        assert_eq!(written, count);
        let mut bytes = [0_u8; 24];
        engine.mem_read(buffer, &mut bytes).expect("read handles");
        let listed: Vec<u64> = bytes
            .chunks_exact(8)
            .map(|slot| u64::from_le_bytes(slot.try_into().unwrap_or([0; 8])))
            .collect();
        assert_eq!(listed, vec![1, first, second]);
    }

    /// `HeapValidate` accepts a live heap and rejects a handle that names none.
    #[test]
    fn heap_validate_checks_the_handle() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        engine
            .mem_write(0x2000, &0x2000_u64.to_le_bytes())
            .expect("write heap bump cursor");

        write_regs(&mut engine, 1, 0, 0, 0);
        let valid = handle_heap_validate(&mut HandlerContext::new(
            &mut engine,
            test_environment_with_process_heap(),
            &mut state,
        ))
        .expect("HeapValidate on the process heap")
        .return_value;
        assert_eq!(valid, 1, "an untouched process heap is valid");

        write_regs(&mut engine, 0xdead_0000, 0, 0, 0);
        let invalid = handle_heap_validate(&mut HandlerContext::new(
            &mut engine,
            test_environment_with_process_heap(),
            &mut state,
        ))
        .expect("HeapValidate on an invalid handle")
        .return_value;
        assert_eq!(invalid, 0);
    }

    /// The `EM_GETHANDLE` → `LocalLock` → `LocalUnlock` sequence notepad's save
    /// path runs: the lock must hand back the handle for a live edit buffer.
    #[test]
    fn lock_unlock_round_trip_keeps_block_live() {
        let mut engine = test_engine();
        let mut state = test_state();
        let heap = test_heap();
        let handle = alloc_local(&mut engine, &mut state, 128);
        assert_ne!(handle, 0);

        write_regs(&mut engine, handle, 0, 0, 0);
        let locked = handle_local_lock(&mut HandlerContext::new(
            &mut engine,
            test_environment_with_process_heap(),
            &mut state,
        ))
        .expect("LocalLock should succeed")
        .return_value;
        assert_eq!(locked, handle);

        // The block stays live (size preserved) after lock+unlock.
        write_regs(&mut engine, handle, 0, 0, 0);
        let unlocked = handle_local_unlock(&mut HandlerContext::new(
            &mut engine,
            test_environment_with_process_heap(),
            &mut state,
        ))
        .expect("LocalUnlock should succeed")
        .return_value;
        assert_eq!(unlocked, 1);
        assert!(
            state
                .heap_state
                .heap
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_live(handle)
        );
    }
}
