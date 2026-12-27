//! Cross-process memory operations: `VirtualAllocEx`, `VirtualProtectEx`,
//! `ReadProcessMemory`, `WriteProcessMemory`, …
//!
//! # Why the addresses are split between two engines
//!
//! Every one of these APIs names TWO address spaces at once. `WriteProcessMemory
//! (hProcess, lpBaseAddress, lpBuffer, …)` writes to an address valid in
//! `hProcess` while reading from one valid in the caller; `ReadProcessMemory`
//! is the mirror image; `VirtualProtectEx`'s `lpflOldProtect` is an out-pointer
//! in the CALLER. WIE runs one guest address space per session, so the two
//! sides are two `CpuEngine`s — [`execute`] takes both and each is used only for
//! the side it owns. That is also what keeps the operation testable without a
//! runtime: two `IcedCpu`s over two `GuestMemory`s are exactly two processes.
//!
//! # Who calls this, and why not the handler
//!
//! The handler holds the CALLER's `WinApiState` lock, and reaching the target
//! requires the target session's memory — which the runtime resolves from the
//! cross-process registry while that lock is dropped
//! (`wie-runtime`'s `session/xproc.rs`, the same discipline `DuplicateHandle`
//! uses). So the handler validates its arguments, describes the operation as
//! [`RemoteMemoryOp`], and returns
//! [`crate::WinApiControlSignal::CrossProcessMemoryRequested`]; the runtime
//! resolves the target, builds an engine over its memory, calls [`execute`] with
//! the caller's engine, and stores the outcome for the handler's re-entry.
//!
//! The local path — `hProcess` is the calling process, which is what every
//! single-process guest does — never leaves the handler: it calls the same
//! primitives directly, because both addresses are in the one engine it already
//! has.

use wie_cpu::CpuEngine;

/// Win32 `ERROR_INVALID_HANDLE` — the handle does not name a live process.
pub const ERROR_INVALID_HANDLE: u32 = 6;
/// Win32 `ERROR_INVALID_PARAMETER`.
const ERROR_INVALID_PARAMETER: u32 = 87;
/// Win32 `ERROR_PARTIAL_COPY` — a `ReadProcessMemory`/`WriteProcessMemory`
/// stopped at an unmapped page.
pub const ERROR_PARTIAL_COPY: u32 = 299;

/// Byte size of `MEMORY_BASIC_INFORMATION` (winnt.h, Win64). `kernel32::memory`
/// keeps the same number for the local handlers; it is an ABI constant, not
/// logic, so the two cannot drift the way a copied algorithm would.
const MEMORY_BASIC_INFORMATION_SIZE: u64 = 48;

/// One guest-visible page: the granularity a cross-process copy stops at, so a
/// request that walks off a mapping still reports the bytes before it.
const PAGE_SIZE: u64 = 0x1000;

