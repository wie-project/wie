use super::{
    CREATE_SUSPENDED, Context, DEFAULT_MT_MAX_THREADS, DEFAULT_WORKER_STACK, ERROR_FILE_NOT_FOUND,
    ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_NOT_ENOUGH_MEMORY, ERROR_NOT_SUPPORTED_MT,
    EXTENDED_STARTUPINFO_PRESENT, FIXED_SYSTEM_FILETIME, HandlerContext, MEM_COMMIT, MEM_RESERVE,
    PAGE_READWRITE, Result, THREAD_ENTRY_HOME_AND_RET, WORKER_STACK_REGION_BASE,
    WORKER_STACK_REGION_END, WORKER_STACK_STRIDE, WinApiHandlerResult, WinApiState,
    allocate_fake_heap_block, checked_address, low_u32, read_guest_utf16_lossy,
    startup_info_handle_list, write_guest_u16, write_guest_u32, write_guest_u64,
};

use crate::guest_layout::{ProcessInformation, StartupInfo};
use crate::guest_memory::with_typed_write;
use crate::guest_string::read_arg_string;
use crate::win64_args::arg;

/// Byte size of `STARTUPINFO{A,W}` (both variants share the Win64 layout).
const STARTUPINFO_CB: u32 = 104;

/// Write the Win64 `STARTUPINFO{A,W}` struct (both variants are
/// layout-identical: the ANSI character pointers are still 8 bytes).
///
/// Windows zero-fills the whole struct before setting the three documented
/// fields, so caller garbage never leaks into the reserved/stdio-handle
/// region — the typed view starts zeroed and only `cb`, `dwFlags`, and
/// `wShowWindow` are touched.
fn write_startup_info(engine: &mut dyn wie_cpu::CpuEngine, startup_info_va: u64) -> Result<()> {
    if startup_info_va == 0 {
        return Ok(());
    }
    with_typed_write::<StartupInfo, _, _>(engine, startup_info_va, |info| {
        info.cb = STARTUPINFO_CB;
        info.dw_flags = 0;
        info.w_show_window = 1;
        Ok(())
    })
    .context("failed to write STARTUPINFO")
}

/// Handles `KERNEL32.dll!GetStartupInfoA`.
pub fn handle_get_startup_info_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let startup_info_va = engine
        .read_rcx()
        .context("failed to read RCX for GetStartupInfoA")?;

    write_startup_info(engine, startup_info_va)?;

    ctx.finish(0)
}
/// Handles `KERNEL32.dll!GetStartupInfoW`.
pub fn handle_get_startup_info_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let startup_info_va = engine
        .read_rcx()
        .context("failed to read RCX for GetStartupInfoW")?;

    write_startup_info(engine, startup_info_va)?;

    ctx.finish(0)
}
/// Handles `KERNEL32.dll!GetProcessHeap`.
pub fn handle_get_process_heap(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let process_heap_handle = ctx.environment.process_heap_handle;
    ctx.finish(process_heap_handle)
}
/// Handles `KERNEL32.dll!GetSystemTimeAsFileTime`.
pub fn handle_get_system_time_as_file_time(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let filetime_va = engine
        .read_rcx()
        .context("failed to read RCX for GetSystemTimeAsFileTime")?;

    if filetime_va != 0 {
        let low_address = checked_address(filetime_va, 0, "dwLowDateTime");
        let high_address = checked_address(filetime_va, 4, "dwHighDateTime");

        // B5: matches the wall-clock FILETIME the host publishes into the guest
        // clock table (slot 3), which the in-guest stub copies verbatim.
        let filetime = super::clock::system_time_filetime();
        let low =
            u32::try_from(filetime & 0xffff_ffff).context("FILETIME low part does not fit u32")?;
        let high = u32::try_from(filetime >> 32).context("FILETIME high part does not fit u32")?;

        write_guest_u32(engine, low_address, low)?;
        write_guest_u32(engine, high_address, high)?;
    }

    ctx.finish(0)
}
/// Handles `KERNEL32.dll!GetCurrentProcessId`.
///
/// This SESSION's pid, not a constant: a guest child runs as its own in-process
/// `RuntimeSession`, and Chromium/Electron compare the child's
/// `GetCurrentProcessId()` against the parent's
/// `PROCESS_INFORMATION.dwProcessId` before either side will talk over the mojo
/// channel it just named.
pub fn handle_get_current_process_id(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(u64::from(ctx.state.process.process_id))
}
/// Handles `KERNEL32.dll!GetCurrentThreadId`.
pub fn handle_get_current_thread_id(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let state = &mut *ctx.state;
    let tid = u64::from(state.kernel.threads.current_tid());
    ctx.finish(tid)
}
/// Handles `KERNEL32.dll!GetCurrentProcess`.
pub fn handle_get_current_process(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    // Windows pseudohandle for the current process: (HANDLE)-1.
    let return_value = u64::MAX;

    ctx.finish(return_value)
}
/// Session id WIE reports: one interactive session, the console.
const FAKE_SESSION_ID: u32 = 1;

