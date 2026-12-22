use super::{
    Context, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_TOO_MANY_POSTS, EnterCsResult,
    HandlerContext, Result, WinApiHandlerResult, WinApiState, checked_address, i32_to_rax,
    i64_to_rax, low_u32, read_u64, ret_u64, trunc_i32, write_guest_u32, write_guest_u64,
};
use crate::sync_obj::SrwAttempt;

/// Byte offset of `RTL_CRITICAL_SECTION.LockCount` (LONG; -1 = unlocked).
const CS_LOCK_COUNT: u64 = 8;
/// Byte offset of `RTL_CRITICAL_SECTION.RecursionCount`.
const CS_RECURSION_COUNT: u64 = 12;
/// Byte offset of `RTL_CRITICAL_SECTION.OwningThread` (HANDLE; 0 = unowned).
const CS_OWNING_THREAD: u64 = 16;
/// Byte offset of `RTL_CRITICAL_SECTION.SpinCount` (ULONG_PTR).
const CS_SPIN_COUNT: u64 = 32;
/// Byte size of `RTL_CRITICAL_SECTION` on Win64.
const CS_SIZE: usize = 40;

pub(crate) fn write_critical_section_unlocked(
    engine: &mut dyn wie_cpu::CpuEngine,
    critical_section_va: u64,
    spin_count: u64,
) -> Result<()> {
    // RTL_CRITICAL_SECTION on Win64 (40 bytes) — built once on the host stack
    // and pushed in a single mem_write. Was six scalar writes (each locking
    // guest memory and page-walking).
    // Layout:
    //   +0x00 DebugInfo      pointer (0)
    //   +0x08 LockCount      LONG, unlocked = -1 (u32::MAX bit pattern)
    //   +0x0c RecursionCount LONG (0)
    //   +0x10 OwningThread   HANDLE (0)
    //   +0x18 LockSemaphore  HANDLE (0)
    //   +0x20 SpinCount      ULONG_PTR
    let lock_count_off = usize::try_from(CS_LOCK_COUNT).unwrap_or(0);
    let spin_count_off = usize::try_from(CS_SPIN_COUNT).unwrap_or(0);
    let mut buf = [0_u8; CS_SIZE];
    // DebugInfo, RecursionCount, OwningThread, LockSemaphore already zero.
    if let Some(slot) = buf.get_mut(lock_count_off..lock_count_off.saturating_add(4)) {
        slot.copy_from_slice(&u32::MAX.to_le_bytes());
    }
    if let Some(slot) = buf.get_mut(spin_count_off..) {
        slot.copy_from_slice(&spin_count.to_le_bytes());
    }
    engine
        .mem_write(critical_section_va, &buf)
        .context("failed to write RTL_CRITICAL_SECTION init state")
}
/// Handles `KERNEL32.dll!InitializeCriticalSection`.
pub fn handle_initialize_critical_section(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let critical_section_va = engine
        .read_rcx()
        .context("failed to read RCX for InitializeCriticalSection")?;

    if critical_section_va != 0 {
        write_critical_section_unlocked(engine, critical_section_va, 0)?;
    }

    // void return; RAX is unused but cleared for determinism.
    ctx.finish(0)
}
/// `RTL_CRITICAL_SECTION_FLAG_FORCE_DEBUG_INFO` (winnt.h).
const CS_FORCE_DEBUG_INFO: u64 = 0x1000_0000;
/// `sizeof(RTL_CRITICAL_SECTION_DEBUG)` on x64.
const CS_DEBUG_INFO_SIZE: usize = 0x30;

/// Allocate the debug block a caller forced: Wine's CRT stores each lock's name
/// in its `Spare` field without checking the pointer. `DeleteCriticalSection`
/// does not free it, because nothing tells it apart from a guest-owned block.
fn attach_critical_section_debug_info(ctx: &mut HandlerContext<'_>, cs: u64) -> Result<()> {
    let block = ctx
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .alloc_coherent(ctx.engine, CS_DEBUG_INFO_SIZE as u64);
    if block == 0 {
        return Ok(());
    }
    ctx.engine.mem_write(block, &[0_u8; CS_DEBUG_INFO_SIZE])?;
    // `CriticalSection` back-pointer at +0x08; `DebugInfo` is the first field.
    ctx.engine.mem_write(block + 8, &cs.to_le_bytes())?;
    ctx.engine.mem_write(cs, &block.to_le_bytes())?;
    Ok(())
}

/// Handles `KERNEL32.dll!InitializeCriticalSectionEx`.
///
/// Same state as `InitializeCriticalSectionAndSpinCount`: the `dwSpinCount`
/// goes into `RTL_CRITICAL_SECTION.SpinCount`. Of `dwFlags`, only
/// `RTL_CRITICAL_SECTION_FLAG_FORCE_DEBUG_INFO` has an effect.
pub fn handle_initialize_critical_section_ex(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let critical_section_va = engine
        .read_rcx()
        .context("failed to read RCX for InitializeCriticalSectionEx")?;
    let spin_count = engine
        .read_rdx()
        .context("failed to read RDX for InitializeCriticalSectionEx")?;
    let flags = engine
        .read_r8()
        .context("failed to read R8 for InitializeCriticalSectionEx")?;

    if critical_section_va != 0 {
        write_critical_section_unlocked(engine, critical_section_va, spin_count)?;
        if flags & CS_FORCE_DEBUG_INFO != 0 {
            attach_critical_section_debug_info(ctx, critical_section_va)?;
        }
    }

    ctx.finish(1)
}
/// Handles `KERNEL32.dll!TryEnterCriticalSection`.
///
/// Returns nonzero when the caller acquired the lock (or already owns it
/// recursively); 0 when the lock is held by another thread. Never parks.
pub fn handle_try_enter_critical_section(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let cs = engine
        .read_rcx()
        .context("failed to read RCX for TryEnterCriticalSection")?;

    if cs == 0 {
        return ctx.finish(1);
    }
    match try_enter_critical_section_guest(engine, cs, state.kernel.threads.current_tid())? {
        EnterCsResult::Acquired => ctx.finish(1),
        EnterCsResult::NeedPark => ctx.finish(0),
    }
}
/// Handles `KERNEL32.dll!EnterCriticalSection` (reentrant; blocks when needed).
pub fn handle_enter_critical_section(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let cs = engine
        .read_rcx()
        .context("failed to read RCX for EnterCriticalSection")?;

    if cs != 0 {
        let tid = state.kernel.threads.current_tid();
        match try_enter_critical_section_guest(engine, cs, tid)? {
            EnterCsResult::Acquired => lock_acquired(state, tid),
            // The other threads are stopped for good while the process exits:
            // a lock one of them held would never be released.
            EnterCsResult::NeedPark if state.kernel.sync.exits_process(tid) => {
                write_critical_section_unlocked(engine, cs, 0)?;
                let _acquired = try_enter_critical_section_guest(engine, cs, tid)?;
            }
            EnterCsResult::NeedPark => {
                return Err(park_on_lock(engine, state, tid, cs));
            }
        }
    }

    ctx.finish(0)
}
/// Handles `KERNEL32.dll!LeaveCriticalSection`.
pub fn handle_leave_critical_section(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let cs = engine
        .read_rcx()
        .context("failed to read RCX for LeaveCriticalSection")?;

    if cs != 0 {
        let unlocked =
            leave_critical_section_guest(engine, cs, state.kernel.threads.current_tid())?;
        if unlocked {
            // Wake one host waiter (if any) parked on this CS.
            state.kernel.sync.cs_waiters.notify_one(cs);
        }
    }

    ctx.finish(0)
}
/// Handles `KERNEL32.dll!DeleteCriticalSection`.
pub fn handle_delete_critical_section(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let cs = engine
        .read_rcx()
        .context("failed to read RCX for DeleteCriticalSection")?;

    if cs != 0 {
        write_critical_section_unlocked(engine, cs, 0)?;
    }

    ctx.finish(0)
}
/// How long a thread may wait for one guest lock before it is worth a warning.
const LONG_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
/// Guest frames named in that warning.
const LONG_LOCK_WAIT_FRAMES: usize = 12;

/// The park signal of a thread that lost the guest lock at `lock_va`.
///
/// Warns once when the same wait passes [`LONG_LOCK_WAIT`]. No guest holds a
/// lock that long on purpose, and nothing else would tell a lost release from
/// an owner that is stuck itself.
pub(crate) fn park_on_lock(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    tid: u32,
    lock_va: u64,
) -> anyhow::Error {
    let wait = state
        .kernel
        .sync
        .lock_waits
        .entry(tid)
        .and_modify(|wait| {
            if wait.lock_va != lock_va {
                *wait = new_lock_wait(lock_va);
            }
        })
        .or_insert_with(|| new_lock_wait(lock_va));
    // A termination signal stops the primary thread wherever it is, locks and
    // all, so whoever waits for it after that says nothing about the guest.
    if !wait.reported && wait.since.elapsed() >= LONG_LOCK_WAIT && !crate::console::terminating() {
        wait.reported = true;
        report_long_lock_wait(engine, state, tid, lock_va);
    }
    crate::WinApiControlSignal::HostPark {
        reason: crate::HostParkReason::CriticalSection { cs: lock_va },
    }
    .into()
}

fn new_lock_wait(lock_va: u64) -> crate::sync_obj::LockWait {
    crate::sync_obj::LockWait {
        lock_va,
        since: std::time::Instant::now(),
        reported: false,
    }
}

/// How `tid` asks for the SRW lock at `lock_va` when it parks on a refusal.
fn parking_attempt(state: &WinApiState, tid: u32, lock_va: u64) -> SrwAttempt {
    let wait = state.kernel.sync.lock_waits.get(&tid);
    SrwAttempt::Park {
        waited: wait.is_some_and(|wait| wait.lock_va == lock_va),
    }
}