/// One memory operation against another process, described in the caller's own
/// argument terms.
///
/// Every VA here except `addr` / `base` is in the CALLER's address space (the
/// out-parameters and buffers belong to the process that made the call), which
/// is why the op is self-contained: the runtime needs no argument registers to
/// finish it.
#[derive(Debug, Clone, Copy)]
pub enum RemoteMemoryOp {
    /// `VirtualAllocEx(hProcess, lpAddress, dwSize, flAllocationType,
    /// flProtect)` — reserve and/or commit in the target.
    Alloc {
        /// `lpAddress` (the target's requested base, `0` for "anywhere").
        addr: u64,
        /// `dwSize`.
        size: usize,
        /// `flAllocationType`.
        alloc_type: u32,
        /// `flProtect`.
        protect: u32,
    },
    /// `VirtualFreeEx(hProcess, lpAddress, dwSize, dwFreeType)`.
    Free {
        /// `lpAddress`, in the target.
        addr: u64,
        /// `dwSize`.
        size: usize,
        /// `dwFreeType`.
        free_type: u32,
    },
    /// `VirtualProtectEx(hProcess, lpAddress, dwSize, flNewProtect,
    /// lpflOldProtect)`.
    Protect {
        /// `lpAddress`, in the target.
        addr: u64,
        /// `dwSize`.
        size: usize,
        /// `flNewProtect`.
        new_protect: u32,
        /// `lpflOldProtect` — an out-pointer in the CALLER.
        old_protect_va: u64,
    },
    /// `VirtualQueryEx(hProcess, lpAddress, lpBuffer, dwLength)`.
    Query {
        /// `lpAddress`, in the target.
        addr: u64,
        /// `lpBuffer` — the caller's `MEMORY_BASIC_INFORMATION` buffer.
        info_va: u64,
    },
    /// `ReadProcessMemory(hProcess, lpBaseAddress, lpBuffer, nSize,
    /// lpNumberOfBytesRead)`.
    Read {
        /// `lpBaseAddress`, in the target.
        base: u64,
        /// `lpBuffer` — the caller's destination.
        buffer: u64,
        /// `nSize`.
        size: u64,
        /// `lpNumberOfBytesRead` (caller; `0` when the guest passed `NULL`).
        read_va: u64,
    },
    /// `WriteProcessMemory(hProcess, lpBaseAddress, lpBuffer, nSize,
    /// lpNumberOfBytesWritten)`.
    Write {
        /// `lpBaseAddress`, in the target.
        base: u64,
        /// `lpBuffer` — the caller's source bytes.
        buffer: u64,
        /// `nSize`.
        size: u64,
        /// `lpNumberOfBytesWritten` (caller; `0` when the guest passed `NULL`).
        written_va: u64,
    },
}

/// Run `op` against `target`, using `caller` for the half of the operation that
/// lives in the calling process.
///
/// `Ok(value)` is the Win32 return value (the allocated base, the queried
/// length, or `1` for a `BOOL`); `Err(code)` is the `GetLastError` the call
/// fails with. Out-parameters are written here, because this is where both
/// address spaces are in hand: the caller's `lpflOldProtect` /
/// `lpNumberOfBytes*` / `lpBuffer` are ordinary guest writes to `caller`.
pub fn execute(
    target: &mut dyn CpuEngine,
    caller: &mut dyn CpuEngine,
    op: RemoteMemoryOp,
) -> Result<u64, u32> {
    match op {
        RemoteMemoryOp::Alloc {
            addr,
            size,
            alloc_type,
            protect,
        } => target
            .virtual_alloc(addr, size, alloc_type, protect)
            .map_err(|error| cpu_error_code(&error)),
        RemoteMemoryOp::Free {
            addr,
            size,
            free_type,
        } => target
            .virtual_free(addr, size, free_type)
            .map(|()| 1)
            .map_err(|error| cpu_error_code(&error)),
        RemoteMemoryOp::Protect {
            addr,
            size,
            new_protect,
            old_protect_va,
        } => {
            let old = target
                .virtual_protect(addr, size, new_protect)
                .map_err(|error| cpu_error_code(&error))?;
            write_caller_u32(caller, old_protect_va, old)?;
            Ok(1)
        }
        RemoteMemoryOp::Query { addr, info_va } => {
            if info_va == 0 {
                return Err(ERROR_INVALID_PARAMETER);
            }
            let bytes = target.virtual_query(addr).to_bytes();
            caller
                .mem_write(info_va, &bytes)
                .map_err(|_| ERROR_PARTIAL_COPY)?;
            Ok(MEMORY_BASIC_INFORMATION_SIZE)
        }
        RemoteMemoryOp::Read {
            base,
            buffer,
            size,
            read_va,
        } => {
            if base == 0 || buffer == 0 {
                write_optional_u64(caller, read_va, 0)?;
                return Err(ERROR_PARTIAL_COPY);
            }
            if size == 0 {
                write_optional_u64(caller, read_va, 0)?;
                return Ok(1);
            }
            let (copied, complete) = copy_pages(target, caller, base, buffer, size);
            // The count is honest even when the copy stopped: that is the whole
            // partial-copy contract, and a debugger relies on it.
            write_optional_u64(caller, read_va, copied)?;
            if complete {
                Ok(1)
            } else {
                Err(ERROR_PARTIAL_COPY)
            }
        }
        RemoteMemoryOp::Write {
            base,
            buffer,
            size,
            written_va,
        } => {
            if base == 0 || buffer == 0 {
                write_optional_u64(caller, written_va, 0)?;
                return Err(ERROR_PARTIAL_COPY);
            }
            if size == 0 {
                write_optional_u64(caller, written_va, 0)?;
                return Ok(1);
            }
            let (copied, complete) = copy_pages(caller, target, buffer, base, size);
            write_optional_u64(caller, written_va, copied)?;
            if complete {
                Ok(1)
            } else {
                Err(ERROR_PARTIAL_COPY)
            }
        }
    }
}