/// Handles `KERNEL32.dll!ProcessIdToSessionId`.
///
/// WIE runs a single guest process in a single session, so any PID it hands out
/// maps to session 1. The NT service session (0) is never the caller's.
pub fn handle_process_id_to_session_id(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _process_id = engine.read_rcx()?;
    let session_va = engine.read_rdx()?;
    if session_va == 0 {
        ctx.last_error()
            .set_process_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    write_guest_u32(engine, session_va, FAKE_SESSION_ID)?;
    ctx.last_error().set_process_last_error(0);
    ctx.finish(1)
}
/// Timer resolution reported by `GetSystemTimeAdjustment`: 15625000 hundred-ns
/// units per second, i.e. the 15.625 ms tick of the default system clock.
const SYSTEM_TIME_ADJUSTMENT: u32 = 156_250;

/// Handles `KERNEL32.dll!GetSystemTimeAdjustment`.
///
/// Both the adjustment and the increment are the full 15.625 ms tick and the
/// flag says adjustments are disabled — the state of a process that never
/// called `timeBeginPeriod`, and the one that makes a caller derive a sane
/// `GetTickCount` resolution.
pub fn handle_get_system_time_adjustment(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let adjustment_va = engine.read_rcx()?;
    let increment_va = engine.read_rdx()?;
    let disabled_va = engine.read_r8()?;
    if adjustment_va != 0 {
        write_guest_u32(engine, adjustment_va, SYSTEM_TIME_ADJUSTMENT)?;
    }
    if increment_va != 0 {
        write_guest_u32(engine, increment_va, SYSTEM_TIME_ADJUSTMENT)?;
    }
    if disabled_va != 0 {
        write_guest_u32(engine, disabled_va, 1)?;
    }
    ctx.finish(1)
}
/// Handles `KERNEL32.dll!GetCurrentProcessorNumber` — always CPU 0.
///
/// WIE executes guest threads on host threads it owns and does not pin them, so
/// there is no meaningful processor number to report; 0 is always a valid index
/// for a caller that sizes a per-CPU array from `GetSystemInfo`.
pub fn handle_get_current_processor_number(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}
/// Handles `KERNEL32.dll!GetActiveProcessorCount` / `GetMaximumProcessorCount`.
///
/// One processor in group 0, matching the `dwNumberOfProcessors = 1` topology
/// `GetSystemInfo` reports; `ALL_PROCESSOR_GROUPS` (0xFFFF) counts the same
/// one, and any other group does not exist (0).
pub fn handle_get_processor_count(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let group = ctx.engine.read_rcx()? & 0xFFFF;
    ctx.finish(u64::from(group == 0 || group == 0xFFFF))
}
/// Handles `KERNEL32.dll!GetActiveProcessorGroupCount` /
/// `GetMaximumProcessorGroupCount`: a single processor group.
pub fn handle_get_processor_group_count(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(1)
}
/// Handles `KERNEL32.dll!FlushProcessWriteBuffers`.
///
/// Guest memory is shared host memory, so there is no write buffer to flush and
/// nothing to wait for; the call is the documented no-op it is on a
/// single-processor machine.
pub fn handle_flush_process_write_buffers(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}
pub(crate) fn ret_bool_true(
    engine: &mut dyn wie_cpu::CpuEngine,
    api: &str,
) -> Result<WinApiHandlerResult> {
    let return_address = engine
        .return_from_win64_api(1)
        .with_context(|| format!("failed to return from {api}"))?;
    Ok(WinApiHandlerResult {
        return_address,
        return_value: 1,
    })
}
pub(crate) fn ret_u64(
    engine: &mut dyn wie_cpu::CpuEngine,
    value: u64,
    api: &str,
) -> Result<WinApiHandlerResult> {
    let return_address = engine
        .return_from_win64_api(value)
        .with_context(|| format!("failed to return from {api}"))?;
    Ok(WinApiHandlerResult {
        return_address,
        return_value: value,
    })
}
pub fn handle_get_process_times(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _process = engine.read_rcx().context("GetProcessTimes RCX")?;
    let creation = engine.read_rdx().context("GetProcessTimes RDX")?;
    let exit_t = engine.read_r8().context("GetProcessTimes R8")?;
    let kernel = engine.read_r9().context("GetProcessTimes R9")?;
    let user = arg(engine, 4).context("failed to read GetProcessTimes lpUserTime")?;
    // Fixed synthetic times (100-ns ticks).
    if creation != 0 {
        write_guest_u64(engine, creation, FIXED_SYSTEM_FILETIME)?;
    }
    if exit_t != 0 {
        write_guest_u64(engine, exit_t, 0)?;
    }
    if kernel != 0 {
        write_guest_u64(engine, kernel, 10_000_000)?;
    }
    if user != 0 {
        write_guest_u64(engine, user, 20_000_000)?;
    }
    ret_bool_true(engine, "GetProcessTimes")
}
pub fn handle_get_process_affinity_mask(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _process = engine.read_rcx()?;
    let proc_mask = engine.read_rdx()?;
    let sys_mask = engine.read_r8()?;
    if proc_mask != 0 {
        write_guest_u64(engine, proc_mask, 1)?;
    }
    if sys_mask != 0 {
        write_guest_u64(engine, sys_mask, 1)?;
    }
    ret_bool_true(engine, "GetProcessAffinityMask")
}
pub fn handle_set_process_affinity_mask(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _process = engine.read_rcx()?;
    let _mask = engine.read_rdx()?;
    ret_bool_true(engine, "SetProcessAffinityMask")
}
/// Handles `KERNEL32.dll!SetProcessShutdownParameters`.
///
/// The level and flags only order this process against the rest of the machine
/// during a system shutdown. WIE has no system shutdown sequence, so there is
/// nothing to order and the call succeeds for every pair. Chromium calls it once
/// per process during startup, and an unsupported answer ends the session
/// before its first window.
pub fn handle_set_process_shutdown_parameters(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _level = engine.read_rcx()?;
    let _flags = engine.read_rdx()?;
    ret_bool_true(engine, "SetProcessShutdownParameters")
}

/// `IMAGE_FILE_MACHINE_UNKNOWN` — "this process is not WOW64". `IsWow64Process2`
/// reports it for `wProcessMachine` on a native 64-bit process.
const IMAGE_FILE_MACHINE_UNKNOWN: u16 = 0;
/// `IMAGE_FILE_MACHINE_AMD64` — the native machine of the emulated host.
const IMAGE_FILE_MACHINE_AMD64: u16 = 0x8664;

/// Handles `KERNEL32.dll!IsWow64Process`.
///
/// WIE emulates one architecture: a 64-bit AMD64 process is never a 32-bit
/// process running under WOW64, so `*lpWow64Process` is FALSE and the call
/// succeeds. Wine's `dbghelp` asks this before it decides which PEB layout to
/// read (`PEB32` vs `PEB64`), so a FALSE answer keeps it on the 64-bit path.
pub fn handle_is_wow64_process(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _process = engine.read_rcx()?;
    let wow64_out = engine.read_rdx()?;
    if wow64_out != 0 {
        write_guest_u32(engine, wow64_out, 0)?;
    }
    ret_bool_true(engine, "IsWow64Process")
}

/// Handles `KERNEL32.dll!IsWow64Process2` — `*wProcessMachine` is
/// `IMAGE_FILE_MACHINE_UNKNOWN` (not emulated) and `*wNativeMachine` is the
/// process's own machine, `IMAGE_FILE_MACHINE_AMD64`.
pub fn handle_is_wow64_process2(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _process = engine.read_rcx()?;
    let process_machine_out = engine.read_rdx()?;
    let native_machine_out = engine.read_r8()?;
    // `USHORT` out-params: a 32-bit store here would clobber the two bytes
    // after them (Wine's `dbghelp` keeps its module-count variable there).
    if process_machine_out != 0 {
        write_guest_u16(engine, process_machine_out, IMAGE_FILE_MACHINE_UNKNOWN)?;
    }
    if native_machine_out != 0 {
        write_guest_u16(engine, native_machine_out, IMAGE_FILE_MACHINE_AMD64)?;
    }
    ret_bool_true(engine, "IsWow64Process2")
}
pub fn handle_set_thread_affinity_mask(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _thread = engine.read_rcx()?;
    let _mask = engine.read_rdx()?;
    ret_u64(engine, 1, "SetThreadAffinityMask")
}
pub fn handle_resume_thread(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine.read_rcx()?;
    // Previous suspend count: 1 if we had it suspended, 0 if already running, -1 on error.
    if let Some(spawn) = state.kernel.sync.suspended_spawns.remove(&handle) {
        if false {
            let pending_after = state.kernel.sync.pending_spawns.len().saturating_add(1);
            tracing::error!(
                handle = format_args!("{handle:#x}"),
                tid = format_args!("{:#x}", spawn.tid),
                pending_after,
                "[mt] ResumeThread"
            );
        }
        state.kernel.sync.pending_spawns.push(spawn);
        state.process.last_error = 0;
        return ret_u64(engine, 1, "ResumeThread");
    }
    if state.kernel.sync.thread_by_handle(handle).is_some() {
        // Already running (or finished) — suspend count was 0.
        state.process.last_error = 0;
        return ret_u64(engine, 0, "ResumeThread");
    }
    state.process.last_error = ERROR_INVALID_HANDLE;
    // `(DWORD)-1`
    ret_u64(engine, u64::from(u32::MAX), "ResumeThread")
}
/// Handles `KERNEL32.dll!OpenThread` — look up a thread by TID and return a handle.
pub fn handle_open_thread(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let _desired = engine.read_rcx()?;
    let _inherit = engine.read_rdx()?;
    let tid = engine.read_r8()?;
    let tid_u32 = u32::try_from(tid & 0xffff_ffff).unwrap_or(u32::MAX);
    // Look for an existing thread object with this TID.
    let found = state
        .kernel
        .sync
        .objects
        .values()
        .find_map(|obj| match obj {
            crate::KernelObject::Thread(t) if t.tid == tid_u32 => Some(t.handle),
            _ => None,
        });
    if let Some(handle) = found {
        state.process.last_error = 0;
        return ctx.finish(handle);
    }
    // Thread not found — create a fresh thread object.
    let (handle, _) = state
        .kernel
        .sync
        .register_thread(tid_u32, wie_cpu::ThreadContext::default());
    state.process.last_error = 0;
    ctx.finish(handle)
}
/// Handles `KERNEL32.dll!CreateJobObjectW` — return handle tracked in sync state.
pub fn handle_create_job_object_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let _sec = engine.read_rcx()?;
    let _name = engine.read_rdx()?;
    let handle = state.kernel.sync.next_handle.as_u64();
    state.kernel.sync.next_handle =
        crate::KernelHandle::from(state.kernel.sync.next_handle.as_u64().wrapping_add(4));
    state.process.last_error = 0;
    ctx.finish(handle)
}
/// Handles `KERNEL32.dll!CreateJobObjectA` — return handle tracked in sync state.
pub fn handle_create_job_object_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let _sec = engine.read_rcx()?;
    let _name = engine.read_rdx()?;
    let handle = state.kernel.sync.next_handle.as_u64();
    state.kernel.sync.next_handle =
        crate::KernelHandle::from(state.kernel.sync.next_handle.as_u64().wrapping_add(4));
    state.process.last_error = 0;
    ctx.finish(handle)
}
/// Handles `KERNEL32.dll!AssignProcessToJobObject` — return TRUE (tracked in state).
pub fn handle_assign_process_to_job_object(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _job = ctx.engine.read_rcx()?;
    let _proc = ctx.engine.read_rdx()?;
    ctx.last_error().set_process_last_error(0);
    ctx.finish(1)
}
/// Handles `KERNEL32.dll!TerminateProcess`.
///
/// Two different calls, distinguished by the handle:
///
/// * **This session's own process** (`(HANDLE)-1`, what `GetCurrentProcess`
///   and `OpenProcess(GetCurrentProcessId())` hand out): never returns.
///   Windows' `TerminateProcess` does not resume the caller, and a guest that
///   calls it deliberately (Chromium's
///   `Process::TerminateCurrentProcessImmediately`) leaves an `int3` behind as
///   a backstop — returning into it turns a clean exit into a fault. The
///   handler therefore raises [`crate::WinApiControlSignal::TerminateProcess`],
///   which both dispatch policies turn into a session exit with `code`.
/// * **A child process** (a `Process` object `CreateProcessW/A` registered):
///   ends that child for the parent's purposes by finishing its kernel object,
///   so `GetExitCodeProcess` and `WaitForSingleObject` report `code`. The
///   child's own session is not pre-empted from here — it is a separate
///   session with its own engines and no stop channel back into it (Windows
///   would have it die mid-instruction; WIE lets it reach its own exit).
pub fn handle_terminate_process(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine.read_rcx()?;
    let code_raw = engine.read_rdx()?;
    let code = u32::try_from(code_raw & u64::from(u32::MAX)).unwrap_or(0);
    // `(HANDLE)-1` — the current-process pseudohandle.
    if handle == u64::MAX {
        return Err(crate::WinApiControlSignal::TerminateProcess { code }.into());
    }
    if let Some(child) = state.kernel.sync.process_by_handle(handle) {
        child.finish(code);
        state.process.last_error = 0;
        return ctx.finish(1);
    }
    state.process.last_error = ERROR_INVALID_HANDLE;
    ctx.finish(0)
}
/// Handles `KERNEL32.dll!TerminateThread` — signal thread exit.
pub fn handle_terminate_thread(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine.read_rcx()?;
    let code_raw = engine.read_rdx()?;
    let code = u32::try_from(code_raw & 0xffff_ffff).unwrap_or(0);
    // Find the thread and mark it finished.
    if let Some(crate::KernelObject::Thread(t)) = state
        .kernel
        .sync
        .objects
        .get(&crate::KernelHandle::from(handle))
    {
        t.finish(code);
        state.process.last_error = 0;
        return ctx.finish(1);
    }
    state.process.last_error = ERROR_INVALID_HANDLE;
    ctx.finish(0)
}
/// Handles `KERNEL32.dll!SuspendThread` — track suspend count.
pub fn handle_suspend_thread(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine.read_rcx()?;
    // Find the thread TID from the handle.
    let tid = state
        .kernel
        .sync
        .objects
        .values()
        .find_map(|obj| match obj {
            crate::KernelObject::Thread(t) if t.handle == handle => Some(t.tid),
            _ => None,
        });
    let Some(tid) = tid else {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return ctx.finish(u64::MAX); // THREAD_PRIORITY_ERROR_RETURN
    };
    let prev = state
        .process
        .suspended_threads
        .get(&tid)
        .copied()
        .unwrap_or(0);
    state
        .process
        .suspended_threads
        .insert(tid, prev.saturating_add(1));
    state.process.last_error = 0;
    ctx.finish(u64::from(prev))
}
/// Handles `KERNEL32.dll!GetThreadTimes`.
///
/// Chromium's `base::ThreadTicks::Now()` calls this on every thread it measures,
/// and it used to be unimplemented, which reached the runtime as an unsupported
/// API — a worker-thread killer rather than a missing knob.
///
/// The four outputs are `FILETIME`s in 100 ns units: creation, exit (`0` while
/// the thread runs), kernel time and user time. WIE has no per-thread host CPU
/// clock (macOS exposes `CLOCK_THREAD_CPUTIME_ID` to the calling thread only,
/// and this handler can be asked about a different thread), so the CPU times are
/// the thread's host lifetime, reported as user time with kernel time `0`: a
/// monotonic upper bound, which is what a caller pacing or charting itself
/// needs. The creation time is derived as `now - elapsed` so it cannot disagree
/// with the elapsed figure.
pub fn handle_get_thread_times(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine.read_rcx().context("GetThreadTimes RCX")?;
    let creation_va = engine.read_rdx().context("GetThreadTimes RDX")?;
    let exit_va = engine.read_r8().context("GetThreadTimes R8")?;
    let kernel_va = engine.read_r9().context("GetThreadTimes R9")?;
    let user_va = arg(engine, 4).context("failed to read GetThreadTimes lpUserTime")?;

    let Some(thread) = thread_object_for_handle(state, handle) else {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return ctx.finish(0);
    };
    let elapsed_100ns = u64::try_from(thread.created_at.elapsed().as_nanos().saturating_div(100))
        .unwrap_or(u64::MAX);
    let creation = super::clock::system_time_filetime().saturating_sub(elapsed_100ns);
    let exit_filetime = thread
        .exit_filetime
        .load(std::sync::atomic::Ordering::Acquire);
    for (va, value) in [
        (creation_va, creation),
        (exit_va, exit_filetime),
        (kernel_va, 0),
        (user_va, elapsed_100ns),
    ] {
        if va != 0 {
            write_guest_u64(engine, va, value)?;
        }
    }
    state.process.last_error = 0;
    ret_bool_true(engine, "GetThreadTimes")
}
pub(crate) fn is_create_thread_supported() -> bool {
    true
}
pub(crate) fn max_worker_threads() -> u32 {
    DEFAULT_MT_MAX_THREADS
}
pub(crate) fn trunc_i32(reg: u64) -> i32 {
    i32::from_le_bytes(u32::try_from(reg & 0xffff_ffff).unwrap_or(0).to_le_bytes())
}
pub(crate) fn i32_to_rax(v: i32) -> u64 {
    // Preserve full sign-extended bit pattern in the 64-bit register.
    u64::from_le_bytes(i64::from(v).to_le_bytes())
}
pub(crate) fn i64_to_rax(v: i64) -> u64 {
    u64::from_le_bytes(v.to_le_bytes())
}
pub(crate) fn handle_create_thread(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let _security = engine.read_rcx()?;
    let stack_size_raw = engine.read_rdx()?;
    let start = engine.read_r8()?;
    let param = engine.read_r9()?;
    let flags = arg(engine, 4).map_or(0, |raw| u32::try_from(raw & 0xffff_ffff).unwrap_or(0));
    let tid_out = arg(engine, 5).unwrap_or(0);

    let handle = create_guest_thread(engine, state, stack_size_raw, start, param, flags, tid_out)?;
    ctx.finish(handle)
}
/// The argument registers a new guest thread's entry point starts with.
///
/// `CreateThread` fills only `rcx` (its `lpParameter`); the threadpool
/// callbacks WIE dispatches take up to four arguments, so the guest thread a
/// posted callback runs on is built from the same machinery with the whole
/// Win64 argument set already in place.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct GuestEntryArgs {
    pub(crate) rcx: u64,
    pub(crate) rdx: u64,
    pub(crate) r8: u64,
    pub(crate) r9: u64,
}