/// `tid` got the lock it asked for: its wait, if it had to wait, is over.
pub(crate) fn lock_acquired(state: &mut WinApiState, tid: u32) {
    if !state.kernel.sync.lock_waits.is_empty() {
        let _ended = state.kernel.sync.lock_waits.remove(&tid);
    }
}

fn report_long_lock_wait(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &WinApiState,
    tid: u32,
    lock_va: u64,
) {
    let place = |va: u64| {
        state.module_for_va(va).map_or_else(
            || format!("{va:#x}"),
            |(module, offset)| format!("{module}+{offset:#x}"),
        )
    };
    let frames: Vec<String> = crate::seh::guest_backtrace(engine, state, LONG_LOCK_WAIT_FRAMES)
        .iter()
        .map(|(rip, _)| place(*rip))
        .collect();
    // The first word is an SRW lock's owner, the third a critical section's:
    // the caller's shape is not known here, so both go out.
    let srw_word = read_u64(engine, lock_va).unwrap_or(0) & !crate::sync_obj::SRW_WAITERS_BIT;
    let cs_counts = read_u64(engine, lock_va.wrapping_add(CS_LOCK_COUNT)).unwrap_or(0);
    let cs_owner = read_u64(engine, lock_va.wrapping_add(CS_OWNING_THREAD)).unwrap_or(0);
    let owner = |word: u64| {
        u32::try_from(word)
            .ok()
            .and_then(|owner| state.kernel.sync.thread_by_tid(owner))
            .map_or("unknown", |thread| {
                if thread.is_finished() {
                    "finished"
                } else {
                    "running"
                }
            })
    };
    tracing::warn!(
        tid = format_args!("{tid:#x}"),
        lock = format_args!("{lock_va:#x} ({})", place(lock_va)),
        srw_word = format_args!("{srw_word:#x} ({})", owner(srw_word)),
        cs_owner = format_args!("{cs_owner:#x} ({})", owner(cs_owner)),
        cs_counts = format_args!("{cs_counts:#x}"),
        lock_waits = ?state
            .kernel
            .sync
            .lock_waits
            .iter()
            .map(|(tid, wait)| format!("{tid:#x}->{:#x}", wait.lock_va))
            .collect::<Vec<_>>(),
        backtrace = %frames.join(" <- "),
        "a guest thread has waited over 2 s for a lock"
    );
}

pub(crate) fn try_enter_critical_section_guest(
    engine: &mut dyn wie_cpu::CpuEngine,
    cs: u64,
    owner_tid: u32,
) -> Result<EnterCsResult> {
    let owner_id = u64::from(owner_tid);

    // Fast path: one soft-translate of the contiguous 16-byte field block
    // (LockCount/RecursionCount/OwningThread) — native field ops instead of
    // ~6 per-access page walks. CRS structs are plain RW guest data, so the
    // write-span is always resolvable when the CS is mapped.
    // SAFETY: host_span validated 16 writable bytes at `cs + 8`; the pointers
    // stay valid for the duration of this call (same contract as mem_copy).
    #[expect(unsafe_code)]
    unsafe {
        if let Some(base) = engine.host_span(cs + CS_LOCK_COUNT, 16, true) {
            let lock = base as *mut u32;
            let recursion = base.add(4) as *mut u32;
            let owner = base.add(8) as *mut u64;
            let owning = *owner;
            if owning == 0 || owning == owner_id {
                if owning == 0 {
                    *lock = 0;
                    *recursion = 1;
                    *owner = owner_id;
                } else {
                    *lock = (*lock).wrapping_add(1);
                    *recursion = (*recursion).wrapping_add(1);
                }
                return Ok(EnterCsResult::Acquired);
            }
            // Contended: park host (session waits on CS queue, then retries).
            return Ok(EnterCsResult::NeedPark);
        }
    }

    let lock_va = checked_address(cs, CS_LOCK_COUNT, "LockCount");
    let recursion_va = checked_address(cs, CS_RECURSION_COUNT, "RecursionCount");
    let owner_va = checked_address(cs, CS_OWNING_THREAD, "OwningThread");

    let owning = read_u64(engine, owner_va).unwrap_or(0);
    let owner_id = u64::from(owner_tid);

    // Unlocked or recursive re-enter by owner.
    if owning == 0 || owning == owner_id {
        let recursion = if owning == 0 {
            1_u32
        } else {
            let prev = read_guest_u32_cs(engine, recursion_va).unwrap_or(0);
            prev.saturating_add(1)
        };
        let lock_count = if owning == 0 {
            0_u32
        } else {
            let prev = read_guest_u32_cs(engine, lock_va).unwrap_or(0);
            prev.saturating_add(1)
        };
        write_guest_u32(engine, lock_va, lock_count)?;
        write_guest_u32(engine, recursion_va, recursion)?;
        write_guest_u64(engine, owner_va, owner_id)?;
        return Ok(EnterCsResult::Acquired);
    }

    // Contended: park host (session waits on CS queue, then retries Enter).
    Ok(EnterCsResult::NeedPark)
}
pub(crate) fn leave_critical_section_guest(
    engine: &mut dyn wie_cpu::CpuEngine,
    cs: u64,
    owner_tid: u32,
) -> Result<bool> {
    let owner_id = u64::from(owner_tid);

    // Fast path: one soft-translate of the 16-byte field block (see enter).
    // SAFETY: host_span validated 16 writable bytes at `cs + 8`.
    #[expect(unsafe_code)]
    unsafe {
        if let Some(base) = engine.host_span(cs + CS_LOCK_COUNT, 16, true) {
            let lock = base as *mut u32;
            let recursion = base.add(4) as *mut u32;
            let owner = base.add(8) as *mut u64;
            if *owner != owner_id {
                // Windows: leaving a CS you do not own is undefined; ignore.
                return Ok(false);
            }
            if *recursion <= 1 {
                *lock = u32::MAX; // -1 unlocked
                *recursion = 0;
                *owner = 0;
                return Ok(true);
            }
            *lock = (*lock).wrapping_sub(1);
            *recursion = (*recursion).wrapping_sub(1);
            return Ok(false);
        }
    }

    let lock_va = checked_address(cs, CS_LOCK_COUNT, "LockCount");
    let recursion_va = checked_address(cs, CS_RECURSION_COUNT, "RecursionCount");
    let owner_va = checked_address(cs, CS_OWNING_THREAD, "OwningThread");

    let owning = read_u64(engine, owner_va).unwrap_or(0);
    let owner_id = u64::from(owner_tid);
    if owning != owner_id {
        // Windows: leaving a CS you do not own is undefined; ignore.
        return Ok(false);
    }

    let recursion = read_guest_u32_cs(engine, recursion_va).unwrap_or(1);
    if recursion <= 1 {
        write_guest_u32(engine, lock_va, u32::MAX)?; // -1 unlocked
        write_guest_u32(engine, recursion_va, 0)?;
        write_guest_u64(engine, owner_va, 0)?;
        Ok(true)
    } else {
        let lock = read_guest_u32_cs(engine, lock_va).unwrap_or(1);
        write_guest_u32(engine, lock_va, lock.saturating_sub(1))?;
        write_guest_u32(engine, recursion_va, recursion.saturating_sub(1))?;
        Ok(false)
    }
}
pub(crate) fn read_guest_u32_cs(engine: &mut dyn wie_cpu::CpuEngine, va: u64) -> Option<u32> {
    let mut bytes = [0_u8; 4];
    engine.mem_read(va, &mut bytes).ok()?;
    Some(u32::from_le_bytes(bytes))
}

// ── Slim reader/writer locks ────────────────────────────────────────────────
//
// A guest `SRWLOCK` is one pointer-sized word. Windows packs the owner pointer
// and a waiter count into it; WIE keeps only the owner (0 = free, otherwise the
// guest TID that holds it), which is all the handlers need: the owner makes a
// recursive acquire and `TryAcquire` agree with a real lock, and a word of 0 is
// the state a guest that only ever zero-initialises its lock sees.
//
// Contention blocks. The handler cannot spin — it runs under the process state
// lock, so the holder could never run its `Release` — and instead reports
// [`crate::HostParkReason::CriticalSection`], which parks the host thread on the
// wait queue of that address exactly as a contended critical section does, then
// re-enters this handler to retry.

/// Handles `KERNEL32.dll!InitializeSRWLock` — put the lock in its unlocked
/// state.
///
/// `void InitializeSRWLock(PSRWLOCK SRWLock)`; `SRWLOCK_INIT` is an all-zero
/// word, so the unlocked state is a zero word and the zeroing here only matters
/// for a guest that re-initializes a lock it already used.
pub fn handle_initialize_srw_lock(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let lock_va = engine
        .read_rcx()
        .context("failed to read RCX for InitializeSRWLock")?;
    if lock_va != 0 {
        write_guest_u64(engine, lock_va, 0).context("failed to zero the SRWLOCK word")?;
    }
    // void return; RAX is unused but cleared for determinism.
    ctx.finish(0)
}

/// The four helpers here are the handler-shaped front ends for the atomic
/// primitives in [`crate::sync_obj`]: the word arithmetic (host `AtomicU64` CAS
/// with a plain read/write fallback, own-lock tolerance, shared reader counting)
/// lives there once, so the detached fast path `wie-runtime` calls and these
/// handlers cannot drift apart in their encoding.
///
/// Take `lock_va` for `owner_id`, reporting whether it is now held by the
/// caller.
///
/// A lock already held by `owner_id` counts as acquired: `SRWLOCK` exclusion is
/// not recursive, but a guest that re-enters its own exclusive lock would
/// otherwise deadlock, and Windows' own `AcquireSRWLockExclusive` on an owned
/// lock is undefined rather than diagnosable.
fn srw_try_acquire(
    engine: &mut dyn wie_cpu::CpuEngine,
    lock_va: u64,
    owner_id: u64,
    attempt: SrwAttempt,
) -> Result<bool> {
    crate::sync_obj::srw_try_acquire_exclusive(engine, lock_va, owner_id, attempt)
}