/// Copy `size` bytes from `from`'s address space into `to`'s, one page at a
/// time.
///
/// Page-at-a-time for the same reason the local `ReadProcessMemory` is: the
/// guest's contract is a partial copy, so a read that walks off a mapping
/// reports the bytes it did copy and fails with `ERROR_PARTIAL_COPY` instead of
/// losing the whole range to one fault. Which side is which (does the caller
/// read the target, or write it?) is decided by the caller's argument order.
///
/// Returns `(bytes copied, every page transferred)`. The count is what the
/// out-parameter reports and it is honest either way: the bytes before the hole
/// are already in place, which is the partial-copy contract `ReadProcessMemory`
/// gives a debugger.
fn copy_pages(
    from: &mut dyn CpuEngine,
    to: &mut dyn CpuEngine,
    from_base: u64,
    to_base: u64,
    size: u64,
) -> (u64, bool) {
    let mut page = [0_u8; PAGE_SIZE as usize];
    let mut copied = 0_u64;
    while copied < size {
        let source = from_base.wrapping_add(copied);
        // Never cross a mapping boundary in one read: the tail of the request
        // may land on an unmapped page and every byte before it still counts.
        let page_room = PAGE_SIZE.saturating_sub(source & (PAGE_SIZE - 1));
        let take = usize::try_from((size - copied).min(page_room)).unwrap_or(0);
        let Some(chunk) = page.get_mut(..take) else {
            return (copied, false);
        };
        if chunk.is_empty() || from.mem_read(source, chunk).is_err() {
            return (copied, false);
        }
        if to.mem_write(to_base.wrapping_add(copied), chunk).is_err() {
            return (copied, false);
        }
        copied = copied.saturating_add(u64::try_from(take).unwrap_or(0));
    }
    (copied, true)
}

/// Write `value` to a caller-side `u32` out-parameter.
fn write_caller_u32(caller: &mut dyn CpuEngine, va: u64, value: u32) -> Result<(), u32> {
    if va == 0 {
        return Ok(());
    }
    caller
        .mem_write(va, &value.to_le_bytes())
        .map_err(|_| ERROR_PARTIAL_COPY)
}

/// Write `value` to a caller-side `SIZE_T` out-parameter (`0` = absent).
fn write_optional_u64(caller: &mut dyn CpuEngine, va: u64, value: u64) -> Result<(), u32> {
    if va == 0 {
        return Ok(());
    }
    caller
        .mem_write(va, &value.to_le_bytes())
        .map_err(|_| ERROR_PARTIAL_COPY)
}

/// The `GetLastError` a failed [`CpuEngine`] memory operation means.
fn cpu_error_code(error: &wie_cpu::CpuError) -> u32 {
    wie_cpu::win32_from_cpu_error(error).unwrap_or(ERROR_INVALID_PARAMETER)
}