pub fn create_guest_thread(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    stack_size_raw: u64,
    start: u64,
    param: u64,
    flags: u32,
    tid_out: u64,
) -> Result<u64> {
    spawn_guest_thread(
        engine,
        state,
        stack_size_raw,
        start,
        GuestEntryArgs {
            rcx: param,
            ..GuestEntryArgs::default()
        },
        flags,
        tid_out,
    )
    .map(|(handle, _tid)| handle)
}

/// Start a guest thread that runs one callback and then exits.
///
/// The threadpool uses this for every posted callback: the work runs on a real
/// guest thread with its own TEB and stack (exactly what `CreateThread` gives a
/// guest), and its return finishes the thread object, which is what the
/// `WaitFor…Callbacks` waits observe.
pub(crate) fn create_guest_callback_thread(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    callback: u64,
    args: GuestEntryArgs,
) -> Result<(u64, u32)> {
    spawn_guest_thread(engine, state, 0, callback, args, 0, 0)
}

/// Guest VA of worker stack slot `slot`.
fn stack_base_for_slot(slot: u32) -> u64 {
    WORKER_STACK_REGION_BASE.saturating_add(u64::from(slot).saturating_mul(WORKER_STACK_STRIDE))
}

/// Guest VA of worker stack slot `slot`, or `None` when the stack does not fit
/// inside the worker stack region.
///
/// The region ends where the guest environment block starts, and the slot
/// cursor only grows: a stack past that end would be the second claim on a
/// range the session layout already mapped, and its entry frame would land in
/// the environment block.
fn worker_stack_slot(slot: u32, size: usize) -> Option<u64> {
    let base = stack_base_for_slot(slot);
    let end = base.saturating_add(u64::try_from(size).unwrap_or(u64::MAX));
    (base < WORKER_STACK_REGION_END && end <= WORKER_STACK_REGION_END).then_some(base)
}