/// Take `lock_va` *shared*: any number of readers hold it at once, and an
/// exclusive owner — or a waiter — is why a reader can fail to get in.
///
/// `Ok(true)` when the caller now holds the lock shared. A lock held exclusively
/// by the caller itself is reported as acquired (same non-recursive tolerance as
/// [`srw_try_acquire`]), so a guest that mixes the two on one lock cannot
/// deadlock against itself.
fn srw_try_acquire_shared(
    engine: &mut dyn wie_cpu::CpuEngine,
    lock_va: u64,
    owner_id: u64,
    attempt: SrwAttempt,
) -> Result<bool> {
    crate::sync_obj::srw_try_acquire_shared(engine, lock_va, owner_id, attempt)
}

/// Drop a shared hold; the word goes free when the last reader leaves.
///
/// `true` when the word went free (the caller then wakes one parking waiter).
fn srw_release_shared(
    engine: &mut dyn wie_cpu::CpuEngine,
    lock_va: u64,
    owner_id: u64,
) -> Result<bool> {
    crate::sync_obj::srw_release_shared(engine, lock_va, owner_id)
}

/// Release `lock_va` if `owner_id` holds it; `true` when the word went free.
///
/// A release from a thread that does not own the lock is ignored rather than
/// clearing another thread's ownership — Windows calls that undefined, and
/// silently unlocking would corrupt the mutual exclusion instead.
fn srw_release(engine: &mut dyn wie_cpu::CpuEngine, lock_va: u64, owner_id: u64) -> Result<bool> {
    crate::sync_obj::srw_release_exclusive(engine, lock_va, owner_id)
}

/// Handles `KERNEL32.dll!AcquireSRWLockExclusive`.
pub fn handle_acquire_srw_lock_exclusive(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let lock_va = engine
        .read_rcx()
        .context("failed to read RCX for AcquireSRWLockExclusive")?;
    let tid = state.kernel.threads.current_tid();

    let attempt = parking_attempt(state, tid, lock_va);
    if srw_try_acquire(engine, lock_va, u64::from(tid), attempt)? {
        lock_acquired(state, tid);
        return ctx.finish(0);
    }
    Err(park_on_lock(engine, state, tid, lock_va))
}

/// Handles `KERNEL32.dll!TryAcquireSRWLockExclusive` — 1 when the lock was
/// taken, 0 when another thread holds it. Never parks.
pub fn handle_try_acquire_srw_lock_exclusive(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &*ctx.state;
    let lock_va = engine
        .read_rcx()
        .context("failed to read RCX for TryAcquireSRWLockExclusive")?;
    let owner_id = u64::from(state.kernel.threads.current_tid());
    let acquired = srw_try_acquire(engine, lock_va, owner_id, SrwAttempt::Once)?;
    ctx.finish(u64::from(acquired))
}

/// Handles `KERNEL32.dll!ReleaseSRWLockExclusive`.
pub fn handle_release_srw_lock_exclusive(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let lock_va = engine
        .read_rcx()
        .context("failed to read RCX for ReleaseSRWLockExclusive")?;
    let owner_id = u64::from(state.kernel.threads.current_tid());

    if srw_release(engine, lock_va, owner_id)? {
        // Wake one acquirer parked on this address, the same queue a
        // contended critical section parks on (see `srw_try_acquire`).
        state.kernel.sync.cs_waiters.notify_one(lock_va);
    }
    ctx.finish(0)
}

/// Handles `KERNEL32.dll!AcquireSRWLockShared` — the reader side of the same
/// lock, parked on the same address queue when an exclusive holder owns it.
pub fn handle_acquire_srw_lock_shared(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let lock_va = engine
        .read_rcx()
        .context("failed to read RCX for AcquireSRWLockShared")?;
    let tid = state.kernel.threads.current_tid();

    let attempt = parking_attempt(state, tid, lock_va);
    if srw_try_acquire_shared(engine, lock_va, u64::from(tid), attempt)? {
        lock_acquired(state, tid);
        return ctx.finish(0);
    }
    Err(park_on_lock(engine, state, tid, lock_va))
}

/// Handles `KERNEL32.dll!TryAcquireSRWLockShared` — 1 when the lock was taken
/// shared, 0 when an exclusive holder blocks it. Never parks.
pub fn handle_try_acquire_srw_lock_shared(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &*ctx.state;
    let lock_va = engine
        .read_rcx()
        .context("failed to read RCX for TryAcquireSRWLockShared")?;
    let owner_id = u64::from(state.kernel.threads.current_tid());
    let acquired = srw_try_acquire_shared(engine, lock_va, owner_id, SrwAttempt::Once)?;
    ctx.finish(u64::from(acquired))
}

/// Handles `KERNEL32.dll!ReleaseSRWLockShared` — drop one reader, wake a
/// waiter when the last one leaves.
pub fn handle_release_srw_lock_shared(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let lock_va = engine
        .read_rcx()
        .context("failed to read RCX for ReleaseSRWLockShared")?;
    let owner_id = u64::from(state.kernel.threads.current_tid());

    if srw_release_shared(engine, lock_va, owner_id)? {
        state.kernel.sync.cs_waiters.notify_one(lock_va);
    }
    ctx.finish(0)
}

// ── Condition variables ─────────────────────────────────────────────────────
//
// Real blocking Windows condition variables backed by `SyncState::cv_waiters`
// (`CvWaitQueue`) and two-phase re-entry through `SyncState::cv_pending`:
//   1. First entry: atomically release the guest CS/SRW lock (waking any lock
//      waiter), register on `CvWaitQueue` (sampling its broadcast generation),
//      stash `PendingCvWait` for this TID, and return
//      `HostParkReason::ConditionVariable`.
//   2. Re-entry after park: re-acquire the guest CS/SRW lock (parking on
//      `HostParkReason::CriticalSection` if contended), pop `PendingCvWait`,
//      and return `TRUE` (1) if woken or `FALSE` (0) + `ERROR_TIMEOUT` (1460)
//      on timeout.

/// Win32 `ERROR_TIMEOUT` (1460) — returned via `GetLastError` when
/// `SleepConditionVariableCS/SRW` times out.
const ERROR_TIMEOUT: u32 = 1460;
/// `SleepConditionVariableSRW` flag: the SRW lock is held in shared mode.
const CONDITION_VARIABLE_LOCKMODE_SHARED: u32 = 1;

/// Handles `KERNEL32.dll!InitializeConditionVariable` — zero the word.
pub fn handle_initialize_condition_variable(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let variable_va = engine
        .read_rcx()
        .context("failed to read RCX for InitializeConditionVariable")?;
    if variable_va != 0 {
        engine
            .mem_write(variable_va, &0_u64.to_le_bytes())
            .context("failed to zero CONDITION_VARIABLE")?;
    }
    ctx.finish(0)
}

/// Handles `KERNEL32.dll!WakeAllConditionVariable` — wakes all threads parked
/// on this `CONDITION_VARIABLE*`.
pub fn handle_wake_all_condition_variable(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let variable_va = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for WakeAllConditionVariable")?;
    if let Some(queue) = ctx.state.kernel.sync.cv_waiters.get(&variable_va) {
        queue.wake_all();
    }
    ctx.finish(0)
}

/// Handles `KERNEL32.dll!WakeConditionVariable` — wakes one thread parked on
/// this `CONDITION_VARIABLE*`.
pub fn handle_wake_condition_variable(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let variable_va = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for WakeConditionVariable")?;
    if let Some(queue) = ctx.state.kernel.sync.cv_waiters.get(&variable_va) {
        queue.wake_one();
    }
    ctx.finish(0)
}

/// Complete Phase 2 of a `SleepConditionVariable*` wait: re-acquire the lock
/// (parking on `HostParkReason::CriticalSection` if contended) and return
/// `TRUE` (1) if woken or `FALSE` (0) + `ERROR_TIMEOUT` if timed out.
fn finish_cv_reentry(
    ctx: &mut HandlerContext<'_>,
    tid: u32,
    pending: crate::sync_obj::PendingCvWait,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let owner_id = u64::from(tid);
    let acquired = match pending.lock {
        crate::sync_obj::CvLockKind::CriticalSection { cs, recursion } => {
            if cs == 0 {
                true
            } else {
                match try_enter_critical_section_guest(engine, cs, tid)? {
                    EnterCsResult::Acquired => {
                        for _ in 1..recursion {
                            let _ = try_enter_critical_section_guest(engine, cs, tid)?;
                        }
                        true
                    }
                    EnterCsResult::NeedPark => false,
                }
            }
        }
        crate::sync_obj::CvLockKind::SrwExclusive { lock } => {
            let attempt = parking_attempt(state, tid, lock);
            srw_try_acquire(engine, lock, owner_id, attempt)?
        }
        crate::sync_obj::CvLockKind::SrwShared { lock } => {
            let attempt = parking_attempt(state, tid, lock);
            srw_try_acquire_shared(engine, lock, owner_id, attempt)?
        }
    };
    if !acquired {
        let lock_va = match pending.lock {
            crate::sync_obj::CvLockKind::CriticalSection { cs, .. } => cs,
            crate::sync_obj::CvLockKind::SrwExclusive { lock }
            | crate::sync_obj::CvLockKind::SrwShared { lock } => lock,
        };
        return Err(park_on_lock(engine, state, tid, lock_va));
    }
    lock_acquired(state, tid);
    state.kernel.sync.cv_pending.remove(&tid);
    if pending.timed_out {
        state.process.last_error = ERROR_TIMEOUT;
        ctx.finish(0)
    } else {
        ctx.finish(1)
    }
}