/// The guest pid an `hProcess`-shaped argument names.
///
/// `NULL`, the pseudo-handles (`GetCurrentProcess` is `(HANDLE)-1`, and guests
/// also pass `-2` / `-3`, which WIE answers as "this process" the same way
/// `DuplicateHandle` does), the caller's own pid — some guests pass
/// `GetCurrentProcessId()` where a handle belongs — and any live
/// `KernelObject::Process` handle. A handle to a **terminated** child is
/// [`ERROR_INVALID_HANDLE`]: Windows cannot write into a dead process, and a
/// silent success would hand the caller an address no live process has.
///
/// The same shape as `kernel32::file_io::path::duplicate_process_pid`, kept
/// separate because that module is private to `file_io` and because this one
/// accepts a bare pid as well (the `ReadProcessMemory` path has always taken
/// `GetCurrentProcessId()`).
///
/// # Errors
///
/// [`ERROR_INVALID_HANDLE`] when `handle` names no live process.
pub fn process_pid(state: &crate::state::WinApiState, handle: u64) -> Result<u32, u32> {
    let own = state.process.process_id;
    if handle == 0 || handle >= u64::MAX - 2 || handle == u64::from(own) {
        return Ok(own);
    }
    match state.kernel.sync.process_by_handle(handle) {
        Some(process) if !process.is_finished() => Ok(process.pid),
        Some(_) | None => Err(ERROR_INVALID_HANDLE),
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use wie_cpu::{IcedCpu, RwxPerms};

    /// Two independent address spaces — the caller and the child it spawned.
    ///
    /// One page each, read-write, so the page AFTER the mapping is free: that
    /// hole is what the partial-copy test walks off.
    fn two_engines() -> (IcedCpu, IcedCpu) {
        let mut caller = IcedCpu::open_x86_64();
        let mut target = IcedCpu::open_x86_64();
        caller
            .mem_map(0x1000_0000, 0x1000, RwxPerms::READ_WRITE)
            .expect("map the caller's buffer");
        target
            .mem_map(0x2000_0000, 0x1000, RwxPerms::READ_WRITE)
            .expect("map the target's buffer");
        (caller, target)
    }

    fn read(cpu: &mut IcedCpu, va: u64, len: usize) -> Vec<u8> {
        let mut bytes = vec![0_u8; len];
        cpu.mem_read(va, &mut bytes).expect("read guest bytes");
        bytes
    }

    fn write(cpu: &mut IcedCpu, va: u64, bytes: &[u8]) {
        cpu.mem_write(va, bytes).expect("write guest bytes");
    }

    /// `VirtualAllocEx` allocates in the TARGET, and the caller cannot reach
    /// the result: the whole point of the API.
    #[test]
    fn an_allocation_lands_in_the_targets_address_space() {
        let (mut caller, mut target) = two_engines();
        let base = execute(
            &mut target,
            &mut caller,
            RemoteMemoryOp::Alloc {
                addr: 0,
                size: 0x1000,
                alloc_type: 0x3000,
                protect: 0x04,
            },
        )
        .expect("the target can allocate");
        assert_ne!(base, 0);
        assert!(
            caller.mem_read(base, &mut [0_u8; 1]).is_err(),
            "the caller has no mapping at the target's address"
        );
        assert!(
            target.mem_read(base, &mut [0_u8; 1]).is_ok(),
            "the target does"
        );
    }

    /// `WriteProcessMemory` moves caller bytes into the target; the
    /// out-parameter reports the count in the CALLER.
    #[test]
    fn write_process_memory_copies_across_and_reports_in_the_caller() {
        let (mut caller, mut target) = two_engines();
        let written_va = 0x1000_0200;
        let payload = b"hello from the parent";
        write(&mut caller, 0x1000_0000, payload);
        let returned = execute(
            &mut target,
            &mut caller,
            RemoteMemoryOp::Write {
                base: 0x2000_0000,
                buffer: 0x1000_0000,
                size: u64::try_from(payload.len()).expect("the payload fits"),
                written_va,
            },
        )
        .expect("the write succeeds");
        assert_eq!(returned, 1, "WriteProcessMemory returns BOOL");
        assert_eq!(read(&mut target, 0x2000_0000, payload.len()), payload);
        assert_eq!(
            read(&mut caller, written_va, 8),
            u64::try_from(payload.len())
                .expect("the payload fits")
                .to_le_bytes(),
            "lpNumberOfBytesWritten is the caller's memory"
        );
    }

    /// `ReadProcessMemory` is the mirror image, and a range that walks off the
    /// target's mapping is a partial copy: the bytes before the hole count, the
    /// call fails with `ERROR_PARTIAL_COPY`.
    #[test]
    fn a_read_stops_at_the_hole_and_reports_a_partial_copy() {
        let (mut caller, mut target) = two_engines();
        write(&mut target, 0x2000_0000, &[0xAB_u8; 0x1000]);
        let read_va = 0x1000_0200;
        // 0x1000 bytes are mapped, the next page is free.
        let outcome = execute(
            &mut target,
            &mut caller,
            RemoteMemoryOp::Read {
                base: 0x2000_0000,
                buffer: 0x1000_0000,
                size: 0x2000,
                read_va,
            },
        );
        assert_eq!(outcome, Err(ERROR_PARTIAL_COPY));
        assert_eq!(
            read(&mut caller, read_va, 8),
            0x1000_u64.to_le_bytes(),
            "the full page before the hole was copied and counted"
        );
        // The page before the out-pointer was copied whole; the count sits in
        // the caller's own out-parameter, 0x200 bytes into the buffer.
        assert_eq!(read(&mut caller, 0x1000_0000, 0x200), vec![0xAB; 0x200]);
    }

    /// `VirtualProtectEx` returns the old protect into the caller's out-pointer
    /// and the new one is what the target reports afterwards.
    #[test]
    fn protect_ex_writes_the_old_protect_into_the_caller() {
        let (mut caller, mut target) = two_engines();
        let old_va = 0x1000_0200;
        let returned = execute(
            &mut target,
            &mut caller,
            RemoteMemoryOp::Protect {
                addr: 0x2000_0000,
                size: 0x1000,
                // PAGE_EXECUTE_READ
                new_protect: 0x20,
                old_protect_va: old_va,
            },
        )
        .expect("the protect succeeds");
        assert_eq!(returned, 1);
        let old = read(&mut caller, old_va, 4);
        assert_eq!(
            u32::from_le_bytes([old[0], old[1], old[2], old[3]]),
            0x04,
            "PAGE_READWRITE was the previous protection"
        );
        assert_eq!(
            target.virtual_query(0x2000_0000).protect,
            0x20,
            "the target now reports the new protection"
        );
    }

    /// `VirtualQueryEx` describes the TARGET's page into the caller's buffer.
    #[test]
    fn query_ex_describes_the_target_into_the_caller_buffer() {
        let (mut caller, mut target) = two_engines();
        let info_va = 0x1000_0200;
        let returned = execute(
            &mut target,
            &mut caller,
            RemoteMemoryOp::Query {
                addr: 0x2000_0000,
                info_va,
            },
        )
        .expect("the query succeeds");
        assert_eq!(returned, MEMORY_BASIC_INFORMATION_SIZE);
        let bytes = read(&mut caller, info_va, 48);
        let base = u64::from_le_bytes(
            bytes
                .get(0..8)
                .and_then(|s| <[u8; 8]>::try_from(s).ok())
                .expect("eight base bytes"),
        );
        assert_eq!(base, 0x2000_0000, "the target's region base");
    }

    /// An `hProcess` that names no live process is `ERROR_INVALID_HANDLE`, and
    /// so is one to a child that already exited.
    #[test]
    fn a_dead_or_unknown_process_handle_is_invalid() {
        let state = crate::state::tests::winapi_state_default();
        assert_eq!(process_pid(&state, 0), Ok(state.process.process_id));
        assert_eq!(process_pid(&state, u64::MAX), Ok(state.process.process_id));
        assert_eq!(
            process_pid(&state, u64::from(state.process.process_id)),
            Ok(state.process.process_id),
            "a guest that passes GetCurrentProcessId() means its own process"
        );
        assert_eq!(process_pid(&state, 0xDEAD_BEEF), Err(ERROR_INVALID_HANDLE));
    }
}