/// How many slots a stack of `stack_size` bytes spans.
///
/// Slots are one [`WORKER_STACK_STRIDE`] apart, so a stack *larger* than the
/// stride runs into the next slot and the two threads end up sharing frames:
/// one thread's spills become the other's locals, which is how a live pointer
/// turns into a small integer. A request is therefore charged every slot it
/// touches, so two stacks never overlap.
fn stack_slots_for(stack_size: usize) -> u32 {
    let slots = u64::try_from(stack_size)
        .unwrap_or(u64::MAX)
        .div_ceil(WORKER_STACK_STRIDE)
        .max(1);
    let slots = u32::try_from(slots).unwrap_or(u32::MAX);
    if slots > 1 {
        tracing::warn!(
            stack_size,
            slots,
            "worker stack exceeds one slot stride; reserving extra slots"
        );
    }
    slots
}

fn spawn_guest_thread(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    stack_size_raw: u64,
    start: u64,
    args: GuestEntryArgs,
    flags: u32,
    tid_out: u64,
) -> Result<(u64, u32)> {
    if !is_create_thread_supported() {
        state.process.last_error = ERROR_NOT_SUPPORTED_MT;
        return Ok((0, 0));
    }

    if start == 0 {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        return Ok((0, 0));
    }

    // Cap workers: `total_threads` counts primary AND the running thread, which
    // `by_tid` alone does not hold — sizing this from the table under-counted by
    // exactly the caller and let one worker past the cap.
    let live_workers = state
        .kernel
        .threads
        .total_threads()
        .saturating_sub(1)
        .saturating_add(state.kernel.sync.pending_spawns.len())
        .saturating_add(state.kernel.sync.suspended_spawns.len());
    let max_workers = usize::try_from(max_worker_threads()).unwrap_or(64);
    if live_workers >= max_workers {
        state.process.last_error = ERROR_NOT_ENOUGH_MEMORY;
        return Ok((0, 0));
    }

    let stack_size = if stack_size_raw == 0 {
        DEFAULT_WORKER_STACK
    } else {
        usize::try_from(stack_size_raw).unwrap_or(DEFAULT_WORKER_STACK)
    };
    // Align up to page.
    let stack_size = stack_size.saturating_add(0xfff) & !0xfff;
    let stack_size = stack_size.max(0x1000);

    let slot = state.kernel.sync.next_stack_slot;
    state.kernel.sync.next_stack_slot = slot.saturating_add(stack_slots_for(stack_size));

    // The slot is an address hint, never an override. When the region has no
    // room left for this stack the thread takes free VA anywhere instead:
    // `mem_map` accepts a range that already has an owner, so a fixed-VA
    // fallback would hand the new thread a second claim on the block past the
    // region's end and its entry frame would land in it.
    let hinted = worker_stack_slot(slot, stack_size).map(|base| {
        engine.virtual_alloc(base, stack_size, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE)
    });
    let stack_base = match hinted {
        Some(Ok(va)) => va,
        _ => match engine.virtual_alloc(0, stack_size, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) {
            Ok(va) => {
                if !state.kernel.sync.stack_region_exhausted {
                    state.kernel.sync.stack_region_exhausted = true;
                    tracing::warn!(
                        slot,
                        stack_size,
                        "worker stack region is full; later stacks take free VA"
                    );
                }
                va
            }
            Err(_) => {
                state.process.last_error = ERROR_NOT_ENOUGH_MEMORY;
                return Ok((0, 0));
            }
        },
    };

    let stack_top = stack_base.saturating_add(u64::try_from(stack_size).unwrap_or(0));
    let aligned_top = stack_top & !0xF_u64;
    // Windows x64 thread entry / CALL ABI:
    //   [RSP+0x00]       = return address
    //   [RSP+0x08..0x28) = caller home space (32 bytes) — callees may store rbx/rdi there
    //                      via `mov [rsp+0x40], reg` after `sub rsp, 0x28`
    //   RSP % 16 == 8
    // Retaddr 0 → worker loop treats RIP=0 as natural exit (exit code from RAX).
    // Without the home space, prologues that spill into it fault just past stack_top
    // (seen as worker invalid_memory at stack_top+0x10 on 7za LZMA2 thread procs).
    let entry_rsp =
        aligned_top.saturating_sub(u64::try_from(THREAD_ENTRY_HOME_AND_RET).unwrap_or(0x28));
    // Zero home space + retaddr slot so stale data cannot look like live pointers.
    let entry_frame = [0_u8; THREAD_ENTRY_HOME_AND_RET];
    drop(engine.mem_write(entry_rsp, &entry_frame));

    let tid = state.kernel.threads.alloc_worker();
    let mut ctx = wie_cpu::ThreadContext::new();
    // Win64 argument registers, RSP = entry, RIP = start. `CreateThread` only
    // fills RCX; a threadpool callback gets the rest from `args`.
    // `gpr` is indexed by register encoding: RCX=1, RDX=2, R8=8, R9=9, RSP=4.
    for (slot_index, value) in [
        (1_usize, args.rcx),
        (2, args.rdx),
        (8, args.r8),
        (9, args.r9),
    ] {
        if let Some(slot) = ctx.gpr.get_mut(slot_index) {
            *slot = value;
        }
    }
    if let Some(slot) = ctx.gpr.get_mut(4) {
        *slot = entry_rsp;
    }
    ctx.rip = start;

    let (handle, _obj) = state.kernel.sync.register_thread(tid, ctx);
    let spawn = crate::PendingSpawn {
        tid,
        handle,
        start_address: start,
        parameter: args.rcx,
        stack_base,
        stack_size,
    };
    if (flags & CREATE_SUSPENDED) != 0 {
        state.kernel.sync.suspended_spawns.insert(handle, spawn);
    } else {
        state.kernel.sync.pending_spawns.push(spawn);
    }

    if tid_out != 0 {
        drop(engine.mem_write(tid_out, &tid.to_le_bytes()));
    }

    if false {
        tracing::error!(
            tid = format_args!("{tid:#x}"),
            handle = format_args!("{handle:#x}"),
            start = format_args!("{start:#x}"),
            param = format_args!("{:#x}", args.rcx),
            flags = format_args!("{flags:#x}"),
            suspended = (flags & CREATE_SUSPENDED) != 0,
            pending = state.kernel.sync.pending_spawns.len(),
            active_tid = format_args!("{:#x}", state.kernel.threads.current_tid()),
            "[mt] CreateThread"
        );
    }

    state.process.last_error = 0;
    Ok((handle, tid))
}
pub(crate) fn handle_exit_thread(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let code_raw = ctx.engine.read_rcx()?;
    let code = u32::try_from(code_raw & u64::from(u32::MAX)).unwrap_or(0);
    let tid = ctx.state.kernel.threads.current_tid();
    if let Some(detaching) = crate::dll_lifecycle::thread_exiting(ctx, tid, code)? {
        return Ok(detaching);
    }
    let state = &mut *ctx.state;
    // Find thread object by tid.
    for obj in state.kernel.sync.objects.values() {
        if let crate::KernelObject::Thread(t) = obj
            && t.tid == tid
        {
            t.finish(code);
            break;
        }
    }
    // Primary ExitThread: treat as process exit of this code for simplicity.
    if tid == crate::PRIMARY_THREAD_ID {
        // Still return control signal so runtime can tear down.
        return Err(crate::WinApiControlSignal::ExitThread { code }.into());
    }
    Err(crate::WinApiControlSignal::ExitThread { code }.into())
}
pub(crate) fn handle_get_exit_code_thread(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine.read_rcx()?;
    let out_va = engine.read_rdx()?;
    let code = if let Some(t) = state.kernel.sync.thread_by_handle(handle) {
        t.exit_code.load(std::sync::atomic::Ordering::Acquire)
    } else {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return ctx.finish(0);
    };
    if out_va != 0 {
        drop(engine.mem_write(out_va, &code.to_le_bytes()));
    }
    state.process.last_error = 0;
    ctx.finish(1)
}
pub(crate) fn handle_get_thread_priority(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let h_thread = engine.read_rcx()?;

    // Pseudohandle CURRENT_THREAD (-2), or a real kernel handle.
    let valid = h_thread == u64::MAX - 1
        || state
            .kernel
            .sync
            .objects
            .contains_key(&crate::KernelHandle::from(h_thread));

    if !valid {
        state.process.last_error = ERROR_INVALID_HANDLE;
        // THREAD_PRIORITY_ERROR_RETURN = MAXLONG (0x7FFFFFFF)
        return ctx.finish(0x7FFF_FFFF);
    }

    ctx.finish(0) // THREAD_PRIORITY_NORMAL
}
/// `THREAD_INFORMATION_CLASS` values (processthreadsapi.h).
const THREAD_MEMORY_PRIORITY: u32 = 0;
const THREAD_ABSOLUTE_CPU_PRIORITY: u32 = 1;
const THREAD_DYNAMIC_CODE_POLICY: u32 = 2;
const THREAD_POWER_THROTTLING: u32 = 3;