/// Handles `KERNEL32.dll!SleepConditionVariableCS`.
pub fn handle_sleep_condition_variable_cs(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let tid = ctx.state.kernel.threads.current_tid();
    if let Some(pending) = ctx.state.kernel.sync.cv_pending.get(&tid).copied() {
        return finish_cv_reentry(ctx, tid, pending);
    }

    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let variable_va = engine
        .read_rcx()
        .context("failed to read RCX for SleepConditionVariableCS")?;
    let cs = engine
        .read_rdx()
        .context("failed to read RDX for SleepConditionVariableCS")?;
    let timeout_ms = low_u32(
        engine
            .read_r8()
            .context("failed to read R8 for SleepConditionVariableCS")?,
        "SleepConditionVariableCS timeout",
    )?;

    if timeout_ms == 0 {
        state.process.last_error = ERROR_TIMEOUT;
        return ctx.finish(0);
    }

    // Release the critical section completely (recording its recursion depth)
    // and wake any thread waiting to enter it.
    let mut recursion = 0_u32;
    if cs != 0 {
        loop {
            recursion = recursion.saturating_add(1);
            if leave_critical_section_guest(engine, cs, tid)? || recursion >= 64 {
                break;
            }
        }
        state.kernel.sync.cs_waiters.notify_one(cs);
    }

    let observed_gen = state.kernel.sync.cv_queue(variable_va).enter();
    state.kernel.sync.cv_pending.insert(
        tid,
        crate::sync_obj::PendingCvWait {
            lock: crate::sync_obj::CvLockKind::CriticalSection {
                cs,
                recursion: recursion.max(1),
            },
            timed_out: false,
        },
    );
    Err(crate::WinApiControlSignal::HostPark {
        reason: crate::HostParkReason::ConditionVariable {
            cv: variable_va,
            observed_gen,
            timeout_ms,
        },
    }
    .into())
}

/// Handles `KERNEL32.dll!SleepConditionVariableSRW`.
pub fn handle_sleep_condition_variable_srw(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let tid = ctx.state.kernel.threads.current_tid();
    if let Some(pending) = ctx.state.kernel.sync.cv_pending.get(&tid).copied() {
        return finish_cv_reentry(ctx, tid, pending);
    }

    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let variable_va = engine
        .read_rcx()
        .context("failed to read RCX for SleepConditionVariableSRW")?;
    let srw_lock = engine
        .read_rdx()
        .context("failed to read RDX for SleepConditionVariableSRW")?;
    let timeout_ms = low_u32(
        engine
            .read_r8()
            .context("failed to read R8 for SleepConditionVariableSRW")?,
        "SleepConditionVariableSRW timeout",
    )?;
    let flags = low_u32(
        engine
            .read_r9()
            .context("failed to read R9 for SleepConditionVariableSRW")?,
        "SleepConditionVariableSRW flags",
    )?;

    if timeout_ms == 0 {
        state.process.last_error = ERROR_TIMEOUT;
        return ctx.finish(0);
    }

    let shared = (flags & CONDITION_VARIABLE_LOCKMODE_SHARED) != 0;
    let owner_id = u64::from(tid);
    if srw_lock != 0 {
        let released = if shared {
            srw_release_shared(engine, srw_lock, owner_id)?
        } else {
            srw_release(engine, srw_lock, owner_id)?
        };
        if released {
            state.kernel.sync.cs_waiters.notify_one(srw_lock);
        }
    }

    let observed_gen = state.kernel.sync.cv_queue(variable_va).enter();
    let lock = if shared {
        crate::sync_obj::CvLockKind::SrwShared { lock: srw_lock }
    } else {
        crate::sync_obj::CvLockKind::SrwExclusive { lock: srw_lock }
    };
    state.kernel.sync.cv_pending.insert(
        tid,
        crate::sync_obj::PendingCvWait {
            lock,
            timed_out: false,
        },
    );
    Err(crate::WinApiControlSignal::HostPark {
        reason: crate::HostParkReason::ConditionVariable {
            cv: variable_va,
            observed_gen,
            timeout_ms,
        },
    }
    .into())
}

// ── Address waits ───────────────────────────────────────────────────────────
//
// `WaitOnAddress` / `WakeByAddressSingle` / `WakeByAddressAll`: the Win32
// futex family. WIE keeps no waiter table keyed by guest address, and the
// shared WinAPI lock must not be held across a park, so the compare half of
// `WaitOnAddress` is real (a value that already differs returns `TRUE`
// immediately) and the block half parks briefly with no lock held and returns
// `TRUE` — a spurious wake Windows explicitly permits, so the guest re-checks
// the value and loops rather than losing a wakeup.

/// Handles `KERNEL32.dll!WaitOnAddress(void *Address, void *CompareAddress,
/// SIZE_T AddressSize, DWORD dwMilliseconds)`.
///
/// Returns `TRUE` as soon as `*Address` differs from `*CompareAddress`
/// (`AddressSize` bytes). A matching value parks for a short slice
/// ([`crate::HostParkReason::WaitOnAddress`]) and returns `TRUE` as a
/// permitted spurious wake; the guest re-checks and re-parks if it still
/// matches. `dwMilliseconds == 0` reports `FALSE` + `ERROR_TIMEOUT` like an
/// expired timeout.
pub fn handle_wait_on_address(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let address_va = engine
        .read_rcx()
        .context("failed to read RCX for WaitOnAddress")?;
    let compare_va = engine
        .read_rdx()
        .context("failed to read RDX for WaitOnAddress")?;
    let size = engine
        .read_r8()
        .context("failed to read R8 for WaitOnAddress")?;
    let timeout_ms = low_u32(
        engine
            .read_r9()
            .context("failed to read R9 for WaitOnAddress")?,
        "WaitOnAddress timeout",
    )?;

    if address_va == 0 || compare_va == 0 || !matches!(size, 1 | 2 | 4 | 8) {
        ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }
    if !crate::ntdll::wait_address_bytes_equal(engine, address_va, compare_va, size)? {
        return ctx.finish(1);
    }
    if timeout_ms == 0 {
        ctx.state.process.last_error = ERROR_TIMEOUT;
        return ctx.finish(0);
    }
    Err(crate::WinApiControlSignal::HostPark {
        reason: crate::HostParkReason::WaitOnAddress { timeout_ms },
    }
    .into())
}

/// Handles `KERNEL32.dll!WakeByAddressSingle(void *Address)` — void.
///
/// With no waiter table keyed by guest address there is nobody to release;
/// parked waiters leave their short spurious-wake slice on their own.
pub fn handle_wake_by_address_single(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _ = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for WakeByAddressSingle")?;
    ctx.finish(0)
}

/// Handles `KERNEL32.dll!WakeByAddressAll(void *Address)` — void; see
/// [`handle_wake_by_address_single`].
pub fn handle_wake_by_address_all(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _ = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for WakeByAddressAll")?;
    ctx.finish(0)
}

pub fn handle_initialize_critical_section_and_spin_count(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let critical_section_va = engine
        .read_rcx()
        .context("failed to read RCX for InitializeCriticalSectionAndSpinCount")?;

    let spin_count = engine
        .read_rdx()
        .context("failed to read RDX for InitializeCriticalSectionAndSpinCount")?;

    if critical_section_va != 0 {
        write_critical_section_unlocked(engine, critical_section_va, spin_count)?;
    }

    ctx.finish(1)
}
/// Handles `KERNEL32.dll!ReleaseMutex`.
///
/// Re-signals the binary-semaphore mutex; returns TRUE. FALSE with
/// `ERROR_INVALID_HANDLE` when the handle is not a mutex.
pub fn handle_release_mutex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine.read_rcx()?;
    let Some(crate::KernelObject::Semaphore(sem)) = state.kernel.sync.object(handle).cloned()
    else {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return ret_u64(engine, 0, "ReleaseMutex");
    };
    let _ = sem.release(1);
    state.process.last_error = 0;
    ret_u64(engine, 1, "ReleaseMutex")
}
/// Alignment mask applied to a `SLIST_ENTRY` pointer: entries are 16-byte
/// aligned, so the low four bits of a stored link belong to the header.
const SLIST_POINTER_MASK: u64 = !0xf;