/// Handles `KERNEL32.dll!SetThreadInformation`.
///
/// Chromium opts its worker threads out of EcoQoS power throttling with
/// `ThreadPowerThrottling`, and raises the absolute CPU priority of its
/// foreground threads. WIE mirrors neither: guest threads are 1:1 host threads
/// with no host priority class and no power policy of their own, so the request
/// is accepted and has no effect, and a malformed request is refused as
/// documented rather than silently accepted.
pub(crate) fn handle_set_thread_information(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    const API: &str = "SetThreadInformation";
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let h_thread = engine.read_rcx()?;
    let info_class = low_u32(engine.read_rdx()?, API)?;
    let info_va = engine.read_r8()?;
    let info_size = low_u32(engine.read_r9()?, API)?;

    // Pseudohandle CURRENT_THREAD (-2), or a real kernel handle.
    let valid_thread = h_thread == u64::MAX - 1
        || state
            .kernel
            .sync
            .objects
            .contains_key(&crate::KernelHandle::from(h_thread));
    if !valid_thread {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return ctx.finish(0);
    }

    // Each class reads a fixed-size record; `ThreadPowerThrottling` is a
    // `THREAD_POWER_THROTTLING_STATE` (version, control mask, state mask).
    let expected_size = match info_class {
        THREAD_MEMORY_PRIORITY | THREAD_ABSOLUTE_CPU_PRIORITY | THREAD_DYNAMIC_CODE_POLICY => 4,
        THREAD_POWER_THROTTLING => 12,
        _ => {
            state.process.last_error = ERROR_INVALID_PARAMETER;
            return ctx.finish(0);
        }
    };
    if info_va == 0 || info_size != expected_size {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }
    state.process.last_error = 0;
    ctx.finish(1)
}
pub(crate) fn handle_get_current_thread(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    // CURRENT_THREAD_PSEUDO_HANDLE = (HANDLE)-2
    let return_value = u64::MAX - 1;
    ctx.finish(return_value)
}

// ── CreateProcessW/A + the process-wait surface (GetExitCodeProcess / OpenProcess) ──

/// Split a Windows command line into argv tokens — a clean-room subset of
/// `CommandLineToArgvW`: whitespace-delimited, double quotes group a token,
/// `""` inside a quoted run is one literal quote. The full backslash-escape
/// table is not implemented (enough for the micro spawn surface).
fn split_command_line(line: &str) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        match ch {
            '"' => {
                if in_quotes && chars.get(i + 1) == Some(&'"') {
                    // Escaped quote: `""` inside a quoted run → one literal `"`.
                    current.push('"');
                    i += 2;
                    continue;
                }
                in_quotes = !in_quotes;
                i += 1;
            }
            ' ' | '\t' if !in_quotes => {
                if !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                }
                i += 1;
            }
            _ => {
                current.push(ch);
                i += 1;
            }
        }
    }
    if !current.is_empty() {
        args.push(current);
    }
    args
}

/// Turn a CreateProcess app/module name into a guest path the volume mapper
/// understands: `C:\child.exe` stays drive-qualified, a bare `child.exe` or
/// `\child.exe` gets the `C:` prefix (Windows searches PATH + cwd; WIE
/// resolves the C: volume root).
fn qualify_child_guest_path(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('"');
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.chars().nth(1) == Some(':') {
        trimmed.to_owned()
    } else if trimmed.starts_with('\\') {
        format!("C:{trimmed}")
    } else {
        format!(r"C:\{trimmed}")
    }
}

/// Write the four `PROCESS_INFORMATION` fields into the guest buffer. The
/// typed view starts zeroed, so untouched tail padding never leaks caller
/// garbage.
fn write_process_information(
    engine: &mut dyn wie_cpu::CpuEngine,
    process_information_va: u64,
    h_process: u64,
    h_thread: u64,
    dw_process_id: u32,
    dw_thread_id: u32,
) -> Result<()> {
    with_typed_write::<ProcessInformation, _, _>(engine, process_information_va, |pi| {
        pi.h_process = h_process;
        pi.h_thread = h_thread;
        pi.dw_process_id = dw_process_id;
        pi.dw_thread_id = dw_thread_id;
        Ok(())
    })
    .context("failed to write PROCESS_INFORMATION")
}

/// Whether this spawn is `cmd /c cls`, which a CRT's `system("cls")` runs.
///
/// WIE ships no `cmd.exe`, so this one command runs on the host.
fn is_cmd_cls(module: &str, args: &[String]) -> bool {
    let base = module.rsplit(['\\', '/']).next().unwrap_or(module);
    (base.eq_ignore_ascii_case("cmd") || base.eq_ignore_ascii_case("cmd.exe"))
        && matches!(args, [flag, command]
            if flag.eq_ignore_ascii_case("/c") && command.eq_ignore_ascii_case("cls"))
}

/// Clear the screen and hand back an already-finished child process.
fn finish_cmd_cls(
    ctx: &mut HandlerContext<'_>,
    process_information_va: u64,
) -> Result<WinApiHandlerResult> {
    /// Outside the range real child pids are drawn from.
    const CLS_PID: u32 = 0xFFFF_FFF0;
    // Held until the next frame boundary, so the clear and the frame drawn
    // after it reach the terminal in one write and the cursor never shows
    // between them.
    ctx.state.flush_console();
    crate::console::api::emit_text_from_bytes(&mut *ctx.state, b"\x1b[H\x1b[2J");
    let (process, process_object) = ctx.state.kernel.sync.register_process(CLS_PID);
    let (thread, thread_object) = ctx.state.kernel.sync.register_detached_thread(CLS_PID);
    process_object.finish(0);
    thread_object.finish(0);
    write_process_information(
        ctx.engine,
        process_information_va,
        process,
        thread,
        CLS_PID,
        CLS_PID,
    )?;
    ctx.state.process.last_error = 0;
    ctx.finish(1)
}

/// Shared `CreateProcessW` / `CreateProcessA` body.
///
/// The handler runs in TWO entries around the spawn, mirroring the
/// MessageBox bridge pattern:
///
/// - **First entry** (state lock held): parse `lpApplicationName` /
///   `lpCommandLine`, resolve the child PE guest→host through the bottle
///   volumes, record the [`PendingChildProcessSpawn`] write-back slot, and
///   return [`crate::WinApiControlSignal::ChildProcessSpawnRequested`]. The
///   runtime builds the child `RuntimeSession`, spawns its host thread,
///   registers the `KernelObject::Process` in THIS parent's handle table, and
///   stores the spawn result.
/// - **Re-entry** (the engine re-executes the fake API): take the pending
///   record, write `PROCESS_INFORMATION`, and return TRUE.
#[allow(clippy::too_many_arguments)]
pub(crate) fn create_process(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    app_name_va: u64,
    command_line_va: u64,
    environment_va: u64,
    process_information_va: u64,
    api_name: &str,
    inherit_handles: bool,
    startup_info_va: u64,
    inherit_handle_list: Option<Vec<u64>>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    // This call's write-back slot is per-thread: a peer worker thread may be
    // in the middle of its own spawn, and its pending record is not ours.
    let caller_tid = state.active_tid();

    // Re-entry: the runtime answered the spawn; hand the result to the guest.
    if let Some(pending) = state.window_state().take_child_spawn(caller_tid) {
        return match pending.result {
            Some(result) => {
                if pending.process_information_va != 0 {
                    write_process_information(
                        engine,
                        pending.process_information_va,
                        result.h_process,
                        result.h_thread,
                        result.dw_process_id,
                        result.dw_thread_id,
                    )?;
                }
                state.process.last_error = 0;
                ctx.finish(1)
            }
            None => {
                // The runtime never answered (spawn failed / teardown race):
                // fail closed rather than hang the guest.
                state.process.last_error = ERROR_INVALID_PARAMETER;
                ctx.finish(0)
            }
        };
    }

    if process_information_va == 0 {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }

    let app_name = if app_name_va != 0 {
        read_arg_string(engine, app_name_va, wide)?
    } else {
        String::new()
    };
    let command_line = if command_line_va != 0 {
        read_arg_string(engine, command_line_va, wide)?
    } else {
        String::new()
    };

    // Child module: lpApplicationName wins; otherwise the first command-line
    // token is the module and the remaining tokens are its argv.
    let mut tokens = split_command_line(&command_line);
    let app_guest_path = if !app_name.is_empty() {
        if tokens
            .first()
            .is_some_and(|t| t.eq_ignore_ascii_case(&app_name))
        {
            // The command line repeats the module as argv[0]; drop it so the
            // child session's own argv materialization does not duplicate it.
            tokens.remove(0);
        }
        app_name
    } else if let Some(first) = tokens.first().cloned() {
        tokens.remove(0);
        first
    } else {
        state.process.last_error = ERROR_FILE_NOT_FOUND;
        return ctx.finish(0);
    };

    if is_cmd_cls(&app_guest_path, &tokens) {
        return finish_cmd_cls(ctx, process_information_va);
    }

    let qualified = qualify_child_guest_path(&app_guest_path);
    let Some(mapped) = crate::vfs::guest_path_to_host(&state.file_io.volumes, &qualified) else {
        state.process.last_error = ERROR_FILE_NOT_FOUND;
        return ctx.finish(0);
    };
    if !mapped.host.is_file() {
        state.process.last_error = ERROR_FILE_NOT_FOUND;
        return ctx.finish(0);
    }

    tracing::info!(
        api = api_name,
        app = %qualified,
        host = %mapped.host.display(),
        args = ?tokens,
        inherit_env = environment_va == 0,
        "CreateProcess: spawning child guest session"
    );

    // `bInheritHandles` snapshot: the objects the child re-registers under the
    // parent's handle values, plus the `STARTUPINFO` std handles it inherits.
    // Read while the state lock is held, so the list names exactly the objects
    // that existed when the spawn was requested.
    let inherited = crate::kernel32::ipc::InheritedSpawnState::collect(
        state,
        engine,
        inherit_handles,
        startup_info_va,
        inherit_handle_list.as_deref(),
    )?;
    // A section's content lives in the parent's *view* until it is unmapped, and
    // a child copies the section when it maps it: publish the parent's live
    // views of what it is handing over, or the child reads a zero-filled
    // section (Chromium's FieldTrialAllocator calls that corruption and kills
    // the GPU process).
    crate::kernel32::ipc::flush_section_views(engine, state, &inherited.handles);

    if !state
        .window_state()
        .begin_child_spawn(caller_tid, process_information_va)
    {
        // A spawn is already pending on THIS thread without a re-entry —
        // cannot overlap.
        state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }
    Err(crate::WinApiControlSignal::ChildProcessSpawnRequested {
        host_path: mapped.host,
        guest_args: tokens,
        inherit_environment: environment_va == 0,
        inherited: inherited.handles,
        std_handles: inherited.std_handles,
    }
    .into())
}