/// Handles `KERNEL32.dll!InitializeSListHead` — zero the 16-byte `SLIST_HEADER`.
pub fn handle_initialize_slist_head(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let head_va = engine
        .read_rcx()
        .context("failed to read RCX for InitializeSListHead")?;
    if head_va != 0 {
        engine
            .mem_write(head_va, &[0_u8; 16])
            .context("failed to zero SLIST_HEADER")?;
    }
    ctx.finish(0)
}
/// Handles `KERNEL32.dll!InterlockedFlushSList`.
///
/// Returns the first element pointer (low 16-bit tag bits masked off) and
/// resets the 16-byte `SLIST_HEADER` to empty.
///
/// WIE keeps its own encoding of the (opaque to the guest) header: qword 0
/// bits 4..63 hold the first `SLIST_ENTRY`, qword 1 bits 0..15 hold the depth.
/// Windows has shipped three different `SLIST_HEADER` bit layouts, and the
/// guest in this emulator only ever mutates the header through these handlers,
/// so the only requirement is that all of them agree.
pub fn handle_interlocked_flush_slist(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let head_va = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for InterlockedFlushSList")?;
    let mut header = [0_u8; 16];
    if head_va == 0 || ctx.engine.mem_read(head_va, &mut header).is_err() {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let first = u64::from_le_bytes(header[..8].try_into().unwrap_or([0; 8])) & !0xf;
    ctx.engine
        .mem_write(head_va, &[0_u8; 16])
        .context("failed to clear SLIST_HEADER")?;
    ctx.last_error().set_process_last_error(0);
    ctx.finish(first)
}
/// Handles `KERNEL32.dll!InterlockedPushEntrySList`.
///
/// Links `ListEntry` in front of the current head and returns the entry that
/// was previously first (NULL for an empty list). Uses the header encoding
/// documented on [`handle_interlocked_flush_slist`].
pub fn handle_interlocked_push_entry_slist(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let head_va = engine
        .read_rcx()
        .context("failed to read RCX for InterlockedPushEntrySList")?;
    let entry_va = engine
        .read_rdx()
        .context("failed to read RDX for InterlockedPushEntrySList")?;
    let mut header = [0_u8; 16];
    if head_va == 0 || entry_va == 0 || engine.mem_read(head_va, &mut header).is_err() {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let head = u64::from_le_bytes(header[..8].try_into().unwrap_or([0; 8]));
    let previous = head & SLIST_POINTER_MASK;
    // The tag bits of the entry's own link word belong to the encoder; only the
    // pointer field is ours to write.
    let mut link = [0_u8; 8];
    engine
        .mem_read(entry_va, &mut link)
        .context("failed to read SLIST_ENTRY.Next for InterlockedPushEntrySList")?;
    let tagged = previous | (u64::from_le_bytes(link) & !SLIST_POINTER_MASK);
    engine
        .mem_write(entry_va, &tagged.to_le_bytes())
        .context("failed to write SLIST_ENTRY.Next for InterlockedPushEntrySList")?;
    header[..8].copy_from_slice(&(entry_va | (head & !SLIST_POINTER_MASK)).to_le_bytes());
    let depth = u64::from_le_bytes(header[8..].try_into().unwrap_or([0; 8]));
    let depth = (depth & !0xffff) | ((depth & 0xffff).wrapping_add(1) & 0xffff);
    header[8..].copy_from_slice(&depth.to_le_bytes());
    engine
        .mem_write(head_va, &header)
        .context("failed to write SLIST_HEADER for InterlockedPushEntrySList")?;
    ctx.last_error().set_process_last_error(0);
    ctx.finish(previous)
}

/// Handles `KERNEL32.dll!InterlockedPopEntrySList`.
///
/// Unlinks and returns the first entry, NULL when the list is empty. Uses the
/// header encoding documented on [`handle_interlocked_flush_slist`].
pub fn handle_interlocked_pop_entry_slist(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let head_va = engine
        .read_rcx()
        .context("failed to read RCX for InterlockedPopEntrySList")?;
    let mut header = [0_u8; 16];
    if head_va == 0 || engine.mem_read(head_va, &mut header).is_err() {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let head = u64::from_le_bytes(header[..8].try_into().unwrap_or([0; 8]));
    let first = head & SLIST_POINTER_MASK;
    if first == 0 {
        ctx.last_error().set_process_last_error(0);
        return ctx.finish(0);
    }
    let mut link = [0_u8; 8];
    engine
        .mem_read(first, &mut link)
        .context("failed to read SLIST_ENTRY.Next for InterlockedPopEntrySList")?;
    let next = u64::from_le_bytes(link) & SLIST_POINTER_MASK;
    header[..8].copy_from_slice(&(next | (head & !SLIST_POINTER_MASK)).to_le_bytes());
    let depth = u64::from_le_bytes(header[8..].try_into().unwrap_or([0; 8]));
    let depth = (depth & !0xffff) | ((depth & 0xffff).saturating_sub(1) & 0xffff);
    header[8..].copy_from_slice(&depth.to_le_bytes());
    engine
        .mem_write(head_va, &header)
        .context("failed to write SLIST_HEADER for InterlockedPopEntrySList")?;
    ctx.last_error().set_process_last_error(0);
    ctx.finish(first)
}

/// Handles `KERNEL32.dll!QueryDepthSList`.
///
/// Returns the depth of the list; 0 for an unreadable header.
pub fn handle_query_depth_slist(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let head_va = engine
        .read_rcx()
        .context("failed to read RCX for QueryDepthSList")?;
    let mut header = [0_u8; 16];
    if head_va == 0 || engine.mem_read(head_va, &mut header).is_err() {
        return ctx.finish(0);
    }
    let depth = u64::from_le_bytes(header[8..].try_into().unwrap_or([0; 8])) & 0xffff;
    ctx.finish(depth)
}

/// Handles `KERNEL32.dll!WaitForSingleObjectEx` — same semantics as
/// `WaitForSingleObject`; the `bAlertable` flag is accepted and ignored.
pub fn handle_wait_for_single_object_ex(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    handle_wait_for_single_object(ctx)
}
pub fn handle_release_semaphore(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine.read_rcx()?;
    let release_raw = engine.read_rdx()?;
    let prev_out = engine.read_r8()?;
    let release = i32::from_le_bytes(
        u32::try_from(release_raw & 0xffff_ffff)
            .unwrap_or(0)
            .to_le_bytes(),
    );
    let Some(crate::KernelObject::Semaphore(sem)) = state.kernel.sync.object(handle).cloned()
    else {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return ret_u64(engine, 0, "ReleaseSemaphore");
    };
    if let Some(prev) = sem.release(release) {
        if prev_out != 0 {
            let prev_u = u32::from_ne_bytes(prev.to_ne_bytes());
            write_guest_u32(engine, prev_out, prev_u)?;
        }
        // Releasing units is a signal: fire any registered threadpool wait.
        crate::kernel32::os_floor::poll_threadpool_for_signal(engine, state, handle);
        state.process.last_error = 0;
        ret_u64(engine, 1, "ReleaseSemaphore")
    } else {
        state.process.last_error = ERROR_TOO_MANY_POSTS;
        ret_u64(engine, 0, "ReleaseSemaphore")
    }
}
pub fn handle_wait_for_multiple_objects(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let count = low_u32(engine.read_rcx()?, "WaitForMultipleObjects count")?;
    let handles_va = engine.read_rdx()?;
    let wait_all = (engine.read_r8()? & 0xffff_ffff) != 0;
    let timeout_raw = engine.read_r9()?;
    let timeout_ms = u32::try_from(timeout_raw & u64::from(u32::MAX)).unwrap_or(0);

    let count_usize = usize::try_from(count).unwrap_or(usize::MAX);
    if count == 0 || handles_va == 0 || count_usize > crate::MAXIMUM_WAIT_OBJECTS {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        return ret_u64(
            engine,
            u64::from(crate::WAIT_FAILED),
            "WaitForMultipleObjects",
        );
    }

    let mut handles = Vec::with_capacity(count_usize);
    for i in 0..count {
        let handle_va = handles_va.wrapping_add(u64::from(i).wrapping_mul(8));
        handles.push(read_u64(engine, handle_va)?);
    }

    // Fast path: already satisfied (no host park).
    if let Some(targets) = state.kernel.sync.wait_targets(&handles) {
        let result = crate::wait_multiple(&targets, wait_all, 0);
        if result != crate::WAIT_TIMEOUT {
            state.process.last_error = 0;
            return ret_u64(engine, u64::from(result), "WaitForMultipleObjects");
        }
    } else {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return ret_u64(
            engine,
            u64::from(crate::WAIT_FAILED),
            "WaitForMultipleObjects",
        );
    }

    if timeout_ms == 0 {
        state.process.last_error = 0;
        return ret_u64(
            engine,
            u64::from(crate::WAIT_TIMEOUT),
            "WaitForMultipleObjects",
        );
    }

    // Stash args per waiter TID; HostPark reason stays small/Copy.
    let waiter = state.kernel.threads.current_tid();
    state.kernel.sync.multi_wait.insert(
        waiter,
        crate::sync_obj::MultiWaitRequest {
            handles,
            wait_all,
            timeout_ms,
        },
    );
    Err(crate::WinApiControlSignal::HostPark {
        reason: crate::HostParkReason::WaitMultiple,
    }
    .into())
}
/// Handles `KERNEL32.dll!SignalObjectAndWait` — wait on the event then return.
pub fn handle_signal_object_and_wait(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let signal_handle = engine.read_rcx()?;
    let wait_handle = engine.read_rdx()?;
    let _timeout = engine.read_r8()?;
    // Signal first object (only handles events).
    if let Some(crate::KernelObject::Event(e)) = state.kernel.sync.object(signal_handle) {
        e.set();
    }
    // Wait on the second object (only handles events).
    match state.kernel.sync.object(wait_handle) {
        Some(crate::KernelObject::Event(e)) => {
            if e.wait(0) {
                state.process.last_error = 0;
                return ctx.finish(u64::from(crate::WAIT_OBJECT_0));
            }
        }
        Some(crate::KernelObject::Thread(t)) if t.is_finished() => {
            state.process.last_error = 0;
            return ctx.finish(u64::from(crate::WAIT_OBJECT_0));
        }
        None => {
            state.process.last_error = ERROR_INVALID_HANDLE;
            return ctx.finish(u64::from(crate::WAIT_FAILED));
        }
        _ => {}
    }
    // Not immediately signaled, park the host.
    Err(crate::WinApiControlSignal::HostPark {
        reason: crate::HostParkReason::WaitObject {
            handle: wait_handle,
            timeout_ms: u32::try_from(engine.read_r8()? & u64::from(u32::MAX)).unwrap_or(0),
        },
    }
    .into())
}
/// The native `op` on the 4-byte guest cell at `addr`, through the backend's
/// own atomic access when it hands out no host span (the `vm` backend). `None`
/// when it cannot; `op` did not run and the caller falls back to a plain
/// read/write.
///
/// Never a read followed by a write when the backend can do better: the cell
/// is ordinary guest memory that other vCPUs update with inline `lock`
/// instructions, which never take the WinAPI lock, so the pair loses their
/// updates. Nor a compare-and-swap retry loop: a vCPU spinning on the word
/// wins nearly every round against it.
fn backend_atomic_i32(
    engine: &mut dyn wie_cpu::CpuEngine,
    addr: u64,
    op: impl FnOnce(&std::sync::atomic::AtomicI32) -> i32,
) -> Option<i32> {
    let mut op = Some(op);
    engine
        .mem_atomic_i32(addr, &mut |cell| op.take().map_or(0, |op| op(cell)))
        .ok()
}

/// The 8-byte twin of [`backend_atomic_i32`].
fn backend_atomic_i64(
    engine: &mut dyn wie_cpu::CpuEngine,
    addr: u64,
    op: impl FnOnce(&std::sync::atomic::AtomicI64) -> i64,
) -> Option<i64> {
    let mut op = Some(op);
    engine
        .mem_atomic_i64(addr, &mut |cell| op.take().map_or(0, |op| op(cell)))
        .ok()
}

pub(crate) fn interlocked_i32(
    engine: &mut dyn wie_cpu::CpuEngine,
    addr: u64,
    op: impl FnOnce(&std::sync::atomic::AtomicI32) -> i32,
    slow: impl FnOnce(i32) -> i32,
) -> Result<i32> {
    if addr == 0 {
        anyhow::bail!("Interlocked* null destination");
    }
    // Fast path: 4-byte aligned host span → true host atomic (ARM LDXR/STXR).
    if addr.is_multiple_of(4)
        && let Some(host) = engine.host_span(addr, 4, true)
    {
        // SAFETY: host_span checked SPC+arena; guest VA alignment implies host
        // alignment for soft-translate (offset preserved). Pointer lives while
        // GuestMemory (engine) is borrowed exclusively here.
        #[expect(unsafe_code)]
        let atom = unsafe { &*(host.cast::<std::sync::atomic::AtomicI32>()) };
        return Ok(op(atom));
    }
    if addr.is_multiple_of(4)
        && let Some(value) = backend_atomic_i32(engine, addr, op)
    {
        return Ok(value);
    }
    // Slow path: emulate via ordinary guest load/store.
    let mut bytes = [0_u8; 4];
    engine
        .mem_read(addr, &mut bytes)
        .context("Interlocked* slow-path read")?;
    let old = i32::from_le_bytes(bytes);
    let new = slow(old);
    engine
        .mem_write(addr, &new.to_le_bytes())
        .context("Interlocked* slow-path write")?;
    Ok(new)
}
pub(crate) fn interlocked_i32_prev(
    engine: &mut dyn wie_cpu::CpuEngine,
    addr: u64,
    op: impl FnOnce(&std::sync::atomic::AtomicI32) -> i32,
    slow: impl FnOnce(i32) -> (i32 /*prev*/, i32 /*new*/),
) -> Result<i32> {
    if addr == 0 {
        anyhow::bail!("Interlocked* null destination");
    }
    if addr.is_multiple_of(4)
        && let Some(host) = engine.host_span(addr, 4, true)
    {
        #[expect(unsafe_code)]
        let atom = unsafe { &*(host.cast::<std::sync::atomic::AtomicI32>()) };
        return Ok(op(atom));
    }
    if addr.is_multiple_of(4)
        && let Some(value) = backend_atomic_i32(engine, addr, op)
    {
        return Ok(value);
    }
    let mut bytes = [0_u8; 4];
    engine
        .mem_read(addr, &mut bytes)
        .context("Interlocked* slow-path read")?;
    let old = i32::from_le_bytes(bytes);
    let (prev, new) = slow(old);
    engine
        .mem_write(addr, &new.to_le_bytes())
        .context("Interlocked* slow-path write")?;
    Ok(prev)
}
pub(crate) fn interlocked_i64(
    engine: &mut dyn wie_cpu::CpuEngine,
    addr: u64,
    op: impl FnOnce(&std::sync::atomic::AtomicI64) -> i64,
    slow: impl FnOnce(i64) -> i64,
) -> Result<i64> {
    if addr == 0 {
        anyhow::bail!("Interlocked*64 null destination");
    }
    if addr.is_multiple_of(8)
        && let Some(host) = engine.host_span(addr, 8, true)
    {
        #[expect(unsafe_code)]
        let atom = unsafe { &*(host.cast::<std::sync::atomic::AtomicI64>()) };
        return Ok(op(atom));
    }
    if addr.is_multiple_of(8)
        && let Some(value) = backend_atomic_i64(engine, addr, op)
    {
        return Ok(value);
    }
    let mut bytes = [0_u8; 8];
    engine
        .mem_read(addr, &mut bytes)
        .context("Interlocked*64 slow-path read")?;
    let old = i64::from_le_bytes(bytes);
    let new = slow(old);
    engine
        .mem_write(addr, &new.to_le_bytes())
        .context("Interlocked*64 slow-path write")?;
    Ok(new)
}
pub(crate) fn interlocked_i64_prev(
    engine: &mut dyn wie_cpu::CpuEngine,
    addr: u64,
    op: impl FnOnce(&std::sync::atomic::AtomicI64) -> i64,
    slow: impl FnOnce(i64) -> (i64, i64),
) -> Result<i64> {
    if addr == 0 {
        anyhow::bail!("Interlocked*64 null destination");
    }
    if addr.is_multiple_of(8)
        && let Some(host) = engine.host_span(addr, 8, true)
    {
        #[expect(unsafe_code)]
        let atom = unsafe { &*(host.cast::<std::sync::atomic::AtomicI64>()) };
        return Ok(op(atom));
    }
    if addr.is_multiple_of(8)
        && let Some(value) = backend_atomic_i64(engine, addr, op)
    {
        return Ok(value);
    }
    let mut bytes = [0_u8; 8];
    engine
        .mem_read(addr, &mut bytes)
        .context("Interlocked*64 slow-path read")?;
    let old = i64::from_le_bytes(bytes);
    let (prev, new) = slow(old);
    engine
        .mem_write(addr, &new.to_le_bytes())
        .context("Interlocked*64 slow-path write")?;
    Ok(prev)
}
pub(crate) fn handle_interlocked_increment(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    use std::sync::atomic::Ordering;
    let engine = &mut *ctx.engine;
    let addr = engine.read_rcx().context("InterlockedIncrement RCX")?;
    let new = interlocked_i32(
        engine,
        addr,
        |a| a.fetch_add(1, Ordering::SeqCst).wrapping_add(1),
        |old| old.wrapping_add(1),
    )?;
    ctx.finish(i32_to_rax(new))
}
pub(crate) fn handle_interlocked_decrement(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    use std::sync::atomic::Ordering;
    let engine = &mut *ctx.engine;
    let addr = engine.read_rcx().context("InterlockedDecrement RCX")?;
    let new = interlocked_i32(
        engine,
        addr,
        |a| a.fetch_sub(1, Ordering::SeqCst).wrapping_sub(1),
        |old| old.wrapping_sub(1),
    )?;
    ctx.finish(i32_to_rax(new))
}
pub(crate) fn handle_interlocked_exchange(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    use std::sync::atomic::Ordering;
    let engine = &mut *ctx.engine;
    let addr = engine.read_rcx().context("InterlockedExchange RCX")?;
    // RDX carries the new LONG (low 32 bits).
    let value = trunc_i32(engine.read_rdx()?);
    let prev = interlocked_i32_prev(
        engine,
        addr,
        |a| a.swap(value, Ordering::SeqCst),
        |old| (old, value),
    )?;
    ctx.finish(i32_to_rax(prev))
}
pub(crate) fn handle_interlocked_compare_exchange(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    use std::sync::atomic::Ordering;
    let engine = &mut *ctx.engine;
    let addr = engine.read_rcx()?;
    let exchange = trunc_i32(engine.read_rdx()?);
    let comparand = trunc_i32(engine.read_r8()?);
    let prev = interlocked_i32_prev(
        engine,
        addr,
        |a| match a.compare_exchange(comparand, exchange, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(v) | Err(v) => v,
        },
        |old| {
            if old == comparand {
                (old, exchange)
            } else {
                (old, old)
            }
        },
    )?;
    ctx.finish(i32_to_rax(prev))
}
pub(crate) fn handle_interlocked_exchange_add(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    use std::sync::atomic::Ordering;
    let engine = &mut *ctx.engine;
    let addr = engine.read_rcx()?;
    let addend = trunc_i32(engine.read_rdx()?);
    let prev = interlocked_i32_prev(
        engine,
        addr,
        |a| a.fetch_add(addend, Ordering::SeqCst),
        |old| (old, old.wrapping_add(addend)),
    )?;
    ctx.finish(i32_to_rax(prev))
}
pub(crate) fn handle_interlocked_increment64(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    use std::sync::atomic::Ordering;
    let engine = &mut *ctx.engine;
    let addr = engine.read_rcx()?;
    let new = interlocked_i64(
        engine,
        addr,
        |a| a.fetch_add(1, Ordering::SeqCst).wrapping_add(1),
        |old| old.wrapping_add(1),
    )?;
    ctx.finish(i64_to_rax(new))
}
pub(crate) fn handle_interlocked_decrement64(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    use std::sync::atomic::Ordering;
    let engine = &mut *ctx.engine;
    let addr = engine.read_rcx()?;
    let new = interlocked_i64(
        engine,
        addr,
        |a| a.fetch_sub(1, Ordering::SeqCst).wrapping_sub(1),
        |old| old.wrapping_sub(1),
    )?;
    ctx.finish(i64_to_rax(new))
}
pub(crate) fn handle_interlocked_exchange64(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    use std::sync::atomic::Ordering;
    let engine = &mut *ctx.engine;
    let addr = engine.read_rcx()?;
    let value = i64::from_le_bytes(engine.read_rdx()?.to_le_bytes());
    let prev = interlocked_i64_prev(
        engine,
        addr,
        |a| a.swap(value, Ordering::SeqCst),
        |old| (old, value),
    )?;
    ctx.finish(i64_to_rax(prev))
}
pub(crate) fn handle_interlocked_compare_exchange64(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    use std::sync::atomic::Ordering;
    let engine = &mut *ctx.engine;
    let addr = engine.read_rcx()?;
    let exchange = i64::from_le_bytes(engine.read_rdx()?.to_le_bytes());
    let comparand = i64::from_le_bytes(engine.read_r8()?.to_le_bytes());
    let prev = interlocked_i64_prev(
        engine,
        addr,
        |a| match a.compare_exchange(comparand, exchange, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(v) | Err(v) => v,
        },
        |old| {
            if old == comparand {
                (old, exchange)
            } else {
                (old, old)
            }
        },
    )?;
    ctx.finish(i64_to_rax(prev))
}
pub(crate) fn handle_interlocked_exchange_add64(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    use std::sync::atomic::Ordering;
    let engine = &mut *ctx.engine;
    let addr = engine.read_rcx()?;
    let addend = i64::from_le_bytes(engine.read_rdx()?.to_le_bytes());
    let prev = interlocked_i64_prev(
        engine,
        addr,
        |a| a.fetch_add(addend, Ordering::SeqCst),
        |old| (old, old.wrapping_add(addend)),
    )?;
    ctx.finish(i64_to_rax(prev))
}
pub(crate) fn handle_wait_for_single_object(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine.read_rcx()?;
    let timeout_raw = engine.read_rdx()?;
    let timeout_ms = u32::try_from(timeout_raw & u64::from(u32::MAX)).unwrap_or(0);

    if false {
        let kind = match state.kernel.sync.object(handle) {
            Some(crate::KernelObject::Thread(t)) => {
                format!("Thread(tid={:#x},fin={})", t.tid, t.is_finished())
            }
            Some(crate::KernelObject::Event(e)) => format!("Event(manual={})", e.manual_reset),
            Some(crate::KernelObject::Semaphore(_)) => "Sem".into(),
            Some(crate::KernelObject::FileMapping(_)) => "Map".into(),
            Some(crate::KernelObject::DirectoryWatch(d)) => {
                format!(
                    "DirWatch(pending={})",
                    d.pending.lock().map_or(0, |g| g.len())
                )
            }
            Some(crate::KernelObject::Process(p)) => {
                format!("Process(pid={},fin={})", p.pid, p.is_finished())
            }
            None => "INVALID".into(),
        };
        tracing::error!(
            handle = format_args!("{handle:#x}"),
            timeout_ms = format_args!("{timeout_ms:#x}"),
            kind = %kind,
            active_tid = format_args!("{:#x}", state.kernel.threads.current_tid()),
            pending = state.kernel.sync.pending_spawns.len(),
            "[mt] WaitForSingleObject"
        );
    }

    // Fast path: already signaled — no park.
    match state.kernel.sync.object(handle) {
        Some(crate::KernelObject::Thread(t)) => {
            if t.is_finished() {
                state.process.last_error = 0;
                return ctx.finish(u64::from(crate::WAIT_OBJECT_0));
            }
        }
        Some(crate::KernelObject::Event(e)) => {
            if e.wait(0) {
                state.process.last_error = 0;
                return ctx.finish(u64::from(crate::WAIT_OBJECT_0));
            }
        }
        Some(crate::KernelObject::Semaphore(s)) => {
            if s.try_acquire() {
                state.process.last_error = 0;
                return ctx.finish(u64::from(crate::WAIT_OBJECT_0));
            }
        }
        Some(crate::KernelObject::DirectoryWatch(d)) => {
            if d.try_wait() {
                state.process.last_error = 0;
                return ctx.finish(u64::from(crate::WAIT_OBJECT_0));
            }
        }
        Some(crate::KernelObject::Process(p)) => {
            if p.is_finished() {
                state.process.last_error = 0;
                return ctx.finish(u64::from(crate::WAIT_OBJECT_0));
            }
        }
        // File mappings are not waitable: treat like an invalid wait handle.
        Some(crate::KernelObject::FileMapping(_)) => {
            state.process.last_error = ERROR_INVALID_HANDLE;
            return ctx.finish(u64::from(crate::WAIT_FAILED));
        }
        None => {
            state.process.last_error = ERROR_INVALID_HANDLE;
            return ctx.finish(u64::from(crate::WAIT_FAILED));
        }
    }

    // Need to park host (drop CPU) then wait.
    Err(crate::WinApiControlSignal::HostPark {
        reason: crate::HostParkReason::WaitObject { handle, timeout_ms },
    }
    .into())
}
pub fn resolve_wait_target(
    state: &WinApiState,
    handle: u64,
) -> Option<crate::sync_obj::WaitTarget> {
    state.kernel.sync.wait_target(handle)
}
pub fn resolve_cs_queue(
    state: &mut WinApiState,
    cs: u64,
) -> std::sync::Arc<crate::sync_obj::CsWaitQueue> {
    state.kernel.sync.cs_queue(cs)
}
pub(crate) fn handle_set_event(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine.read_rcx()?;
    let is_event = match state.kernel.sync.object(handle) {
        Some(crate::KernelObject::Event(e)) => {
            tracing::debug!(
                handle = format_args!("{handle:#x}"),
                manual = e.manual_reset,
                active_tid = format_args!("{:#x}", state.kernel.threads.current_tid()),
                "SetEvent"
            );
            e.set();
            true
        }
        _ => false,
    };
    if is_event {
        // A signal is what queues a registered threadpool wait's callback, which
        // is host work: fire it here, before the guest thread returns.
        crate::kernel32::os_floor::poll_threadpool_for_signal(engine, state, handle);
        state.process.last_error = 0;
        ctx.finish(1)
    } else {
        state.process.last_error = ERROR_INVALID_HANDLE;
        ctx.finish(0)
    }
}
pub(crate) fn handle_reset_event(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine.read_rcx()?;
    let is_event = match state.kernel.sync.object(handle) {
        Some(crate::KernelObject::Event(e)) => {
            e.reset();
            true
        }
        _ => false,
    };
    if is_event {
        state.process.last_error = 0;
        ctx.finish(1)
    } else {
        state.process.last_error = ERROR_INVALID_HANDLE;
        ctx.finish(0)
    }
}
pub(crate) fn handle_flush_instruction_cache(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _process = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for FlushInstructionCache")?;
    let base = ctx
        .engine
        .read_rdx()
        .context("failed to read RDX for FlushInstructionCache")?;
    let size = ctx
        .engine
        .read_r8()
        .context("failed to read R8 for FlushInstructionCache")?;
    let size_usize = usize::try_from(size).unwrap_or(usize::MAX);
    if size_usize == usize::MAX && size != 0 {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let flushed = ctx.engine.flush_instruction_cache(base, size_usize);
    match flushed {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use wie_cpu::CpuEngine;

    /// Guest address of the 8-byte `SRWLOCK` / `CONDITION_VARIABLE`.
    const LOCK_VA: u64 = 0x3000;

    fn write_regs(engine: &mut wie_cpu::IcedCpu, rcx: u64, rdx: u64, r8: u64) {
        engine.write_rcx(rcx).ok();
        engine.write_rdx(rdx).ok();
        engine.write_r8(r8).ok();
    }

    fn read_lock(engine: &mut wie_cpu::IcedCpu) -> u64 {
        let mut bytes = [0_u8; 8];
        engine.mem_read(LOCK_VA, &mut bytes).expect("read lock");
        u64::from_le_bytes(bytes)
    }

    /// The exclusive lock is one owner word: acquire records the caller's TID,
    /// release clears it, and a second acquire after release succeeds again.
    #[test]
    fn srw_lock_exclusive_round_trips_the_owner_word() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let tid = u64::from(state.kernel.threads.current_tid());

        write_regs(&mut engine, LOCK_VA, 0, 0);
        crate::kernel32::handle_acquire_srw_lock_exclusive(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("AcquireSRWLockExclusive");
        assert_eq!(read_lock(&mut engine), tid, "the caller owns the lock");

        // Re-entering the lock already held by the caller does not park.
        crate::kernel32::handle_acquire_srw_lock_exclusive(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("recursive AcquireSRWLockExclusive");

        write_regs(&mut engine, LOCK_VA, 0, 0);
        crate::kernel32::handle_release_srw_lock_exclusive(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("ReleaseSRWLockExclusive");
        assert_eq!(read_lock(&mut engine), 0, "the word is free again");

        let acquired = crate::kernel32::handle_try_acquire_srw_lock_exclusive(
            &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
        )
        .expect("TryAcquireSRWLockExclusive");
        assert_eq!(acquired.return_value, 1);
        assert_eq!(read_lock(&mut engine), tid);
    }

    /// A lock held by another thread is not silently stolen: `TryAcquire`
    /// reports 0 and leaves the owner word alone.
    #[test]
    fn try_acquire_reports_a_lock_held_by_another_thread() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        engine
            .mem_write(LOCK_VA, &0x9999_u64.to_le_bytes())
            .expect("seed a foreign owner");

        write_regs(&mut engine, LOCK_VA, 0, 0);
        let acquired = crate::kernel32::handle_try_acquire_srw_lock_exclusive(
            &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
        )
        .expect("TryAcquireSRWLockExclusive");

        assert_eq!(acquired.return_value, 0);
        assert_eq!(read_lock(&mut engine), 0x9999);
    }

    /// `InitializeSRWLock` puts the word in its unlocked state, and two readers
    /// then hold the lock at once — the reader count is what makes shared
    /// acquisition real rather than a second name for the exclusive path.
    #[test]
    fn srw_lock_shared_admits_multiple_readers() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        engine
            .mem_write(LOCK_VA, &0xdead_beef_u64.to_le_bytes())
            .expect("seed a dirty lock");

        write_regs(&mut engine, LOCK_VA, 0, 0);
        crate::kernel32::handle_initialize_srw_lock(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("InitializeSRWLock");
        assert_eq!(read_lock(&mut engine), 0, "an initialized lock is free");

        for _ in 0..2 {
            write_regs(&mut engine, LOCK_VA, 0, 0);
            crate::kernel32::handle_acquire_srw_lock_shared(&mut HandlerContext::new(
                &mut engine,
                test_environment(),
                &mut state,
            ))
            .expect("AcquireSRWLockShared");
        }
        // Two readers: `1 | readers << 1` with readers == 2.
        assert_eq!(read_lock(&mut engine), 1 | (2_u64 << 1));

        // An exclusive acquirer is blocked by the readers and parks.
        write_regs(&mut engine, LOCK_VA, 0, 0);
        let blocked = crate::kernel32::handle_try_acquire_srw_lock_exclusive(
            &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
        )
        .expect("TryAcquireSRWLockExclusive");
        assert_eq!(blocked.return_value, 0, "readers block the writer");

        for expected in [1 | (1_u64 << 1), 0] {
            write_regs(&mut engine, LOCK_VA, 0, 0);
            crate::kernel32::handle_release_srw_lock_shared(&mut HandlerContext::new(
                &mut engine,
                test_environment(),
                &mut state,
            ))
            .expect("ReleaseSRWLockShared");
            assert_eq!(read_lock(&mut engine), expected);
        }

        // The word is free again, so the writer gets in.
        write_regs(&mut engine, LOCK_VA, 0, 0);
        let acquired = crate::kernel32::handle_try_acquire_srw_lock_exclusive(
            &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
        )
        .expect("TryAcquireSRWLockExclusive");
        assert_eq!(acquired.return_value, 1);
        assert_eq!(
            read_lock(&mut engine),
            u64::from(state.kernel.threads.current_tid()),
            "the exclusive owner is the TID, which is always even"
        );
    }

    /// The condition variable is a word the handlers zero and never set; a
    /// wait completes immediately with `WAIT_OBJECT_0` rather than blocking.
    #[test]
    fn condition_variable_initialize_and_wait_complete_immediately() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        engine
            .mem_write(LOCK_VA, &0xdead_beef_u64.to_le_bytes())
            .expect("seed a dirty condition variable");

        write_regs(&mut engine, LOCK_VA, 0, 0);
        crate::kernel32::handle_initialize_condition_variable(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("InitializeConditionVariable");
        assert_eq!(read_lock(&mut engine), 0);

        // Initialize + enter a CS at 0x4000, then sleep on the CV: Phase 1
        // releases the CS and parks with HostParkReason::ConditionVariable.
        let cs_va = 0x4000_u64;
        write_regs(&mut engine, cs_va, 0, 0);
        crate::kernel32::handle_initialize_critical_section(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("InitializeCriticalSection");
        write_regs(&mut engine, cs_va, 0, 0);
        crate::kernel32::handle_enter_critical_section(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("EnterCriticalSection");

        write_regs(&mut engine, LOCK_VA, cs_va, 0xffff_ffff);
        let park_err = crate::kernel32::handle_sleep_condition_variable_cs(
            &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
        )
        .expect_err("Phase 1 must park");
        let Some(crate::WinApiControlSignal::HostPark {
            reason:
                crate::HostParkReason::ConditionVariable {
                    cv,
                    observed_gen,
                    timeout_ms,
                },
        }) = park_err.downcast_ref()
        else {
            panic!("expected HostParkReason::ConditionVariable, got {park_err:?}");
        };
        assert_eq!(*cv, LOCK_VA);
        assert_eq!(*timeout_ms, crate::INFINITE);

        // WakeAllConditionVariable wakes the queued waiter without losing it.
        write_regs(&mut engine, LOCK_VA, 0, 0);
        crate::kernel32::handle_wake_all_condition_variable(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("WakeAllConditionVariable");
        let queue = state.kernel.sync.cv_queue(LOCK_VA);
        let woken = queue.wait(
            *observed_gen,
            50,
            std::time::Duration::from_millis(50),
            || false,
        );
        assert!(woken, "WakeAllConditionVariable must satisfy wait");
        let tid = state.kernel.threads.current_tid();
        state.kernel.sync.finish_cv_park(tid, woken);

        // Phase 2 re-acquires the CS and returns TRUE (1).
        write_regs(&mut engine, LOCK_VA, cs_va, 0xffff_ffff);
        let done = crate::kernel32::handle_sleep_condition_variable_cs(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("Phase 2 re-entry");
        assert_eq!(
            done.return_value, 1,
            "woken SleepConditionVariableCS returns TRUE"
        );
    }

    /// `SleepConditionVariableSRW` releases and re-acquires the SRW lock
    /// (exclusive or shared), wakes on `WakeConditionVariable`, and reports
    /// `FALSE` + `ERROR_TIMEOUT` on timeout.
    #[test]
    fn srw_condition_variable_wait_and_wake_round_trip() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let srw_va = LOCK_VA + 8;

        // Acquire SRW exclusively, then sleep on CV.
        write_regs(&mut engine, srw_va, 0, 0);
        crate::kernel32::handle_acquire_srw_lock_exclusive(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("AcquireSRWLockExclusive");

        write_regs(&mut engine, LOCK_VA, srw_va, 0xffff_ffff);
        engine.write_r9(0).ok();
        let park_err = crate::kernel32::handle_sleep_condition_variable_srw(
            &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
        )
        .expect_err("Phase 1 must park");
        let Some(crate::WinApiControlSignal::HostPark {
            reason: crate::HostParkReason::ConditionVariable { observed_gen, .. },
        }) = park_err.downcast_ref()
        else {
            panic!("expected HostParkReason::ConditionVariable");
        };

        // WakeConditionVariable wakes one waiter.
        write_regs(&mut engine, LOCK_VA, 0, 0);
        let wake_res = crate::kernel32::handle_wake_condition_variable(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("WakeConditionVariable");
        assert_eq!(wake_res.return_value, 0);

        let queue = state.kernel.sync.cv_queue(LOCK_VA);
        assert!(queue.wait(
            *observed_gen,
            50,
            std::time::Duration::from_millis(50),
            || false
        ));
        let tid = state.kernel.threads.current_tid();
        state.kernel.sync.finish_cv_park(tid, true);

        // Phase 2 re-acquires SRW exclusive and returns TRUE (1).
        write_regs(&mut engine, LOCK_VA, srw_va, 0xffff_ffff);
        engine.write_r9(0).ok();
        let done = crate::kernel32::handle_sleep_condition_variable_srw(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("Phase 2 re-entry");
        assert_eq!(done.return_value, 1);

        // Zero-ms timeout returns FALSE (0) with ERROR_TIMEOUT (1460).
        write_regs(&mut engine, LOCK_VA, srw_va, 0);
        engine.write_r9(0).ok();
        let timed = crate::kernel32::handle_sleep_condition_variable_srw(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("0ms timeout");
        assert_eq!(timed.return_value, 0);
        assert_eq!(state.process.last_error, 1460);
    }

    fn write_wait_regs(engine: &mut wie_cpu::IcedCpu, rcx: u64, rdx: u64, r8: u64, r9: u64) {
        write_regs(engine, rcx, rdx, r8);
        engine.write_r9(r9).ok();
    }

    /// `WaitOnAddress`'s compare half is real: a differing value is `TRUE`
    /// immediately, a matching one with a zero timeout is `FALSE` +
    /// `ERROR_TIMEOUT`, a bad width is `FALSE` + `ERROR_INVALID_PARAMETER`,
    /// and a matching one with a finite timeout parks for a spurious-wake
    /// re-check. The wake halves are void no-ops.
    #[test]
    fn wait_on_address_compares_parks_and_wakes_are_noops() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let value_va: u64 = 0x5000;
        let compare_va: u64 = 0x5010;
        engine
            .mem_write(value_va, &7_u32.to_le_bytes())
            .expect("write value");
        engine
            .mem_write(compare_va, &9_u32.to_le_bytes())
            .expect("write compare");

        // Differing values: TRUE immediately, no park.
        write_wait_regs(&mut engine, value_va, compare_va, 4, 100);
        let differing = handle_wait_on_address(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("WaitOnAddress on a differing value");
        assert_eq!(differing.return_value, 1);

        // Matching values with a zero timeout: FALSE + ERROR_TIMEOUT (1460).
        engine
            .mem_write(compare_va, &7_u32.to_le_bytes())
            .expect("write matching compare");
        write_wait_regs(&mut engine, value_va, compare_va, 4, 0);
        let timed = handle_wait_on_address(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("WaitOnAddress with a zero timeout");
        assert_eq!(timed.return_value, 0);
        assert_eq!(state.process.last_error, ERROR_TIMEOUT);

        // Invalid width: FALSE + ERROR_INVALID_PARAMETER (87).
        write_wait_regs(&mut engine, value_va, compare_va, 3, 100);
        let invalid = handle_wait_on_address(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("WaitOnAddress with a bad width");
        assert_eq!(invalid.return_value, 0);
        assert_eq!(state.process.last_error, ERROR_INVALID_PARAMETER);

        // Matching values with a finite timeout: the handler parks with no
        // lock held; the runtime answers TRUE (a permitted spurious wake).
        write_wait_regs(&mut engine, value_va, compare_va, 4, 250);
        let park_err = handle_wait_on_address(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect_err("matching value with a timeout must park");
        let Some(crate::WinApiControlSignal::HostPark {
            reason: crate::HostParkReason::WaitOnAddress { timeout_ms },
        }) = park_err.downcast_ref()
        else {
            panic!("expected HostParkReason::WaitOnAddress, got {park_err:?}");
        };
        assert_eq!(*timeout_ms, 250);

        // The wake halves are void no-ops with nothing queued.
        write_wait_regs(&mut engine, value_va, 0, 0, 0);
        let wake_single = handle_wake_by_address_single(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("WakeByAddressSingle");
        assert_eq!(wake_single.return_value, 0);
        let wake_all = handle_wake_by_address_all(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("WakeByAddressAll");
        assert_eq!(wake_all.return_value, 0);
    }
}