/// Handles `KERNEL32.dll!CreateProcessW`.
pub fn handle_create_process_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let app_name_va = engine.read_rcx()?;
    let command_line_va = engine.read_rdx()?;
    let _proc_attrs = engine.read_r8()?;
    let _thread_attrs = engine.read_r9()?;
    // Stack args (Win64 home space): bInheritHandles @0x28, dwCreationFlags
    // @0x30, lpEnvironment @0x38, lpCurrentDirectory @0x40, lpStartupInfo
    // @0x48, lpProcessInformation @0x50. Attributes/flags/current-directory
    // semantics are accepted and ignored (documented emulator scope).
    let inherit_handles = arg(engine, 4).unwrap_or(0) != 0;
    let creation_flags = arg(engine, 5).unwrap_or(0);
    let environment_va = arg(engine, 6)?;
    let startup_info_va = arg(engine, 8).unwrap_or(0);
    let process_information_va = arg(engine, 9)?;
    let inherit_handle_list = extended_startup_handle_list(engine, creation_flags, startup_info_va);
    create_process(
        ctx,
        true,
        app_name_va,
        command_line_va,
        environment_va,
        process_information_va,
        "CreateProcessW",
        inherit_handles,
        startup_info_va,
        inherit_handle_list,
    )
}

/// Handles `KERNEL32.dll!CreateProcessA`.
pub fn handle_create_process_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let app_name_va = engine.read_rcx()?;
    let command_line_va = engine.read_rdx()?;
    let _proc_attrs = engine.read_r8()?;
    let _thread_attrs = engine.read_r9()?;
    let inherit_handles = arg(engine, 4).unwrap_or(0) != 0;
    let creation_flags = arg(engine, 5).unwrap_or(0);
    let environment_va = arg(engine, 6)?;
    let startup_info_va = arg(engine, 8).unwrap_or(0);
    let process_information_va = arg(engine, 9)?;
    let inherit_handle_list = extended_startup_handle_list(engine, creation_flags, startup_info_va);
    create_process(
        ctx,
        false,
        app_name_va,
        command_line_va,
        environment_va,
        process_information_va,
        "CreateProcessA",
        inherit_handles,
        startup_info_va,
        inherit_handle_list,
    )
}

/// Handles `KERNEL32.dll!GetExitCodeProcess` — mirror of
/// `handle_get_exit_code_thread`: read the Process object's exit-code atomic.
pub fn handle_get_exit_code_process(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine.read_rcx()?;
    let out_va = engine.read_rdx()?;
    // Pseudohandle (HANDLE)-1 = the current process: always STILL_ACTIVE.
    let code = if handle == u64::MAX {
        crate::STILL_ACTIVE
    } else if let Some(p) = state.kernel.sync.process_by_handle(handle) {
        p.exit_code.load(std::sync::atomic::Ordering::Acquire)
    } else {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return ctx.finish(0);
    };
    if out_va != 0 {
        drop(engine.mem_write(out_va, &code.to_le_bytes()));
    }
    state.process.last_error = 0;
    ctx.finish(1)
}

/// The handle list a `STARTUPINFOEXW` restricts inheritance to.
///
/// Only `EXTENDED_STARTUPINFO_PRESENT` makes `lpStartupInfo` a `STARTUPINFOEXW`;
/// without the flag the same pointer is a plain `STARTUPINFOW` and the eight
/// bytes past it belong to whatever the caller put there, so the flag has to be
/// tested before the pointer is trusted. `None` means "no restriction" —
/// `bInheritHandles` then has its ordinary, unfiltered meaning.
fn extended_startup_handle_list(
    engine: &mut dyn wie_cpu::CpuEngine,
    creation_flags: u64,
    startup_info_va: u64,
) -> Option<Vec<u64>> {
    if creation_flags & EXTENDED_STARTUPINFO_PRESENT == 0 {
        return None;
    }
    startup_info_handle_list(engine, startup_info_va)
}

/// Handles `KERNEL32.dll!OpenProcess` — look up a child pid and return its
/// kernel handle (same handle value the creator received).
pub fn handle_open_process(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let _desired_access = engine.read_rcx()?;
    let _inherit_handle = engine.read_rdx()?;
    let pid_raw = engine.read_r8()?;
    let pid = u32::try_from(pid_raw & 0xffff_ffff).unwrap_or(u32::MAX);
    if pid == state.process.process_id {
        // The current process's own pid → the (HANDLE)-1 pseudohandle.
        state.process.last_error = 0;
        return ctx.finish(u64::MAX);
    }
    // A handle of the opener's own, not the creator's: see
    // `SyncState::open_process` for why one close must not drop the other.
    if let Some(handle) = state.kernel.sync.open_process(pid) {
        state.process.last_error = 0;
        return ctx.finish(handle);
    }
    // A child naming its PARENT. This session registers only the children it
    // spawned, so the process that spawned *it* has no object here — and a
    // sandboxed child needs one: Chromium's renderer duplicates handles FROM
    // the browser (`DuplicateHandle(browser, …)`), and `OpenProcess(parent_pid)`
    // is the only handle it can name it by. The registered object never
    // finishes, which is the honest approximation: the parent may outlive the
    // child, and nothing in the emulator runs the parent's exit path on the
    // child's behalf.
    if state.process.parent_process_id != 0 && pid == state.process.parent_process_id {
        let (handle, _object) = state.kernel.sync.register_process(pid);
        state.process.last_error = 0;
        return ctx.finish(handle);
    }
    state.process.last_error = ERROR_INVALID_PARAMETER;
    ctx.finish(0)
}

/// `S_OK` — the `HRESULT` both thread-description calls return on success.
const THREAD_DESCRIPTION_S_OK: u64 = 0;
/// `E_HANDLE` — the `HRESULT` for a thread handle the process does not hold.
const THREAD_DESCRIPTION_E_HANDLE: u64 = 0x8007_0006;
/// `E_INVALIDARG` — the `HRESULT` for a NULL out-pointer or a bad buffer.
const THREAD_DESCRIPTION_E_INVALIDARG: u64 = 0x8007_0057;

/// The thread object `handle` names, mapping the `CURRENT_THREAD` pseudo-handle
/// (`-2`) to the calling thread.
fn thread_object_for_handle(
    state: &WinApiState,
    handle: u64,
) -> Option<std::sync::Arc<crate::sync_obj::ThreadObject>> {
    if handle == u64::MAX - 1 {
        return state
            .kernel
            .sync
            .thread_by_tid(state.kernel.threads.current_tid());
    }
    state.kernel.sync.thread_by_handle(handle)
}

/// Handles `KERNEL32.dll!SetThreadDescription`.
///
/// The description is real per-thread state: `GetThreadDescription` reads it
/// back, which is what Chromium's thread-name plumbing does on Windows 10. A
/// NULL description clears it, as documented.
pub(crate) fn handle_set_thread_description(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    const API: &str = "SetThreadDescription";
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine.read_rcx().context(API)?;
    let description_va = engine.read_rdx().context(API)?;

    let Some(thread) = thread_object_for_handle(state, handle) else {
        return ctx.finish(THREAD_DESCRIPTION_E_HANDLE);
    };
    let description = if description_va == 0 {
        Vec::new()
    } else {
        read_guest_utf16_lossy(engine, description_va, MAX_DESCRIPTION_UNITS)?
            .encode_utf16()
            .collect()
    };
    match thread.description.lock() {
        Ok(mut slot) => *slot = description,
        Err(poisoned) => *poisoned.into_inner() = description,
    }
    ctx.finish(THREAD_DESCRIPTION_S_OK)
}

/// Handles `KERNEL32.dll!GetThreadDescription`.
///
/// The description comes back in a `LocalAlloc` block the caller frees with
/// `LocalFree`, so it is allocated from the guest heap rather than from a static
/// page: a caller that frees it must not take the process heap with it.
pub(crate) fn handle_get_thread_description(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    const API: &str = "GetThreadDescription";
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let handle = engine.read_rcx().context(API)?;
    let out_va = engine.read_rdx().context(API)?;

    if out_va == 0 {
        return ctx.finish(THREAD_DESCRIPTION_E_INVALIDARG);
    }
    let Some(thread) = thread_object_for_handle(state, handle) else {
        return ctx.finish(THREAD_DESCRIPTION_E_HANDLE);
    };
    let description = match thread.description.lock() {
        Ok(slot) => slot.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    };
    // A never-named thread answers with an empty string, not NULL: Windows
    // returns the empty description and `S_OK`.
    let mut bytes = Vec::with_capacity(description.len().saturating_mul(2).saturating_add(2));
    for unit in &description {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes.extend_from_slice(&0_u16.to_le_bytes());
    let size = u64::try_from(bytes.len()).context("thread description length")?;
    let block = allocate_fake_heap_block(engine, &ctx.heap, size);
    if block == 0 {
        return ctx.finish(THREAD_DESCRIPTION_E_INVALIDARG);
    }
    engine
        .mem_write(block, &bytes)
        .with_context(|| format!("{API}: failed to write the description block"))?;
    write_guest_u64(engine, out_va, block)?;
    ctx.finish(THREAD_DESCRIPTION_S_OK)
}

/// Cap on one thread description read from guest memory, in UTF-16 units.
const MAX_DESCRIPTION_UNITS: usize = 512;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{test_engine, test_environment, test_state};
    use wie_cpu::CpuEngine;

    /// `SetThreadDescription` / `GetThreadDescription` are real per-thread
    /// state: the name comes back out of the same thread object, and an
    /// unnamed thread answers with an empty string rather than NULL.
    #[test]
    fn thread_description_round_trips_through_the_thread_object() {
        const TEXT: u64 = 0x3000;
        const OUT: u64 = 0x3100;
        let mut engine = test_engine();
        let mut state = test_state();
        let (handle, _object) = state
            .kernel
            .sync
            .register_thread(0x7777, wie_cpu::ThreadContext::new());

        let units: Vec<u16> = "worker-1".encode_utf16().chain([0]).collect();
        let mut bytes = Vec::new();
        for unit in &units {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        engine.mem_write(TEXT, &bytes).expect("seed description");

        engine.write_rcx(handle).ok();
        engine.write_rdx(TEXT).ok();
        let set = handle_set_thread_description(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("SetThreadDescription");
        assert_eq!(set.return_value, THREAD_DESCRIPTION_S_OK);

        engine.write_rcx(handle).ok();
        engine.write_rdx(OUT).ok();
        let got = handle_get_thread_description(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("GetThreadDescription");
        assert_eq!(got.return_value, THREAD_DESCRIPTION_S_OK);

        let mut pointer = [0_u8; 8];
        engine
            .mem_read(OUT, &mut pointer)
            .expect("read out pointer");
        let block = u64::from_le_bytes(pointer);
        assert_ne!(block, 0, "the description is a heap block, not NULL");
        assert_eq!(
            read_guest_utf16_lossy(&mut engine, block, 64).expect("read description"),
            "worker-1"
        );

        // A NULL description clears the name; reading it back gives "".
        engine.write_rcx(handle).ok();
        engine.write_rdx(0).ok();
        let cleared = handle_set_thread_description(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("SetThreadDescription(NULL)");
        assert_eq!(cleared.return_value, THREAD_DESCRIPTION_S_OK);
        engine.write_rcx(handle).ok();
        engine.write_rdx(OUT).ok();
        let got = handle_get_thread_description(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("GetThreadDescription after clear");
        assert_eq!(got.return_value, THREAD_DESCRIPTION_S_OK);
        engine
            .mem_read(OUT, &mut pointer)
            .expect("read out pointer");
        assert_eq!(
            read_guest_utf16_lossy(&mut engine, u64::from_le_bytes(pointer), 8)
                .expect("read cleared description"),
            ""
        );

        // An unknown handle is E_HANDLE, not a silent success.
        engine.write_rcx(0xdead_0000).ok();
        engine.write_rdx(OUT).ok();
        let missing = handle_get_thread_description(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("GetThreadDescription on a bad handle");
        assert_eq!(missing.return_value, THREAD_DESCRIPTION_E_HANDLE);
    }

    /// Chromium asks for 8 MiB worker stacks, four at a time in the browser
    /// process. A request that spans several slot strides must consume every
    /// slot it touches, or the neighbouring threads' stacks overlap and their
    /// frames alias — one thread's spill becomes the other's local.
    #[test]
    fn a_stack_larger_than_one_stride_keeps_the_next_threads_stack_clear() {
        const EIGHT_MIB: usize = 0x80_0000;
        let requests = [
            EIGHT_MIB, EIGHT_MIB, EIGHT_MIB, EIGHT_MIB, 0x10_0000, 0x1000,
        ];
        let mut slot = 1_u32;
        let mut taken: Vec<(u64, u64)> = Vec::new();
        for size in requests {
            let base = stack_base_for_slot(slot);
            let size_u64 = u64::try_from(size).unwrap_or(u64::MAX);
            taken.push((base, base.saturating_add(size_u64)));
            slot = slot.saturating_add(stack_slots_for(size));
        }
        for (i, a) in taken.iter().enumerate() {
            for b in taken.iter().skip(i + 1) {
                assert!(a.1 <= b.0 || b.1 <= a.0, "{a:?} overlaps {b:?}");
            }
        }
        // A request that fits one stride still costs one slot, so the default
        // worker stack does not inflate the region.
        assert_eq!(stack_slots_for(DEFAULT_WORKER_STACK), 1);
        assert_eq!(stack_slots_for(EIGHT_MIB), 4);
    }

    /// The slot cursor only ever grows, and the region it walks is finite: past
    /// its end the next base is the guest environment block. A stack placed
    /// there is the second owner of pages the layout already mapped, and
    /// `mem_map` does not refuse an occupied range, so the thread's entry frame
    /// silently overwrites whatever was there.
    #[test]
    fn a_worker_stack_never_lands_on_pages_the_layout_already_mapped() {
        const ONE_MIB: usize = 0x10_0000;
        // The guest environment block, the first thing mapped after the region.
        const BLOCK: u64 = 0x3000_0000;
        assert_eq!(
            WORKER_STACK_REGION_END, BLOCK,
            "the region has to end where the block starts"
        );
        let mut engine = test_engine();
        let mut state = test_state();

        // The first slot past the region: its base is the environment block.
        let slot = u32::try_from((BLOCK - WORKER_STACK_REGION_BASE) / WORKER_STACK_STRIDE)
            .expect("slot index fits u32");
        assert_eq!(
            stack_base_for_slot(slot),
            BLOCK,
            "the first slot past the region is the block that follows it"
        );
        state.kernel.sync.next_stack_slot = slot;

        // Occupy it the way the session layout does, with a marker fill.
        assert_eq!(
            engine
                .virtual_alloc(BLOCK, ONE_MIB, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE,)
                .expect("map the block that follows the region"),
            BLOCK
        );
        let marker = vec![0xAA_u8; ONE_MIB];
        engine.mem_write(BLOCK, &marker).expect("fill the block");

        spawn_guest_thread(
            &mut engine,
            &mut state,
            0,
            0x5000,
            GuestEntryArgs::default(),
            0,
            0,
        )
        .expect("spawn a thread whose slot is taken");
        let stacked = state
            .kernel
            .sync
            .pending_spawns
            .last()
            .expect("the spawn is pending")
            .stack_base;
        let size = u64::try_from(ONE_MIB).expect("size fits u64");
        assert!(
            stacked < BLOCK || stacked >= BLOCK + size,
            "stack {stacked:#x} lands on the block that follows the region"
        );
        let mut after = [0_u8; 8];
        engine
            .mem_read(BLOCK + size - 0x28, &mut after)
            .expect("read the block back");
        assert_eq!(
            after, [0xAA; 8],
            "the thread's entry frame overwrote the block's owner"
        );
    }
}
