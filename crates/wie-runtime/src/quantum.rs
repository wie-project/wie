//! Shared per-thread quantum executor: activate → run → resolve → dispatch → park → finish.
//!
//! The primary session pump (`session/pump.rs`) and guest workers
//! (`mt_runtime.rs`) both drive the same per-quantum state machine. The
//! machine owns the WinAPI lock ordering (locked only around activation /
//! last-error TEB sync / dispatch, never across pure guest execution or
//! host parks), the active-TID rules, the instruction budget, and the
//! thread-finish transitions. Primary-only behaviors — the static DllMain
//! phase, guest-callback completion, session journaling, the bridge and
//! child-spawn control signals — are injected through the [`QuantumHooks`]
//! delegate; the defaults are the worker behavior.

use crate::hooks::{ResolvedFakeApi, resolve_fake_api_at};
use crate::memory::RuntimeMemoryLayout;
use crate::mt_runtime::{LockWaitStats, OrderedState, ProcessConfig, lock_wait};
use crate::trace::EntryTraceTermination;
use anyhow::{Context, Result};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wie_cpu::activity::{self, Activity, Wait};
use wie_cpu::{CodeHookOutcome, CpuEngine, CpuError, InvalidMemoryAccess, RunUntilHook};
use wie_winapi::port::{
    HandlerContext, HostParkReason, WinApiControlSignal, WinApiId, WinApiState, resolve_cs_queue,
    resolve_wait_target, sleep_park_duration,
};

/// Engine-only `KERNEL32` VA calls that skip the `shared_winapi` mutex.
#[derive(Debug, Clone, Copy)]
enum VaFastOp {
    /// `VirtualAlloc(lpAddress, dwSize, flAllocationType, flProtect)`.
    Alloc,
    /// `VirtualFree(lpAddress, dwSize, dwFreeType)`.
    Free,
    /// `VirtualProtect(lpAddress, dwSize, flNewProtect, lpflOldProtect)`.
    Protect,
}

/// Atomic SRWLock Try*/Release calls that skip the `shared_winapi` mutex.
#[derive(Debug, Clone, Copy)]
enum SrwFastOp {
    /// `TryAcquireSRWLockExclusive` / `RtlTryAcquireSRWLockExclusive`.
    TryAcquireExclusive,
    /// `TryAcquireSRWLockShared` / `RtlTryAcquireSRWLockShared`.
    TryAcquireShared,
    /// `ReleaseSRWLockExclusive` / `RtlReleaseSRWLockExclusive`.
    ReleaseExclusive,
    /// `ReleaseSRWLockShared` / `RtlReleaseSRWLockShared`.
    ReleaseShared,
}

/// One lock-free fast-path stop that ran without `shared_winapi`.
///
/// The delegate journals, charges and times it exactly as it would a stop that
/// went through [`QuantumHooks::dispatch`], so bypassing the mutex does not
/// change the run summary or the `max_api` accounting.
pub(crate) struct FastStop<'a> {
    /// Resolved `(library, name, traits)` of the stop.
    pub(crate) resolved: &'a ResolvedFakeApi,
    /// Per-quantum API index (journal ordering).
    pub(crate) api_index: usize,
    /// Fake-VA address the guest stopped at.
    pub(crate) hook_address: u64,
    /// Value written into RAX by the fast path.
    pub(crate) return_value: u64,
    /// Guest return address popped off the stack for that write.
    pub(crate) return_address: u64,
    /// Handler wall time, when the delegate asked for timing.
    pub(crate) handler_ns: Option<u128>,
}

/// What a thread that drives guest code keeps between two quanta, so that most
/// of them start without the WinAPI lock.
#[derive(Default)]
pub(crate) struct ThreadLink {
    /// The thread's TEB holds its last error. Between stops that slot is the
    /// only copy that counts, because the guest writes it with no stop. While a
    /// handler runs, the shared state holds the value instead: it is absorbed
    /// when the stop takes the lock, and published when the handler is done.
    teb_current: bool,
    /// Taken from the shared state by the first quantum.
    shared: Option<ProcessLink>,
}

/// The parts of the shared WinAPI state that work without its lock.
struct ProcessLink {
    gate: Arc<wie_winapi::port::QuantumGate>,
    lock_queues: wie_winapi::port::SrwWaitersHandle,
}

/// Next action for the caller after one shared quantum.
#[derive(Debug, Clone)]
pub(crate) enum Step {
    /// Run another quantum immediately.
    Next,
    /// The quantum ran pure guest code with no fake-API hook. The worker
    /// yields before retrying; the primary never produces this (its
    /// no-hook accounting returns `Next` or `Stop` directly).
    PureCompute,
    /// Park on a host wait outside the WinAPI lock, then re-enter the same
    /// guest API. Spawn draining and the post-wait dying policy are the
    /// caller's.
    Park(HostParkReason),
    /// The thread exited. Workers mark the `Thread` kernel object finished;
    /// the primary treats it as `ExitProcess`.
    ExitThread(u32),
    /// Hard stop with a session-level termination reason.
    Stop(EntryTraceTermination),
}

/// Longest stretch a parked `Sleep` goes without looking for process death.
const SLEEP_SLICE: Duration = Duration::from_millis(50);

/// How long a `Sleep` or refresh wait parks; nothing for the other reasons.
pub(crate) fn sleep_of(reason: &HostParkReason) -> Duration {
    match *reason {
        HostParkReason::Sleep { milliseconds } => sleep_park_duration(milliseconds),
        HostParkReason::VBlank => wie_winapi::port::until_vblank(),
        _ => Duration::ZERO,
    }
}

/// Sleep for `duration`, cut short once `dying` holds: a thread in
/// `Sleep(INFINITE)` must not outlive the process.
pub(crate) fn sleep_unless(duration: Duration, mut dying: impl FnMut() -> bool) {
    let started = Instant::now();
    while let Some(left) = duration.checked_sub(started.elapsed()) {
        if left.is_zero() {
            break;
        }
        std::thread::sleep(left.min(SLEEP_SLICE));
        if dying() {
            break;
        }
    }
}

/// Longest a parked `HostParkReason::PthreadWait` blocks without looking for
/// process death, alongside the tokens its wake queue delivers.
pub(crate) const PARK_WAKE_CAP: Duration = Duration::from_millis(50);

/// The same for a worker, whose waits only look for process death: nothing waits
/// for a parked worker to notice it, while an idle app has a hundred of them, and
/// at 50 ms their wake-ups took more CPU than the app did. The primary keeps the
/// short one, because its waits also run the threadpool's timers.
const WORKER_WAKE_CAP: Duration = Duration::from_millis(500);
/// [`WORKER_WAKE_CAP`] for a wait that takes milliseconds.
const WORKER_WAKE_CAP_MS: u32 = 500;

/// How long a thread waits for a guest lock before it offers its vCPU to others.
const LOCK_PARK_KEEPS_VCPU: Duration = Duration::from_millis(RELEASE_MIN_WAIT_MS);

/// Wait for a release of the guest lock `queue` belongs to; the caller then
/// retries the lock.
pub(crate) fn park_on_lock_queue(
    engine: &mut dyn CpuEngine,
    queue: &wie_winapi::port::CsWaitQueue,
) {
    if queue.spin() || queue.park(LOCK_PARK_KEEPS_VCPU) {
        return;
    }
    engine.release_hw_context_if_scarce();
    let _released = queue.park(WORKER_WAKE_CAP);
}

/// `ERROR_TIMEOUT` (winerror.h).
const ERROR_TIMEOUT: u32 = 1460;
/// `STATUS_TIMEOUT` (ntstatus.h).
const STATUS_TIMEOUT: u32 = 0x102;

/// Block in `WaitOnAddress` on the registration the handler left for `tid`, and
/// return what the call returns. `stop` is asked at least every `cap`; a wait it
/// ends counts as a wake-up, which the guest checks for itself.
pub(crate) fn park_on_address(
    winapi: &Arc<Mutex<WinApiState>>,
    stats: &LockWaitStats,
    tid: u32,
    (timeout_ms, nt_status): (u32, bool),
    cap: Duration,
    mut stop: impl FnMut() -> bool,
) -> u32 {
    let wait = lock_wait(winapi, stats).scheduler().take_address_wait(tid);
    let mut stopped = false;
    let woken = wait.is_none_or(|wait| {
        wait.wait(timeout_ms, cap, || {
            stopped = stop();
            stopped
        })
    });
    match (woken || stopped, nt_status) {
        (true, false) => 1,
        (true, true) => 0,
        (false, true) => STATUS_TIMEOUT,
        (false, false) => {
            let mut winapi_state = lock_wait(winapi, stats);
            winapi_state.activate_thread(tid);
            winapi_state.set_last_error(ERROR_TIMEOUT);
            0
        }
    }
}

/// Block on the host park the handler queued for `tid`, outside the WinAPI
/// lock, then let the caller re-enter that handler — which re-checks its own
/// condition with whatever guest timeout is left.
///
/// The handler samples the wake queue's sequence while it still holds the
/// WinAPI lock, then returns the park signal. This registers on the same
/// queue's waiter registry *before* it re-reads that sequence, so a wake
/// landing between the two is seen rather than lost. The slice the handler
/// chose caps the block: it is the handler's own liveness bound (a parked
/// `TerminateThread` / `ExitProcess` is noticed by the re-entry, not by a
/// token), which is why an idle thread re-enters a handful of times per
/// second instead of once per millisecond. A spurious re-entry — no queued
/// park — yields briefly so the handler can re-check right away.
pub(crate) fn park_on_queued_wake(
    winapi: &Mutex<WinApiState>,
    stats: &LockWaitStats,
    tid: u32,
    cap: Duration,
    drain: &mut dyn FnMut(),
) {
    // Pending CreateThread spawns start before the park, not after it: a
    // thread about to block may be the one whose peer is still unstarted.
    drain();
    let (park, inbox) = {
        let mut winapi_state = lock_wait(winapi, stats);
        let inbox = winapi_state.wake_hub().inbox_for(tid);
        (wie_winapi::port::take_park(&mut winapi_state, tid), inbox)
    };
    let Some(park) = park else {
        std::thread::sleep(Duration::from_millis(1));
        return;
    };
    let deadline = Instant::now() + park.slice;
    park.queue.enter_wait(&inbox);
    loop {
        if park.queue.observe() != park.observed {
            break;
        }
        if Instant::now() >= deadline {
            break;
        }
        // Read under the lock and release it before the wait: the thread that
        // will wake us needs the same mutex to publish its wake.
        let dying = { lock_wait(winapi, stats).is_process_dying() };
        if dying {
            break;
        }
        drain();
        inbox.wait_bounded(Some(deadline), cap);
    }
    park.queue.exit_wait(&inbox);
}

/// Primary-specific behaviors injected into the shared quantum loop.
///
/// The default implementations are the worker behavior: no session tracing,
/// no callbacks, no DllMain phase. The primary session pump overrides the
/// methods that journal, charge API stops, bridge to the host, and complete
/// guest callbacks.
pub(crate) trait QuantumHooks {
    /// Called once per quantum, before activation, with no WinAPI lock held.
    /// Returns the API index for this quantum (the primary allocates and
    /// journals it; workers return 0).
    fn prepare_quantum(&mut self, _core: &mut QuantumCore<'_>) -> Result<usize> {
        Ok(0)
    }

    /// Called once before the first quantum. The primary prepares the first
    /// static `DllMain(PROCESS_ATTACH)` call when static dependencies exist.
    fn prepare_first_quantum(&mut self, _core: &mut QuantumCore<'_>) -> Result<()> {
        Ok(())
    }

    /// Called right after activation, under the WinAPI lock, before the
    /// guest quantum. The worker observes `process_dying` and finishes its
    /// thread here; the primary returns `None`.
    fn on_activated(
        &mut self,
        _core: &mut QuantumCore<'_>,
        _st: &mut WinApiState,
    ) -> Result<Option<Step>> {
        Ok(None)
    }

    /// Whether [`Self::on_activated`] must run before every quantum, and not only
    /// before those that take the lock anyway.
    fn needs_activation(&self) -> bool {
        false
    }

    /// RIP was 0 at quantum start. `Some(va)` resumes from `va` (the primary
    /// dispatches the PE entry point); `None` means the thread returned and
    /// exits with the low u32 of RAX (worker semantics).
    fn zero_rip_begin(&mut self, _core: &mut QuantumCore<'_>) -> Result<Option<u64>> {
        Ok(None)
    }

    /// Run-outcome pre-check (run error / invalid memory), called before the
    /// shared SEH handling. The worker recognizes its pthread-return
    /// trampoline, ret-to-0 exit, and hard-fault exits here; the primary
    /// returns `None` so the shared SEH / diagnostic handling applies.
    fn on_run_fault(
        &mut self,
        _core: &mut QuantumCore<'_>,
        _run: &RunUntilHook,
        _error: Option<&CpuError>,
    ) -> Result<Option<Step>> {
        Ok(None)
    }

    /// A non-divide-by-zero run error stopped the engine. Reached only when
    /// [`Self::on_run_fault`] declined the error (the primary). The default
    /// builds the generic emulation-error diagnostic; the primary adds the
    /// last journaled API for context.
    fn on_run_error(
        &mut self,
        core: &mut QuantumCore<'_>,
        error: &CpuError,
        api_index: usize,
    ) -> Result<Step> {
        let rip = core
            .engine()
            .read_rip()
            .context("failed to read RIP after runtime emulation error")?;
        let rsp = core
            .engine()
            .read_rsp()
            .context("failed to read RSP after runtime emulation error")?;
        let mut slot = [0_u8; 8];
        let slot_va = rsp.wrapping_add(0x160);
        let slot_val = core
            .engine()
            .mem_read(slot_va, &mut slot)
            .ok()
            .map(|()| u64::from_le_bytes(slot));
        Ok(Step::Stop(EntryTraceTermination::RuntimeStop(format!(
            "emulation error (api_index={api_index}, last_api=-): {error}; \
             rip={rip:#018x}; rsp={rsp:#018x}; [rsp+0x160]={slot_val:?}"
        ))))
    }

    /// No fake-API hook this quantum. The worker yields and retries; the
    /// primary accounts no-hook slices and may stop the session.
    fn on_no_hook(&mut self, _core: &mut QuantumCore<'_>, _begin: u64) -> Result<Step> {
        Ok(Step::PureCompute)
    }

    /// The guest reached a fake-API hook this quantum, so any *run* of
    /// consecutive no-hook slices is over. Called before the stop is claimed or
    /// dispatched (a park retry, a delegate-owned hook and a normal dispatch all
    /// end the run the same way). The default ignores it — only the primary's
    /// no-hook accounting cares.
    fn on_hook_stop(&mut self, _core: &mut QuantumCore<'_>) {}

    /// A fake-API hook the delegate owns (the primary's static DllMain return
    /// trampoline), handled under the WinAPI lock. `Some(step)` claims the
    /// hook; `None` falls through to the shared callback / SEH / resolve /
    /// dispatch path.
    fn claim_hook_locked(
        &mut self,
        _core: &mut QuantumCore<'_>,
        _st: &mut WinApiState,
        _address: u64,
    ) -> Result<Option<Step>> {
        Ok(None)
    }

    /// Guest-callback return trampoline. The delegate owns the WinAPI lock
    /// guard so it can drop it while completing the callback frame (the
    /// completion re-locks through the core). Default: ignore (workers never
    /// run bridged callbacks).
    fn on_callback_return(
        &mut self,
        _core: &mut QuantumCore<'_>,
        _guard: OrderedState<'_>,
        _address: u64,
        _api_index: usize,
    ) -> Result<Step> {
        Ok(Step::Next)
    }

    /// A shared SEH continuation ran successfully. Observation point for the
    /// primary's journaling + API charging.
    fn on_seh_continue(
        &mut self,
        _core: &mut QuantumCore<'_>,
        _api_index: usize,
        _address: u64,
        _return_value: u64,
        _return_address: u64,
    ) {
    }

    /// Resolved fake-API stop — the full dispatch policy. The delegate owns
    /// the WinAPI lock guard (bridges / callbacks / child spawns drop it and
    /// re-lock through the core). The default is the worker policy.
    fn dispatch(
        &mut self,
        core: &mut QuantumCore<'_>,
        guard: OrderedState<'_>,
        resolved: &ResolvedFakeApi,
        hook_address: u64,
        api_index: usize,
    ) -> Result<Step> {
        dispatch_worker_policy(core, guard, resolved, hook_address, api_index, None)
    }

    /// Whether the delegate wants per-quantum timing observations (the
    /// primary's `WIE_RUNTIME_PROFILE`).
    fn wants_timing(&self) -> bool {
        false
    }

    /// A fast-path stop ran with only the engine (heap shard / guest VA op) —
    /// no WinAPI lock and no [`Self::dispatch`]. The delegate journals, charges
    /// and times it here.
    fn on_fast_stop(&mut self, _stop: FastStop<'_>) {}

    /// One `run_until_stop` quantum elapsed (`emu_ns`).
    fn on_emu_time(&mut self, _core: &mut QuantumCore<'_>, _ns: u128) {}

    /// A fake-API hook resolved (`resolve_ns`).
    fn on_resolved(&mut self, _core: &mut QuantumCore<'_>, _ns: u128) {}
}

/// Saved frame for one in-flight guest callback on a worker thread.
#[derive(Debug, Clone, Copy)]
pub(crate) enum WorkerCallbackKind {
    OneShot(wie_winapi::port::GuestCallbackRequest),
    Enumeration {
        request: wie_winapi::port::GuestCallbackRequest,
        id: u64,
    },
    InitOnce(wie_winapi::port::InitOnceCallbackRequest),
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct WorkerPendingCallback {
    pub(crate) dispatch_rsp: u64,
    pub(crate) kind: WorkerCallbackKind,
}

/// The default dispatch policy as a free function — the worker behavior the
/// [`QuantumHooks::dispatch`] default delegates to, exposed so a delegate can
/// wrap it with its own observation (the worker's `WIE_RUNTIME_PROFILE`
/// handler timing) without duplicating the policy body and risking drift.
pub(crate) fn dispatch_worker_policy(
    core: &mut QuantumCore<'_>,
    mut guard: OrderedState<'_>,
    resolved: &ResolvedFakeApi,
    _hook_address: u64,
    _api_index: usize,
    pending_callbacks: Option<&mut Vec<WorkerPendingCallback>>,
) -> Result<Step> {
    let winapi_state = &mut *guard;
    if winapi_state.is_process_dying() || winapi_state.is_thread_stopping(winapi_state.active_tid())
    {
        return Ok(Step::ExitThread(1));
    }
    if resolved.traits.exit_process() {
        if wie_winapi::dll_lifecycle::process_exiting(core.engine(), winapi_state)? {
            return Ok(Step::Next);
        }
        winapi_state.scheduler().mark_process_dying();
        // Flush buffered CRT console output (printf/puts buffer in the
        // guest stream; fwrite bypasses it). Windows flushes stdout at
        // process exit — without this, trailing printf output is lost.
        winapi_state.flush_console();
        winapi_state.flush_files_at_exit(core.engine());
        let code =
            u32::try_from(core.engine().read_rcx().unwrap_or(0) & u64::from(u32::MAX)).unwrap_or(0);
        winapi_state.scheduler().set_exit_code(code);
        return Ok(Step::ExitThread(code));
    }
    match core.run_handler(winapi_state, resolved) {
        Ok(_) => {
            // Publish handler writes (`process.last_error`) back to this
            // thread's per-thread slot and its engine's GS-relative TEB
            // slot before the next quantum.
            core.publish_last_error(winapi_state);
            Ok(Step::Next)
        }
        Err(e) => {
            if let Some(WinApiControlSignal::ExitThread { code }) = e.downcast_ref() {
                return Ok(Step::ExitThread(*code));
            }
            // A worker that raised an exception nobody handled ends the
            // PROCESS, not just itself: record the code the primary must
            // report, stop every peer, and leave the guest at the raise site
            // instead of resuming a frame that no longer exists.
            if let Some(WinApiControlSignal::UnhandledException { code }) = e.downcast_ref() {
                let recent = crate::api_ring::snapshot(core.soft_apis());
                winapi_state.scheduler().set_exit_code(*code);
                winapi_state.scheduler().mark_process_dying();
                winapi_state.scheduler().broadcast_shutdown();
                winapi_state.flush_console();
                winapi_state.flush_files_at_exit(core.engine());
                tracing::error!(
                    code = format_args!("{code:#x}"),
                    tid = winapi_state.active_tid(),
                    last_apis = %recent.join(" <- "),
                    "unhandled exception ends the process"
                );
                return Ok(Step::ExitThread(*code));
            }
            // `TerminateProcess` on this session's own process: the guest asked
            // to end the PROCESS and Windows does not resume it, so the code
            // the primary reports is this one. Returning instead would execute
            // whatever the caller left behind — Chromium leaves an `int3`, which
            // turned a deliberate exit into `[FAULT] exc=0x80000003`.
            if let Some(WinApiControlSignal::TerminateProcess { code }) = e.downcast_ref() {
                winapi_state.scheduler().set_exit_code(*code);
                winapi_state.scheduler().mark_process_dying();
                winapi_state.scheduler().broadcast_shutdown();
                winapi_state.flush_console();
                winapi_state.flush_files_at_exit(core.engine());
                tracing::warn!(
                    code = format_args!("{code:#x}"),
                    tid = winapi_state.active_tid(),
                    "TerminateProcess ends the process from a worker thread"
                );
                return Ok(Step::ExitThread(*code));
            }
            if let Some(WinApiControlSignal::HostPark { reason }) = e.downcast_ref() {
                winapi_state.publish_last_error_to_guest(core.engine());
                // Flush coalesced publishes only when the worker is about
                // to block (park) — a repaint cycle's BitBlt + control
                // paints across dispatches publish once at the park
                // boundary instead of once per dispatch. Workers have no
                // guest callbacks.
                winapi_state.present().drain_pending_publishes();
                return Ok(Step::Park(*reason));
            }
            if let Some(WinApiControlSignal::GuestCallbackRequested { request }) = e.downcast_ref()
                && let Some(callbacks) = pending_callbacks
            {
                let trampoline = core.layout().callback_return_trampoline_va;
                let dispatch_rsp = crate::guest_callback::install_guest_callback_frame(
                    core.engine(),
                    request,
                    trampoline,
                )?;
                callbacks.push(WorkerPendingCallback {
                    dispatch_rsp,
                    kind: WorkerCallbackKind::OneShot(*request),
                });
                return Ok(Step::Next);
            }
            if let Some(WinApiControlSignal::InitOnceCallbackRequested { request }) =
                e.downcast_ref()
                && let Some(callbacks) = pending_callbacks
            {
                let trampoline = core.layout().callback_return_trampoline_va;
                let dispatch_rsp = crate::guest_callback::install_guest_init_once_frame(
                    core.engine(),
                    request,
                    trampoline,
                )?;
                callbacks.push(WorkerPendingCallback {
                    dispatch_rsp,
                    kind: WorkerCallbackKind::InitOnce(*request),
                });
                return Ok(Step::Next);
            }
            if let Some(WinApiControlSignal::EnumerationCallbackRequested {
                request,
                enumeration_id,
            }) = e.downcast_ref()
                && let Some(callbacks) = pending_callbacks
            {
                let trampoline = core.layout().callback_return_trampoline_va;
                let dispatch_rsp = core.engine().read_rsp()?;
                crate::guest_callback::install_guest_enum_callback_frame(
                    core.engine(),
                    request,
                    trampoline,
                    dispatch_rsp,
                )?;
                callbacks.push(WorkerPendingCallback {
                    dispatch_rsp,
                    kind: WorkerCallbackKind::Enumeration {
                        request: *request,
                        id: *enumeration_id,
                    },
                });
                return Ok(Step::Next);
            }
            if let Some(WinApiControlSignal::ChildProcessSpawnRequested {
                host_path,
                command_line,
                environment,
                current_directory,
                inherited,
                stdio,
                create_suspended,
            }) = e.downcast_ref()
            {
                // Chromium launches its renderer, GPU and utility children from
                // worker threads. The spawn body is the primary pump's
                // (`session/child_spawn.rs`): it drops the WinAPI lock around
                // the child build and its host thread, then writes the handles
                // into THIS thread's pending slot so the handler's re-entry
                // completes on the thread that called `CreateProcessW`.
                let caller_tid = winapi_state.active_tid();
                return Ok(crate::session::child_spawn::spawn_child_process(
                    core,
                    guard,
                    caller_tid,
                    crate::session::child_spawn::ChildSpawnRequest {
                        host_path: host_path.clone(),
                        command_line: command_line.clone(),
                        environment: environment.clone(),
                        current_directory: current_directory.clone(),
                        inherited: inherited.clone(),
                        stdio: stdio.clone(),
                        create_suspended: *create_suspended,
                    },
                ));
            }
            if let Some(WinApiControlSignal::TaskDialogBridgeRequested { request }) =
                e.downcast_ref()
            {
                let caller_tid = winapi_state.active_tid();
                return Ok(crate::session::pump::run_task_dialog_bridge(
                    core, guard, caller_tid, request,
                ));
            }
            if let Some(WinApiControlSignal::FileDialogBridgeRequested { request }) =
                e.downcast_ref()
            {
                let caller_tid = winapi_state.active_tid();
                return Ok(crate::session::pump::run_file_dialog_bridge(
                    core, guard, caller_tid, request,
                ));
            }
            if let Some(WinApiControlSignal::CrossProcessMemoryRequested { target_pid, op }) =
                e.downcast_ref()
            {
                // Chromium's sandbox broker runs on a worker thread: the
                // operation needs the target session's memory, so the guard goes
                // back to `session/xproc.rs` to be dropped before the peer's
                // address space is touched.
                let caller_tid = winapi_state.active_tid();
                return Ok(crate::session::xproc::complete_memory(
                    core,
                    guard,
                    caller_tid,
                    crate::session::xproc::CrossMemory {
                        target_pid: *target_pid,
                        op: *op,
                    },
                ));
            }
            if let Some(WinApiControlSignal::CrossProcessDuplicateRequested {
                source_pid,
                source_handle,
                target_pid,
                desired_access,
                inherit,
                close_source,
            }) = e.downcast_ref()
            {
                // A worker thread doing the same cross-session duplication the
                // pump arm handles: hand the guard back so `session/xproc.rs`
                // can drop it, then take each session's lock on its own.
                let caller_tid = winapi_state.active_tid();
                return Ok(crate::session::xproc::complete_duplicate(
                    core,
                    guard,
                    caller_tid,
                    crate::session::xproc::CrossDuplicate {
                        source_pid: *source_pid,
                        source_handle: *source_handle,
                        target_pid: *target_pid,
                        desired_access: *desired_access,
                        inherit: *inherit,
                        close_source: *close_source,
                    },
                ));
            }
            tracing::warn!(
                tid = format_args!("{:#x}", winapi_state.active_tid()),
                library = %resolved.library,
                name = %resolved.name,
                error = %e,
                "worker handler error; exiting thread"
            );
            Ok(Step::ExitThread(1))
        }
    }
}

/// The shared executor for one guest thread's quantum loop.
///
/// Holds the three resources every quantum needs — the per-thread engine,
/// the process-wide config, and the shared WinAPI state mutex — plus the
/// thread identity (`tid`) the loop must keep active.
pub(crate) struct QuantumCore<'a> {
    /// Guest CPU engine for the thread this executor drives.
    engine: &'a mut dyn CpuEngine,
    /// Process-wide config (layout, environment, soft-API table).
    config: &'a ProcessConfig,
    /// Shared WinAPI state mutex.
    winapi: &'a Arc<Mutex<WinApiState>>,
    /// Session-level heap shard (`Arc<Mutex<GuestHeap>>` next to `winapi`).
    heap: &'a Arc<Mutex<wie_winapi::port::GuestHeap>>,
    /// Lock-free `shared_winapi` wait accumulators (guest-side timing).
    lock_wait_stats: &'a LockWaitStats,
    /// What this thread kept from its last quantum.
    link: &'a mut ThreadLink,
    /// Guest TID this executor drives.
    tid: u32,
    /// Inclusive end of the fake-API stop window (precomputed).
    fake_api_end: u64,
}

impl<'a> QuantumCore<'a> {
    pub(crate) fn new(
        engine: &'a mut dyn CpuEngine,
        config: &'a ProcessConfig,
        winapi: &'a Arc<Mutex<WinApiState>>,
        heap: &'a Arc<Mutex<wie_winapi::port::GuestHeap>>,
        tid: u32,
        lock_wait_stats: &'a LockWaitStats,
        link: &'a mut ThreadLink,
    ) -> Result<Self> {
        activity::bind(config.process_id);
        Ok(Self {
            engine,
            config,
            winapi,
            heap,
            lock_wait_stats,
            link,
            tid,
            fake_api_end: config.layout.fake_api_end(),
        })
    }

    /// Guest CPU engine (unlocked; used for register/memory access).
    pub(crate) fn engine(&mut self) -> &mut dyn CpuEngine {
        self.engine
    }

    /// Process-wide layout (fixed guest VA geometry + tuning scalars).
    pub(crate) fn layout(&self) -> &RuntimeMemoryLayout {
        &self.config.layout
    }

    /// Soft fake-API table the hook range resolves through.
    pub(crate) fn soft_apis(&self) -> &crate::hooks::SoftApiTable {
        &self.config.soft_apis
    }

    /// The shared `WinApiState` mutex, cloneable so a control-signal policy can
    /// re-acquire it after dropping the guard it was handed (cross-session
    /// work: see `session/xproc.rs`).
    pub(crate) fn winapi_arc(&self) -> Arc<Mutex<WinApiState>> {
        Arc::clone(self.winapi)
    }

    /// The lock-wait accumulators, for an acquisition made outside
    /// [`Self::with_locked`] on the same diagnostics path.
    pub(crate) fn lock_wait_stats(&self) -> &LockWaitStats {
        self.lock_wait_stats
    }

    /// Run `f` with the engine and the WinAPI lock held. The lock is released
    /// when `f` returns — callers that must block (bridges, waits) do so
    /// outside `with_locked`.
    pub(crate) fn with_locked<R>(
        &mut self,
        f: impl FnOnce(&mut dyn CpuEngine, &mut WinApiState) -> R,
    ) -> R {
        let mut winapi_state = lock_wait(self.winapi, self.lock_wait_stats);
        f(self.engine, &mut winapi_state)
    }

    /// Shared dispatch mechanics: build a `HandlerContext` and invoke the
    /// dense or string dispatcher. Returns the raw handler outcome.
    pub(crate) fn run_handler(
        &mut self,
        winapi_state: &mut WinApiState,
        resolved: &ResolvedFakeApi,
    ) -> Result<wie_winapi::port::WinApiHandlerResult> {
        let mut ctx = HandlerContext::new(self.engine, self.config.environment, winapi_state);
        if let Some(id) = resolved.winapi_id {
            wie_winapi::port::dispatch_winapi_id(&mut ctx, id)
        } else if let Some(handler) = resolved.handler {
            handler(&mut ctx)
        } else {
            wie_winapi::port::dispatch_winapi(&mut ctx, &resolved.library, &resolved.name)
        }
    }

    /// Whether `id` is in the heap fast set (`HeapAlloc`/`HeapFree`/`HeapSize`/`HeapReAlloc`).
    ///
    /// Hot `HeapAlloc`/`HeapFree` stops bypass the global `WinApiState` mutex
    /// and run with only the heap shard + engine (order `global -> heap` when
    /// both are taken). Checked before taking the global guard.
    fn is_heap_fast(id: WinApiId) -> bool {
        matches!(
            id,
            WinApiId::Kernel32Heapalloc
                | WinApiId::Kernel32Heapfree
                | WinApiId::Kernel32Heapsize
                | WinApiId::Kernel32Heaprealloc
        )
    }

    /// Try the heap-only fast path for `address`.
    ///
    /// Returns `Some(step)` when `address` resolves to a heap fast id and the
    /// operation was handled with only the heap shard + engine. `None` means
    /// the caller should take the global guard and run the normal dispatch.
    fn try_heap_fast<H: QuantumHooks>(
        &mut self,
        address: u64,
        api_index: usize,
        hooks: &mut H,
    ) -> Result<Option<Step>> {
        let Some(resolved) = resolve_fake_api_at(address, self.soft_apis()) else {
            return Ok(None);
        };
        let Some(id) = resolved.winapi_id else {
            return Ok(None);
        };
        if !Self::is_heap_fast(id) {
            return Ok(None);
        }
        const HEAP_ZERO_MEMORY: u64 = 0x0000_0008;
        const HEAP_SIZE_FAILURE: u64 = u64::MAX;
        const ERROR_INVALID_HANDLE: u32 = 6;
        let heap = Arc::clone(self.heap);
        let engine: &mut dyn wie_cpu::CpuEngine = &mut *self.engine;
        let return_value = match id {
            WinApiId::Kernel32Heapalloc => {
                let heap_handle = engine.read_rcx()?;
                let flags = engine.read_rdx()?;
                let size = engine.read_r8()?;
                if heap_handle == 0 {
                    0
                } else {
                    let alloc_size = if size == 0 { 1 } else { size };
                    let addr = heap
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .alloc_coherent(engine, alloc_size);
                    if addr != 0 && (flags & HEAP_ZERO_MEMORY) != 0 {
                        let zero_len = heap
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .size_of(addr)
                            .unwrap_or(alloc_size);
                        if let Ok(len) = usize::try_from(zero_len)
                            && len > 0
                            && !engine.mem_fill(addr, 0, len)
                        {
                            let zeros = vec![0_u8; len];
                            engine.mem_write(addr, &zeros)?;
                        }
                    }
                    addr
                }
            }
            WinApiId::Kernel32Heapfree => {
                let _heap_handle = engine.read_rcx()?;
                let _flags = engine.read_rdx()?;
                let memory = engine.read_r8()?;
                let is_freed = if memory == 0 {
                    true
                } else {
                    heap.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .free_coherent(engine, memory)
                };
                if !is_freed {
                    let slot_va = engine
                        .gs_base()
                        .saturating_add(wie_cpu::guest_layout::TEB_LAST_ERROR_OFFSET);
                    drop(engine.mem_write(slot_va, &ERROR_INVALID_HANDLE.to_le_bytes()));
                    engine.return_from_win64_api(0)?;
                    return Ok(Some(Step::Next));
                }
                1
            }
            WinApiId::Kernel32Heapsize => {
                let _heap_handle = engine.read_rcx()?;
                let _flags = engine.read_rdx()?;
                let memory = engine.read_r8()?;
                heap.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .size_from_header(engine, memory)
                    .filter(|&s| s != 0)
                    .unwrap_or(HEAP_SIZE_FAILURE)
            }
            WinApiId::Kernel32Heaprealloc => {
                let heap_handle = engine.read_rcx()?;
                let flags = engine.read_rdx()?;
                let memory = engine.read_r8()?;
                let new_size = engine.read_r9()?;
                if heap_handle == 0 || memory == 0 {
                    0
                } else if new_size == 0 {
                    let _ = heap
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .free_coherent(engine, memory);
                    0
                } else {
                    let (new_addr, old_size) = heap
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .realloc_coherent(engine, memory, new_size)?;
                    if new_addr == 0 {
                        0
                    } else if (flags & HEAP_ZERO_MEMORY) == 0 || new_size <= old_size {
                        new_addr
                    } else {
                        let zero_len =
                            usize::try_from(new_size.saturating_sub(old_size)).unwrap_or(0);
                        if zero_len > 0 {
                            let dst = new_addr.wrapping_add(old_size);
                            if !engine.mem_fill(dst, 0, zero_len) {
                                let zeros = vec![0_u8; zero_len];
                                engine.mem_write(dst, &zeros)?;
                            }
                        }
                        new_addr
                    }
                }
            }
            _ => return Ok(None),
        };
        engine.return_from_win64_api(return_value)?;
        let _ = api_index;
        let _ = hooks;
        Ok(Some(Step::Next))
    }

    /// Which engine-only `KERNEL32` VA call `resolved` is, if any.
    ///
    /// All three handlers in `wie_winapi::kernel32::memory` are engine-only:
    /// they read their Win64 arguments from registers, run one `virtual_*` op
    /// and report through the last-error slot. None of them reads or writes
    /// `WinApiState` (the sole state touch is the process last-error alias,
    /// which the dispatch boundary folds into the guest TEB — reproduced here),
    /// none of them can park or raise a control signal, and none of them bumps
    /// the window mirror `HandlerContext::finish` reconciles. So the same work
    /// can run without the global mutex, and any future change on that side
    /// that *does* need the lock must delete its row here.
    fn va_fast_op(resolved: &ResolvedFakeApi) -> Option<VaFastOp> {
        // A dense id or an exit-process/guest-stub classification means the
        // stop is not the string-dispatched `KERNEL32!Virtual*` shape below.
        if resolved.winapi_id.is_some()
            || resolved.traits.exit_process()
            || resolved.traits.guest_stub()
        {
            return None;
        }
        if !resolved.library.eq_ignore_ascii_case("KERNEL32.dll") {
            return None;
        }
        let name = resolved.name.as_str();
        if name.eq_ignore_ascii_case("VirtualAlloc") {
            Some(VaFastOp::Alloc)
        } else if name.eq_ignore_ascii_case("VirtualFree") {
            Some(VaFastOp::Free)
        } else if name.eq_ignore_ascii_case("VirtualProtect") {
            Some(VaFastOp::Protect)
        } else {
            None
        }
    }

    /// Try the engine-only VA fast path for `address` (`VirtualAlloc` /
    /// `VirtualFree` / `VirtualProtect`).
    ///
    /// Returns `Some(step)` when the stop was handled with only the engine, the
    /// same contract as [`Self::try_heap_fast`]. The bodies mirror
    /// `handle_virtual_alloc` / `handle_virtual_free` / `handle_virtual_protect`
    /// argument for argument, including the `usize` conversions and the
    /// `win32_from_cpu_error` mapping, so the guest cannot tell which path ran.
    fn try_va_fast<H: QuantumHooks>(
        &mut self,
        address: u64,
        api_index: usize,
        hooks: &mut H,
    ) -> Result<Option<Step>> {
        // The three are string-dispatched soft entries, so a dense export /
        // alias / COM address is rejected on the bit-decode alone — the table
        // lookup and entry clone only happen for the stop that can match.
        if !matches!(
            wie_winapi::port::decode_fake_va(address),
            Some(wie_winapi::port::FakeVa::Unresolved(_))
        ) {
            return Ok(None);
        }
        let Some(resolved) = resolve_fake_api_at(address, self.soft_apis()) else {
            return Ok(None);
        };
        let Some(op) = Self::va_fast_op(&resolved) else {
            return Ok(None);
        };
        const ERROR_INVALID_PARAMETER: u32 = 87;
        let timed = hooks.wants_timing().then(Instant::now);
        let engine: &mut dyn CpuEngine = &mut *self.engine;
        let (return_value, last_error) = match op {
            VaFastOp::Alloc => {
                let addr = engine.read_rcx()?;
                let size = engine.read_rdx()?;
                let alloc_type = u32::try_from(engine.read_r8()? & 0xffff_ffff).unwrap_or(0);
                let protect = u32::try_from(engine.read_r9()? & 0xffff_ffff).unwrap_or(0);
                let size_usize = usize::try_from(size).unwrap_or(usize::MAX);
                if size_usize == usize::MAX {
                    (0, ERROR_INVALID_PARAMETER)
                } else {
                    match engine.virtual_alloc(addr, size_usize, alloc_type, protect) {
                        Ok(base) => {
                            tracing::debug!(
                                addr,
                                size,
                                alloc_type,
                                protect,
                                base,
                                "VirtualAlloc ok"
                            );
                            (base, 0)
                        }
                        Err(error) => {
                            let last_error = wie_cpu::win32_from_cpu_error(&error)
                                .unwrap_or(ERROR_INVALID_PARAMETER);
                            tracing::debug!(
                                addr,
                                size,
                                alloc_type,
                                protect,
                                error = %error,
                                last_error,
                                "VirtualAlloc failed"
                            );
                            (0, last_error)
                        }
                    }
                }
            }
            VaFastOp::Free => {
                let addr = engine.read_rcx()?;
                let size = engine.read_rdx()?;
                let free_type = u32::try_from(engine.read_r8()? & 0xffff_ffff).unwrap_or(0);
                let size_usize = usize::try_from(size).unwrap_or(usize::MAX);
                if size_usize == usize::MAX {
                    (0, ERROR_INVALID_PARAMETER)
                } else {
                    match engine.virtual_free(addr, size_usize, free_type) {
                        Ok(()) => (1, 0),
                        Err(error) => {
                            let last_error = wie_cpu::win32_from_cpu_error(&error)
                                .unwrap_or(ERROR_INVALID_PARAMETER);
                            (0, last_error)
                        }
                    }
                }
            }
            VaFastOp::Protect => {
                let addr = engine.read_rcx()?;
                let size = engine.read_rdx()?;
                let new_protect = u32::try_from(engine.read_r8()? & 0xffff_ffff).unwrap_or(0);
                let old_prot = engine.read_r9()?;
                // Microsoft Learn: a NULL or invalid lpflOldProtect fails.
                if old_prot == 0 {
                    (0, ERROR_INVALID_PARAMETER)
                } else {
                    let size_usize = usize::try_from(size).unwrap_or(usize::MAX);
                    if size_usize == 0 || size_usize == usize::MAX {
                        (0, ERROR_INVALID_PARAMETER)
                    } else {
                        match engine.virtual_protect(addr, size_usize, new_protect) {
                            Ok(old) => {
                                engine.mem_write(old_prot, &old.to_le_bytes())?;
                                (1, 0)
                            }
                            Err(error) => {
                                let last_error = wie_cpu::win32_from_cpu_error(&error)
                                    .unwrap_or(ERROR_INVALID_PARAMETER);
                                (0, last_error)
                            }
                        }
                    }
                }
            }
        };
        // The guest-visible last error is the engine's GS-relative TEB word.
        // Writing it here is what keeps the fast path lock-free.
        let slot_va = engine
            .gs_base()
            .saturating_add(wie_cpu::guest_layout::TEB_LAST_ERROR_OFFSET);
        drop(engine.mem_write(slot_va, &last_error.to_le_bytes()));
        let return_address = engine.return_from_win64_api(return_value)?;
        hooks.on_fast_stop(FastStop {
            resolved: &resolved,
            api_index,
            hook_address: address,
            return_value,
            return_address,
            handler_ns: timed.map(|t0| t0.elapsed().as_nanos()),
        });
        Ok(Some(Step::Next))
    }

    /// Classify a soft-table stop as a lock-free atomic SRWLock operation.
    ///
    /// None of `TryAcquireSRWLock*` / `ReleaseSRWLock*` touch `WinApiState`
    /// beyond the detached `SrwWaitersHandle`, none can park, and none touch
    /// `last_error`.
    fn srw_fast_op(resolved: &ResolvedFakeApi) -> Option<SrwFastOp> {
        if resolved.winapi_id.is_some() || resolved.traits.exit_process() {
            return None;
        }
        let name = resolved.name.as_str();
        if resolved.library.eq_ignore_ascii_case("KERNEL32.dll") {
            if name.eq_ignore_ascii_case("TryAcquireSRWLockExclusive") {
                Some(SrwFastOp::TryAcquireExclusive)
            } else if name.eq_ignore_ascii_case("TryAcquireSRWLockShared") {
                Some(SrwFastOp::TryAcquireShared)
            } else if name.eq_ignore_ascii_case("ReleaseSRWLockExclusive") {
                Some(SrwFastOp::ReleaseExclusive)
            } else if name.eq_ignore_ascii_case("ReleaseSRWLockShared") {
                Some(SrwFastOp::ReleaseShared)
            } else {
                None
            }
        } else if resolved.library.eq_ignore_ascii_case("ntdll.dll") {
            if name.eq_ignore_ascii_case("RtlTryAcquireSRWLockExclusive") {
                Some(SrwFastOp::TryAcquireExclusive)
            } else if name.eq_ignore_ascii_case("RtlTryAcquireSRWLockShared") {
                Some(SrwFastOp::TryAcquireShared)
            } else if name.eq_ignore_ascii_case("RtlReleaseSRWLockExclusive") {
                Some(SrwFastOp::ReleaseExclusive)
            } else if name.eq_ignore_ascii_case("RtlReleaseSRWLockShared") {
                Some(SrwFastOp::ReleaseShared)
            } else {
                None
            }
        } else {
            None
        }
    }

    /// Try the lock-free atomic SRWLock fast path for `address`, avoiding
    /// `shared_winapi` completely on high-frequency Try*/Release stops.
    fn try_srw_fast<H: QuantumHooks>(
        &mut self,
        address: u64,
        api_index: usize,
        hooks: &mut H,
    ) -> Result<Option<Step>> {
        if !matches!(
            wie_winapi::port::decode_fake_va(address),
            Some(
                wie_winapi::port::FakeVa::Unresolved(_)
                    | wie_winapi::port::FakeVa::UnresolvedAlias(_)
            )
        ) {
            return Ok(None);
        }
        let Some(waiters) = self.link.shared.as_ref().map(|shared| &shared.lock_queues) else {
            return Ok(None);
        };
        let Some(resolved) = resolve_fake_api_at(address, self.soft_apis()) else {
            return Ok(None);
        };
        let Some(op) = Self::srw_fast_op(&resolved) else {
            return Ok(None);
        };
        let timed = hooks.wants_timing().then(Instant::now);
        let engine: &mut dyn CpuEngine = &mut *self.engine;
        let lock_va = engine.read_rcx()?;
        let return_value = match op {
            SrwFastOp::TryAcquireExclusive => {
                u64::from(wie_winapi::port::try_acquire_srw_exclusive_fast(
                    engine, self.tid, lock_va, waiters,
                )?)
            }
            SrwFastOp::TryAcquireShared => u64::from(
                wie_winapi::port::try_acquire_srw_shared_fast(engine, self.tid, lock_va, waiters)?,
            ),
            SrwFastOp::ReleaseExclusive => {
                wie_winapi::port::release_srw_exclusive_fast(engine, self.tid, lock_va, waiters)?;
                0
            }
            SrwFastOp::ReleaseShared => {
                wie_winapi::port::release_srw_shared_fast(engine, self.tid, lock_va, waiters)?;
                0
            }
        };
        let return_address = engine.return_from_win64_api(return_value)?;
        hooks.on_fast_stop(FastStop {
            resolved: &resolved,
            api_index,
            hook_address: address,
            return_value,
            return_address,
            handler_ns: timed.map(|t0| t0.elapsed().as_nanos()),
        });
        Ok(Some(Step::Next))
    }

    /// Start a quantum without the WinAPI lock, when this thread's TEB holds its
    /// last error and nobody is exiting the process.
    fn enter_without_lock<H: QuantumHooks>(
        &mut self,
        hooks: &H,
    ) -> Option<wie_winapi::port::QuantumPass> {
        if !self.link.teb_current || hooks.needs_activation() {
            return None;
        }
        let gate = &self.link.shared.as_ref()?.gate;
        let pass = Arc::clone(gate).enter();
        (!pass.is_closed()).then_some(pass)
    }

    /// Start a quantum under the WinAPI lock: make this thread the active one,
    /// let the delegate stop it (`Err`), and publish its last error.
    fn activate<H: QuantumHooks>(
        &mut self,
        hooks: &mut H,
    ) -> Result<Result<wie_winapi::port::QuantumPass, Step>> {
        let mut winapi_state = lock_wait(self.winapi, self.lock_wait_stats);
        if winapi_state.active_tid() != self.tid {
            winapi_state.activate_thread(self.tid);
        }
        // Bind the identity to THIS host thread, not to the shared `active`
        // slot: the mutex is about to be released for the guest quantum, so a
        // peer thread's activation must not change what `current_tid()` reports
        // here.
        wie_winapi::port::bind_current_tid(self.tid);
        if let Some(step) = hooks.on_activated(self, &mut winapi_state)? {
            return Ok(Err(step));
        }
        let gate = winapi_state.scheduler().quantum_gate();
        if self.link.shared.is_none() {
            self.link.shared = Some(ProcessLink {
                gate: Arc::clone(&gate),
                lock_queues: winapi_state.srw_waiters_handle(),
            });
        }
        // Counted under the lock that a process exit is claimed under, so the
        // exiting thread sees every quantum that can still run.
        let pass = gate.enter();
        if !self.link.teb_current {
            let last_error = winapi_state.active_last_error();
            winapi_state.set_last_error(last_error);
            self.publish_last_error(&mut winapi_state);
        }
        Ok(Ok(pass))
    }

    /// Hand the last error a handler left in the shared state to the guest. After
    /// this the state's copy no longer counts, so nothing may change it until the
    /// next stop.
    pub(crate) fn publish_last_error(&mut self, winapi_state: &mut WinApiState) {
        winapi_state.publish_last_error_to_guest(self.engine);
        self.link.teb_current = true;
    }

    /// One iteration of the shared quantum state machine.
    ///
    /// Lock discipline mirrors the session pump exactly: the WinAPI lock is
    /// taken only around activation / last-error mirror sync / dispatch /
    /// resolve, never across pure guest execution or host parks.
    pub(crate) fn step<H: QuantumHooks>(&mut self, hooks: &mut H) -> Result<Step> {
        let api_index = hooks.prepare_quantum(self)?;

        let running = match self.enter_without_lock(hooks) {
            Some(pass) => pass,
            None => match self.activate(hooks)? {
                Ok(pass) => pass,
                Err(step) => return Ok(step),
            },
        };

        // Determine the run VA. RIP 0 means entry-not-yet-reached (primary)
        // or ThreadProc returned (worker).
        let begin = match self
            .engine
            .read_rip()
            .context("failed to read RIP before runtime step")?
        {
            0 => match hooks.zero_rip_begin(self)? {
                Some(va) => va,
                None => {
                    // Worker: the start routine ret'd to the planted 0 return
                    // address; RAX carries the exit code.
                    let code =
                        u32::try_from(self.engine.read_rax().unwrap_or(0) & u64::from(u32::MAX))
                            .unwrap_or(0);
                    return Ok(Step::ExitThread(code));
                }
            },
            current_rip => current_rip,
        };

        // One guest quantum (vm or iced) — no WinAPI lock.
        let wants_timing = hooks.wants_timing();
        let emu_t0 = wants_timing.then(Instant::now);
        let run = self.engine.run_until_stop(
            begin,
            0,
            0,
            self.config.layout.instruction_budget,
            self.config.layout.fake_api.base,
            self.fake_api_end,
        );
        drop(running);
        if let Some(t0) = emu_t0 {
            hooks.on_emu_time(self, t0.elapsed().as_nanos());
        }

        // Worker fault pre-checks run BEFORE the WinAPI lock is taken: the
        // pthread-return path re-locks through the core (`with_locked`), so a
        // held guard would self-deadlock the worker. The primary never claims
        // here and falls through to the locked SEH / diagnostic handling.
        match &run {
            Ok(result) => {
                let outcome = RunUntilHook {
                    code: result.code,
                    invalid_memory: result.invalid_memory,
                };
                if let Some(step) = hooks.on_run_fault(self, &outcome, None)? {
                    return Ok(step);
                }
            }
            Err(error) => {
                let empty = RunUntilHook {
                    code: CodeHookOutcome::default(),
                    invalid_memory: InvalidMemoryAccess::default(),
                };
                if let Some(step) = hooks.on_run_fault(self, &empty, Some(error))? {
                    return Ok(step);
                }
            }
        }

        // A fake-API stop ends the guest's run of consecutive no-hook work,
        // whatever claims it below (heap fast path, delegate-owned hook,
        // callback return, SEH continuation, dispatch). Reported here, once,
        // so every claim path resets the same counter and no path can forget.
        if let Ok(result) = &run
            && result.code.hit
            && !result.invalid_memory.hit
        {
            hooks.on_hook_stop(self);
        }

        // Lock-free fast paths, before the global WinApiState mutex:
        // - heap ids (HeapAlloc/Free/Size/ReAlloc) run with only the heap
        //   shard + engine (order `global -> heap` when both are taken, but the
        //   fast path takes only heap) and reuse the fast_sync noisy
        //   accounting;
        // - the engine-only VA ops (VirtualAlloc/Free/Protect) need nothing
        //   but the engine.
        // Anything either path declines falls through to the locked dispatch.
        if let Ok(result) = &run {
            let outcome = RunUntilHook {
                code: result.code,
                invalid_memory: result.invalid_memory,
            };
            if outcome.code.hit
                && !outcome.invalid_memory.hit
                && let Some(step) = self.try_heap_fast(outcome.code.address, api_index, hooks)?
            {
                return Ok(step);
            }
            if outcome.code.hit
                && !outcome.invalid_memory.hit
                && let Some(step) = self.try_va_fast(outcome.code.address, api_index, hooks)?
            {
                return Ok(step);
            }
            if outcome.code.hit
                && !outcome.invalid_memory.hit
                && let Some(step) = self.try_srw_fast(outcome.code.address, api_index, hooks)?
            {
                return Ok(step);
            }
        }

        // Handle the outcome under the lock. Workers may have activated
        // themselves while we ran pure guest code without the WinAPI lock —
        // reclaim this thread's identity before any dispatch that uses
        // `current_tid()` (CS owner, TLS, waits).
        let mut guard = lock_wait(self.winapi, self.lock_wait_stats);
        if guard.active_tid() != self.tid {
            guard.activate_thread(self.tid);
        }
        wie_winapi::port::bind_current_tid(self.tid);
        guard.absorb_guest_last_error(self.engine);
        // Until a handler finishes, the next quantum starts under the lock. That
        // also covers a slice that made no call: a thread that only computes
        // must keep asking whether it has to stop.
        self.link.teb_current = false;

        match run {
            Ok(result) => {
                let outcome = RunUntilHook {
                    code: result.code,
                    invalid_memory: result.invalid_memory,
                };
                if outcome.invalid_memory.hit {
                    let soft_apis = self.soft_apis().clone();
                    crate::session::fault_capture(
                        self.engine,
                        &guard,
                        guard.active_tid(),
                        &outcome.invalid_memory,
                        &soft_apis,
                    );
                    // Route through guest SEH before terminating.
                    match wie_winapi::port::dispatch_hardware_fault(
                        self.engine,
                        &mut guard,
                        outcome.invalid_memory.exception_code,
                        outcome.invalid_memory.address,
                    ) {
                        Ok(result) => {
                            // Handler found — guest continues at catch block.
                            tracing::trace!(
                                exc = outcome.invalid_memory.exception_code,
                                addr = outcome.invalid_memory.address,
                                resume_rip = result.return_value,
                                "hardware fault handled by guest SEH"
                            );
                            return Ok(Step::Next);
                        }
                        Err(_unhandled) => {
                            tracing::debug!(
                                exc = outcome.invalid_memory.exception_code,
                                "unhandled hardware fault"
                            );
                            return Ok(Step::Stop(crate::session::invalid_memory_diagnostic(
                                self.engine,
                                &outcome.invalid_memory,
                            )?));
                        }
                    }
                }
                if !outcome.code.hit {
                    return hooks.on_no_hook(self, begin);
                }
                self.handle_hook(hooks, guard, outcome.code.address, api_index)
            }
            Err(CpuError::DivideByZero(div_rip)) => {
                match wie_winapi::port::dispatch_hardware_fault(
                    self.engine,
                    &mut guard,
                    wie_cpu::exception_code::INT_DIVIDE_BY_ZERO,
                    div_rip,
                ) {
                    Ok(result) => {
                        tracing::trace!(
                            rip = div_rip,
                            resume_rip = result.return_value,
                            "divide-by-zero handled by SEH"
                        );
                        Ok(Step::Next)
                    }
                    Err(_) => {
                        tracing::debug!(rip = div_rip, "unhandled divide-by-zero");
                        Ok(Step::Stop(EntryTraceTermination::RuntimeStop(format!(
                            "integer divide by zero at rip={div_rip:#x}"
                        ))))
                    }
                }
            }
            Err(error) => hooks.on_run_error(self, &error, api_index),
        }
    }

    /// Hook-hit processing: the guest `syscall` slot, delegate-owned hooks
    /// (DllMain), the guest-callback trampoline, the shared SEH continuation,
    /// resolution, and dispatch.
    fn handle_hook<H: QuantumHooks>(
        &mut self,
        hooks: &mut H,
        guard: OrderedState<'_>,
        address: u64,
        api_index: usize,
    ) -> Result<Step> {
        // A guest `syscall` stops on a per-SSN slot; the export behind it is the
        // one its stub belongs to, so the stop continues as that export's own
        // fake VA.
        if let Some(ssn) = wie_cpu::syscall::syscall_slot_ssn(address) {
            return self.handle_syscall(hooks, guard, ssn, api_index);
        }
        self.dispatch_hook(hooks, guard, address, api_index)
    }

    /// A guest `syscall`, answered by the handler of the export its SSN names.
    ///
    /// The Win64 syscall ABI puts the first argument in `r10` where the Win64
    /// *call* ABI puts it in `rcx` — an `ntdll` stub copies one to the other, a
    /// hand-written `syscall` need not — so the argument is moved back before
    /// dispatch, and every handler below reads it the same way it always has.
    ///
    /// `rsp` needs no help: at the `syscall` of a service stub it points at the
    /// stub caller's return address with the stack arguments above it, which is
    /// exactly the frame the handler ABI reads, and
    /// [`wie_cpu::CpuEngine::return_from_win64_api`] then pops what the stub's
    /// trailing `ret` would have popped.
    fn handle_syscall<H: QuantumHooks>(
        &mut self,
        hooks: &mut H,
        guard: OrderedState<'_>,
        ssn: u16,
        api_index: usize,
    ) -> Result<Step> {
        // `gpr[10]` is the raw index of `r10` in both backends' register file.
        let arg0 = self.engine.snapshot_thread_context().gpr[10];
        self.engine.write_rcx(arg0)?;
        match self.syscall_target(ssn) {
            Some(target) => self.dispatch_hook(hooks, guard, target, api_index),
            None => {
                // An SSN this `ntdll` publishes no export for. Windows answers
                // `STATUS_INVALID_SYSTEM_SERVICE` and the stub returns it, which
                // is `return_from_win64_api` with that status and nothing else.
                self.engine
                    .return_from_win64_api(wie_winapi::ntdll::STATUS_INVALID_SYSTEM_SERVICE)?;
                Ok(Step::Next)
            }
        }
    }

    /// The fake VA the `ntdll` export `ssn` names resolves to, if this session
    /// has it.
    ///
    /// The same choice session init makes for a module's export thunks —
    /// a dense `WinApiId` where one exists, the interned soft slot otherwise —
    /// which is why a `syscall` and a `call` to the same export land on one
    /// handler.
    fn syscall_target(&self, ssn: u16) -> Option<u64> {
        let (library, name) = wie_winapi::port::ntdll_syscall_export(ssn)?;
        if let Some(id) = wie_winapi::port::resolve_winapi_id(library, name) {
            return Some(wie_winapi::port::encode_export(id));
        }
        self.soft_apis().va_for(library, name)
    }

    /// The hook-hit half of [`Self::handle_hook`], once the stop is known to
    /// name an API rather than a syscall.
    fn dispatch_hook<H: QuantumHooks>(
        &mut self,
        hooks: &mut H,
        mut guard: OrderedState<'_>,
        address: u64,
        api_index: usize,
    ) -> Result<Step> {
        // Delegate-owned hooks (primary: static DllMain return), under lock.
        {
            let winapi_state = &mut *guard;
            if let Some(step) = hooks.claim_hook_locked(self, winapi_state, address)? {
                return Ok(step);
            }
        }
        // Guest-callback return trampoline — the delegate owns the guard so
        // it can drop the WinAPI lock while completing the callback frame.
        if address == self.config.layout.callback_return_trampoline_va {
            return hooks.on_callback_return(self, guard, address, api_index);
        }
        let winapi_state = &mut *guard;
        // SEH / C++ EH continuation (UnwindMap actions, MSVC catch funclets).
        if address == wie_winapi::port::seh_continue_trampoline_va() {
            match wie_winapi::port::continue_pending(self.engine, winapi_state) {
                Ok(result) => {
                    hooks.on_seh_continue(
                        self,
                        api_index,
                        address,
                        result.return_value,
                        result.return_address,
                    );
                    self.publish_last_error(winapi_state);
                    return Ok(Step::Next);
                }
                Err(error) => {
                    return Ok(Step::Stop(EntryTraceTermination::RuntimeStop(format!(
                        "failed to continue SEH sequence: {error}"
                    ))));
                }
            }
        }
        // Resolve the stop VA into dispatch metadata.
        let wants_timing = hooks.wants_timing();
        let resolve_t0 = wants_timing.then(Instant::now);
        let resolved_opt = resolve_fake_api_at(address, self.soft_apis());
        let Some(resolved) = resolved_opt else {
            return Ok(Step::Stop(EntryTraceTermination::RuntimeStop(format!(
                "unresolved fake API at {address:#018x}"
            ))));
        };
        if let Some(t0) = resolve_t0 {
            hooks.on_resolved(self, t0.elapsed().as_nanos());
        }
        // Publish WHO is holding `shared_winapi` for as long as this handler
        // runs under it, so a peer that blocks in `lock_timed` right now records
        // the API it was waiting on, not just how long it waited. Copied out of
        // `self` first: the mark borrows the shared stats, not the core, so
        // `hooks.dispatch` below can still take `&mut self`. One relaxed gate
        // load when profiling is off (see `LockWaitStats::mark_holder`).
        let (wait_stats, tid) = (self.lock_wait_stats, u64::from(self.tid));
        let _holder = wait_stats.mark_holder(tid, address);
        // Remember this stop for the fault report (see `crate::api_ring`): the
        // handler that answered wrongly a few stops before a trap is what
        // names the cause, and the guest prints nothing when the trap is the
        // crash. One relaxed store, no formatting, no lock.
        crate::api_ring::record(address);
        // Dispatch — the delegate owns the guard (bridges / callbacks / child
        // spawns release and re-acquire the lock through the core).
        let _handler = activity::enter_handler(&resolved.name);
        hooks.dispatch(self, guard, &resolved, address, api_index)
    }

    /// Read `process_dying` under the wait lock, releasing the lock before
    /// returning: `on_dying` re-acquires the same mutex and would
    /// self-deadlock if invoked while a guard were still held.
    fn is_process_dying(winapi: &Arc<Mutex<WinApiState>>, stats: &LockWaitStats) -> bool {
        let winapi_state = lock_wait(winapi, stats);
        winapi_state.is_process_dying()
    }

    /// Block on a host wait reason outside the WinAPI lock, observing
    /// `process_dying` so teardown never deadlocks.
    ///
    /// `drain` runs before infinite-wait slices (the primary drains pending
    /// `CreateThread` spawns so nested workers keep starting; workers pass a
    /// no-op — the primary's drain covers the process). `on_dying` runs when
    /// `process_dying` is observed mid-wait (workers finish their tid; the
    /// primary just returns `WAIT_FAILED`).
    ///
    /// Returns `Some(wait_result)` for the reasons that complete the parked API
    /// — the wait-carrying `WaitObject` / `WaitMultiple` / `WaitOnAddress`, plus
    /// `Sleep`, whose result is always 0 —
    /// so the caller writes it back into RAX via
    /// `return_from_win64_api` after its own post-wait policy, and `None` for
    /// the retry reasons (`CriticalSection` / `PthreadWait`), where the handler
    /// re-enters and re-checks its condition.
    pub(crate) fn park(
        &mut self,
        reason: HostParkReason,
        drain: &mut dyn FnMut(),
        on_dying: &mut dyn FnMut(),
    ) -> Option<u32> {
        // Every wait below drains once per slice, which is where a thread that
        // parked while vCPUs were plentiful notices they no longer are. Without
        // it the idle threads of a large process keep theirs for good and the
        // ones that have work starve.
        let _wait = activity::enter(waiting_for(&reason));
        let engine = &mut *self.engine;
        let drain: &mut dyn FnMut() = &mut || {
            release_before_park(engine, &reason);
            drain();
        };
        match reason {
            HostParkReason::CriticalSection { cs } => {
                // Clone queue under lock, park **without** process locks so the
                // CS owner can Leave and wake us.
                let queue = {
                    let mut winapi_state = lock_wait(self.winapi, self.lock_wait_stats);
                    resolve_cs_queue(&mut winapi_state, cs)
                };
                park_on_lock_queue(&mut *self.engine, &queue);
                None
            }
            HostParkReason::WaitObject { handle, timeout_ms } => {
                drain();
                let target = {
                    let winapi_state = lock_wait(self.winapi, self.lock_wait_stats);
                    resolve_wait_target(&winapi_state, handle)
                };
                let result = Self::wait_with_dying(
                    target,
                    timeout_ms,
                    self.winapi,
                    self.lock_wait_stats,
                    drain,
                    on_dying,
                );
                Some(result)
            }
            HostParkReason::PthreadWait => {
                // The handler queued a park on its own wake queue: block on it
                // so an idle worker sleeps until the wake lands instead of
                // re-entering the handler every millisecond.
                park_on_queued_wake(
                    self.winapi,
                    self.lock_wait_stats,
                    self.tid,
                    WORKER_WAKE_CAP,
                    drain,
                );
                None
            }
            HostParkReason::Sleep { .. } | HostParkReason::VBlank => {
                // The handler could not sleep: it runs holding the shared
                // WinAPI state lock. Park here instead, then complete the call
                // with `Sleep`'s 0 — nothing to re-check, so no re-entry. The
                // cap (`WIE_IDLE_CAP_MS`) and the policy stay in
                // `wie_winapi::idle`, shared with the in-handler `Sleep(0)`
                // yield.
                drain();
                let winapi = self.winapi;
                let stats = self.lock_wait_stats;
                sleep_unless(sleep_of(&reason), || Self::is_process_dying(winapi, stats));
                Some(0)
            }
            HostParkReason::WaitOnAddress {
                timeout_ms,
                nt_status,
            } => {
                drain();
                let winapi = self.winapi;
                let stats = self.lock_wait_stats;
                Some(park_on_address(
                    winapi,
                    stats,
                    self.tid,
                    (timeout_ms, nt_status),
                    WORKER_WAKE_CAP,
                    || {
                        drain();
                        Self::is_process_dying(winapi, stats)
                    },
                ))
            }
            HostParkReason::WaitMultiple => {
                drain();
                let req = {
                    let mut winapi_state = lock_wait(self.winapi, self.lock_wait_stats);
                    winapi_state.scheduler().take_multi_wait(self.tid)
                };
                let result = Self::wait_multiple_with_dying(
                    req,
                    self.winapi,
                    self.lock_wait_stats,
                    drain,
                    on_dying,
                );
                Some(result)
            }
            HostParkReason::MsgWaitMultiple => {
                drain();
                let (req, inbox) = {
                    let mut winapi_state = lock_wait(self.winapi, self.lock_wait_stats);
                    (
                        winapi_state.scheduler().take_msg_wait(self.tid),
                        winapi_state.wake_hub().inbox_for(self.tid),
                    )
                };
                let result = Self::msg_wait_with_dying(
                    req,
                    self.tid,
                    inbox,
                    self.winapi,
                    self.lock_wait_stats,
                    drain,
                    on_dying,
                );
                Some(result)
            }
            HostParkReason::ConditionVariable {
                cv,
                ticket,
                timeout_ms,
            } => {
                drain();
                let queue = {
                    let mut winapi_state = lock_wait(self.winapi, self.lock_wait_stats);
                    winapi_state.scheduler().cv_queue(cv)
                };
                let winapi = self.winapi;
                let stats = self.lock_wait_stats;
                let woken = queue.wait(ticket, timeout_ms, WORKER_WAKE_CAP, || {
                    drain();
                    Self::is_process_dying(winapi, stats)
                });
                {
                    let mut winapi_state = lock_wait(self.winapi, self.lock_wait_stats);
                    winapi_state.scheduler().finish_cv_park(self.tid, woken);
                }
                if !woken && Self::is_process_dying(winapi, stats) {
                    on_dying();
                }
                None
            }
        }
    }

    /// Slice a `WaitForSingleObject` so the caller can drain spawns and observe
    /// `process_dying` — for a finite timeout too.
    ///
    /// The drain is where the session polls the threadpool (timers and
    /// wait-handle callbacks), so a park that blocks for its whole timeout with
    /// no drain would stop every armed threadpool wait in the process from
    /// firing until some other thread happened to park. Windows needs no drain
    /// here: the pool runs its callbacks on its own threads.
    fn wait_with_dying(
        target: Option<wie_winapi::port::WaitTarget>,
        timeout_ms: u32,
        winapi: &Arc<Mutex<WinApiState>>,
        stats: &LockWaitStats,
        drain: &mut dyn FnMut(),
        on_dying: &mut dyn FnMut(),
    ) -> u32 {
        let Some(target) = target else {
            return wie_winapi::port::WAIT_FAILED;
        };
        if timeout_ms == wie_winapi::port::INFINITE {
            loop {
                let wait_result = target.wait(WORKER_WAKE_CAP_MS);
                if wait_result == wie_winapi::port::WAIT_OBJECT_0 {
                    return wait_result;
                }
                drain();
                if Self::is_process_dying(winapi, stats) {
                    on_dying();
                    return wie_winapi::port::WAIT_FAILED;
                }
            }
        }
        let mut remaining = timeout_ms;
        loop {
            let slice = remaining.min(WORKER_WAKE_CAP_MS);
            let wait_result = target.wait(slice);
            if wait_result != wie_winapi::port::WAIT_TIMEOUT {
                return wait_result;
            }
            drain();
            remaining = remaining.saturating_sub(slice);
            if remaining == 0 {
                return wie_winapi::port::WAIT_TIMEOUT;
            }
            // A bounded wait can be minutes long; a process that is over does
            // not sit it out.
            if Self::is_process_dying(winapi, stats) {
                on_dying();
                return wie_winapi::port::WAIT_FAILED;
            }
        }
    }

    /// Slice a `WaitForMultipleObjects` like [`Self::wait_with_dying`].
    fn wait_multiple_with_dying(
        req: Option<wie_winapi::port::MultiWaitRequest>,
        winapi: &Arc<Mutex<WinApiState>>,
        stats: &LockWaitStats,
        drain: &mut dyn FnMut(),
        on_dying: &mut dyn FnMut(),
    ) -> u32 {
        let Some(req) = req else {
            return wie_winapi::port::WAIT_FAILED;
        };
        let targets = {
            let winapi_state = lock_wait(winapi, stats);
            winapi_state.wait_targets(&req.handles)
        };
        let Some(ts) = targets else {
            return wie_winapi::port::WAIT_FAILED;
        };
        let mut remaining = req.timeout_ms;
        loop {
            let slice = remaining.min(50);
            let wait_result = wie_winapi::port::wait_multiple(&ts, req.wait_all, slice);
            if wait_result != wie_winapi::port::WAIT_TIMEOUT {
                return wait_result;
            }
            drain();
            if remaining != wie_winapi::port::INFINITE {
                remaining = remaining.saturating_sub(slice);
                if remaining == 0 {
                    return wait_result;
                }
            }
            if Self::is_process_dying(winapi, stats) {
                on_dying();
                return wie_winapi::port::WAIT_FAILED;
            }
        }
    }

    /// Drive a parked `MsgWaitForMultipleObjects(Ex)` to its result.
    ///
    /// Re-check loop: satisfied handles, then a message available for `tid`,
    /// then the deadline — blocking between checks on the thread's wake inbox
    /// (tokens from PostMessage / SetTimer / kernel-object signals) with the
    /// slice bounded by the remaining timeout, the nearest due `SetTimer`
    /// timer for this thread, and a 50 ms liveness cap. The WinAPI lock is
    /// taken only briefly for each re-check, never across the block.
    fn msg_wait_with_dying(
        req: Option<wie_winapi::port::MsgWaitRequest>,
        tid: u32,
        inbox: wie_winapi::port::ThreadInbox,
        winapi: &Arc<Mutex<WinApiState>>,
        stats: &LockWaitStats,
        drain: &mut dyn FnMut(),
        on_dying: &mut dyn FnMut(),
    ) -> u32 {
        let Some(req) = req else {
            return wie_winapi::port::WAIT_FAILED;
        };
        let targets = {
            let winapi_state = lock_wait(winapi, stats);
            winapi_state.wait_targets(&req.handles)
        };
        // Unknown handles were rejected by the handler; an empty list is a
        // valid pure message wait.
        let Some(targets) = targets else {
            return wie_winapi::port::WAIT_FAILED;
        };
        // Register on every target's waiter registry FIRST (tokens are hints;
        // every wake re-checks). No tokens without targets: the 50 ms cap and
        // the timer deadline carry those wakes.
        for target in &targets {
            target.enter_wait(&inbox);
        }
        let deadline = (req.timeout_ms != wie_winapi::port::INFINITE).then(|| {
            std::time::Instant::now()
                .checked_add(std::time::Duration::from_millis(u64::from(req.timeout_ms)))
                .unwrap_or_else(std::time::Instant::now)
        });
        let message_ready =
            u32::try_from(u64::from(wie_winapi::port::WAIT_OBJECT_0) + req.handles.len() as u64)
                .unwrap_or(wie_winapi::port::WAIT_FAILED);
        let result = loop {
            if !targets.is_empty()
                && let Some(code) = wie_winapi::port::wait_multiple_step(&targets, req.wait_all)
            {
                break code;
            }
            let has_message = {
                let winapi_state = lock_wait(winapi, stats);
                winapi_state.thread_has_pending_message(tid)
            };
            if has_message {
                break message_ready;
            }
            if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                break wie_winapi::port::WAIT_TIMEOUT;
            }
            drain();
            if Self::is_process_dying(winapi, stats) {
                on_dying();
                break wie_winapi::port::WAIT_FAILED;
            }
            if wie_winapi::port::session_stop_pending() {
                // A profiling Ctrl+C / host stop: return so the session loop's
                // boundary check takes it instead of parking through it.
                break wie_winapi::port::WAIT_FAILED;
            }
            let timer_bound = {
                let winapi_state = lock_wait(winapi, stats);
                winapi_state
                    .next_message_timer_deadline(tid)
                    .map(|d| d.saturating_duration_since(std::time::Instant::now()))
            };
            inbox.wait_bounded(deadline, timer_bound.unwrap_or(PARK_WAKE_CAP));
        };
        for target in &targets {
            target.exit_wait(&inbox);
        }
        result
    }
}

// ── Shared finish transition ───────────────────────────────────────────

/// Mark the guest `Thread` kernel object for `tid` finished with `code`,
/// waking joiners (`GetExitCodeProcess` / `WaitForSingleObject` / pthread
/// joins). Idempotent — the worker and the teardown path may both call it.
pub(crate) fn finish_tid(winapi_state: &WinApiState, tid: u32, code: u32) {
    winapi_state.finish_thread_object(tid, code);
}

// ── Yield-on-park: hand the hardware vCPU back while blocked ───────────

/// Waits shorter than this keep their vCPU: destroy + recreate costs more
/// than the wait, and lock handoffs (critical sections) resolve in microseconds.
const RELEASE_MIN_WAIT_MS: u64 = 16;

/// What `wie snapshot` calls a park for `reason`.
pub(crate) fn waiting_for(reason: &HostParkReason) -> Activity {
    Activity::Wait(match reason {
        HostParkReason::CriticalSection { .. } => Wait::CriticalSection,
        HostParkReason::PthreadWait => Wait::Port,
        HostParkReason::WaitObject { .. } => Wait::Object,
        HostParkReason::WaitMultiple => Wait::Objects,
        HostParkReason::MsgWaitMultiple => Wait::Message,
        HostParkReason::Sleep { .. } | HostParkReason::VBlank => Wait::Sleep,
        HostParkReason::WaitOnAddress { .. } => Wait::Address,
        HostParkReason::ConditionVariable { .. } => Wait::ConditionVariable,
    })
}

/// Whether a park for `reason` is long enough to be worth giving the vCPU
/// back to a starved guest thread.
fn park_may_release(reason: &HostParkReason) -> bool {
    match *reason {
        HostParkReason::CriticalSection { .. } => false,
        HostParkReason::Sleep { milliseconds } => milliseconds >= RELEASE_MIN_WAIT_MS,
        HostParkReason::WaitObject { timeout_ms, .. }
        | HostParkReason::ConditionVariable { timeout_ms, .. }
        | HostParkReason::WaitOnAddress { timeout_ms, .. } => {
            u64::from(timeout_ms) >= RELEASE_MIN_WAIT_MS
        }
        // A frame starts when a refresh wait ends.
        HostParkReason::VBlank => false,
        HostParkReason::PthreadWait
        | HostParkReason::WaitMultiple
        | HostParkReason::MsgWaitMultiple => true,
    }
}

/// Release the engine's hardware context before or during a park when vCPUs are
/// scarce. Idempotent; every park ends with [`reclaim_after_park`].
pub(crate) fn release_before_park(engine: &mut dyn CpuEngine, reason: &HostParkReason) {
    if park_may_release(reason) {
        engine.release_hw_context_if_scarce();
    }
}

/// Outcome of [`reclaim_after_park`].
pub(crate) enum Reclaim {
    /// The thread owns a vCPU again and may resume guest code.
    Ready,
    /// `should_stop` fired while waiting for a vCPU; finish the thread.
    Stop,
}

/// Re-acquire the vCPU released by [`release_before_park`], retrying while
/// the budget is exhausted. Immediate when none was released. `should_stop` is polled between attempts so a
/// dying process never strands the thread here.
pub(crate) fn reclaim_after_park(
    engine: &mut dyn CpuEngine,
    tid: u32,
    should_stop: &mut dyn FnMut() -> bool,
) -> Result<Reclaim> {
    let mut warned = false;
    loop {
        if engine
            .reclaim_hw_context(Duration::from_millis(500))
            .map_err(|e| anyhow::anyhow!("reclaiming vCPU after park: {e:?}"))?
        {
            return Ok(Reclaim::Ready);
        }
        if should_stop() {
            return Ok(Reclaim::Stop);
        }
        if !warned {
            tracing::warn!(tid, "woken guest thread is waiting for a free vCPU");
            warned = true;
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::indexing_slicing, clippy::as_conversions)]
mod tests {
    use super::*;
    use crate::hooks::SoftApiTable;
    use crate::memory::DEFAULT_LAYOUT;
    use crate::mt_runtime::lock;
    use crate::session::GuestTid;
    use foldhash::HashMapExt;
    use std::collections::VecDeque;
    use wie_cpu::{CodeHookOutcome, InvalidMemoryAccess};
    use wie_pe::ProcessIdentity;
    use wie_winapi::port::{PtPark, WakeQueue};

    // ── Mock engine ─────────────────────────────────────────────────────

    /// Scripted `CpuEngine` for deterministic quantum state-machine tests.
    ///
    /// `run_until_stop` pops the next entry from `script`; the register reads
    /// return the stored values; the engine's GS-relative TEB last-error slot
    /// is a byte store with a recorded write log so tests can assert the
    /// publish discipline. `gs_base` tracks the engine's TEB binding
    /// (`set_gs_base` calls) so tests can assert the per-activation
    /// re-affirmation.
    struct MockEngine {
        rip: u64,
        rax: u64,
        rcx: u64,
        rdx: u64,
        r8: u64,
        r9: u64,
        rsp: u64,
        /// `(begin, instruction_budget)` of every `run_until_stop` call.
        run_calls: Vec<(u64, usize)>,
        /// Scripted outcomes, consumed in order.
        script: VecDeque<Result<RunUntilHook, CpuError>>,
        /// Byte store for guest memory.
        mem: foldhash::HashMap<u64, u8>,
        /// Every `mem_write` to the guest TEB last-error mirror.
        last_error_writes: Vec<u32>,
        /// Every `virtual_alloc(addr, size, type, protect)` call.
        virtual_alloc_calls: Vec<(u64, usize, u32, u32)>,
        /// Every `virtual_protect(addr, size, protect)` call.
        virtual_protect_calls: Vec<(u64, usize, u32)>,
        /// Base `virtual_alloc` reports (`0` = failure).
        virtual_alloc_result: u64,
        /// `virtual_protect` answer: `Ok(previous protect)` / `Err`.
        virtual_protect_result: Result<u32, i32>,
        /// Engine's current GS segment base (TEB page binding).
        gs_base: u64,
        /// Every `set_gs_base` call, in order.
        set_gs_calls: Vec<u64>,
    }

    fn mock_engine() -> MockEngine {
        MockEngine {
            rip: 0x1400_1000,
            rax: 0,
            rcx: 0,
            rdx: 0,
            r8: 0,
            r9: 0,
            rsp: 0x1000,
            run_calls: Vec::new(),
            script: VecDeque::new(),
            mem: foldhash::HashMap::new(),
            last_error_writes: Vec::new(),
            virtual_alloc_calls: Vec::new(),
            virtual_protect_calls: Vec::new(),
            virtual_alloc_result: 0x2000_0000,
            virtual_protect_result: Ok(0x04),
            gs_base: wie_cpu::GS_BASE,
            set_gs_calls: Vec::new(),
        }
    }

    /// A scripted stop on a fake-API hook at `va`.
    fn hook_run(va: u64) -> Result<RunUntilHook, CpuError> {
        Ok(RunUntilHook {
            code: CodeHookOutcome {
                hit: true,
                address: va,
                size: 1,
            },
            invalid_memory: InvalidMemoryAccess::default(),
        })
    }

    /// A scripted pure-compute slice (no hook, no fault).
    fn compute_run() -> Result<RunUntilHook, CpuError> {
        Ok(RunUntilHook {
            code: CodeHookOutcome::default(),
            invalid_memory: InvalidMemoryAccess::default(),
        })
    }

    impl CpuEngine for MockEngine {
        fn mem_map(
            &mut self,
            _address: u64,
            _size: usize,
            _perms: wie_cpu::RwxPerms,
        ) -> Result<(), CpuError> {
            Ok(())
        }
        fn mem_write(&mut self, address: u64, bytes: &[u8]) -> Result<(), CpuError> {
            for (i, b) in bytes.iter().enumerate() {
                self.mem.insert(address.wrapping_add(i as u64), *b);
            }
            // Record last-error writes at the engine's GS-relative TEB slot —
            // the same address the runtime helpers publish to.
            if address == self.gs_base + wie_cpu::guest_layout::TEB_LAST_ERROR_OFFSET
                && bytes.len() >= 4
            {
                let mut raw = [0_u8; 4];
                raw.copy_from_slice(&bytes[..4]);
                self.last_error_writes.push(u32::from_le_bytes(raw));
            }
            Ok(())
        }
        fn mem_read(&mut self, address: u64, bytes: &mut [u8]) -> Result<(), CpuError> {
            for (i, b) in bytes.iter_mut().enumerate() {
                *b = self
                    .mem
                    .get(&address.wrapping_add(i as u64))
                    .copied()
                    .unwrap_or(0);
            }
            Ok(())
        }
        fn install_runtime_hooks(
            &mut self,
            _hook_begin: u64,
            _hook_end: u64,
            _stop_bitmap: std::sync::Arc<[u8]>,
        ) -> Result<(), CpuError> {
            Ok(())
        }
        fn run_until_stop(
            &mut self,
            begin: u64,
            _until: u64,
            _timeout: u64,
            count: usize,
            _hook_begin: u64,
            _hook_end: u64,
        ) -> Result<RunUntilHook, CpuError> {
            self.run_calls.push((begin, count));
            match self.script.pop_front() {
                Some(outcome) => outcome,
                None => Err(CpuError::Message("mock script exhausted".into())),
            }
        }
        fn return_from_win64_api(&mut self, rax: u64) -> Result<u64, CpuError> {
            self.rax = rax;
            Ok(0x1400_1001)
        }
        fn read_rip(&mut self) -> Result<u64, CpuError> {
            Ok(self.rip)
        }
        fn write_rip(&mut self, value: u64) -> Result<(), CpuError> {
            self.rip = value;
            Ok(())
        }
        fn read_rsp(&mut self) -> Result<u64, CpuError> {
            Ok(self.rsp)
        }
        fn write_rsp(&mut self, value: u64) -> Result<(), CpuError> {
            self.rsp = value;
            Ok(())
        }
        fn read_rax(&mut self) -> Result<u64, CpuError> {
            Ok(self.rax)
        }
        fn write_rax(&mut self, value: u64) -> Result<(), CpuError> {
            self.rax = value;
            Ok(())
        }
        fn read_rcx(&mut self) -> Result<u64, CpuError> {
            Ok(self.rcx)
        }
        fn write_rcx(&mut self, value: u64) -> Result<(), CpuError> {
            self.rcx = value;
            Ok(())
        }
        fn read_rdx(&mut self) -> Result<u64, CpuError> {
            Ok(self.rdx)
        }
        fn write_rdx(&mut self, value: u64) -> Result<(), CpuError> {
            self.rdx = value;
            Ok(())
        }
        fn read_r8(&mut self) -> Result<u64, CpuError> {
            Ok(self.r8)
        }
        fn write_r8(&mut self, value: u64) -> Result<(), CpuError> {
            self.r8 = value;
            Ok(())
        }
        fn read_r9(&mut self) -> Result<u64, CpuError> {
            Ok(self.r9)
        }
        fn write_r9(&mut self, value: u64) -> Result<(), CpuError> {
            self.r9 = value;
            Ok(())
        }
        fn virtual_alloc(
            &mut self,
            addr: u64,
            size: usize,
            alloc_type: u32,
            protect: u32,
        ) -> Result<u64, CpuError> {
            self.virtual_alloc_calls
                .push((addr, size, alloc_type, protect));
            Ok(self.virtual_alloc_result)
        }
        fn virtual_protect(
            &mut self,
            addr: u64,
            size: usize,
            new_protect: u32,
        ) -> Result<u32, CpuError> {
            self.virtual_protect_calls.push((addr, size, new_protect));
            match self.virtual_protect_result {
                Ok(previous) => Ok(previous),
                Err(code) => Err(CpuError::Win32(
                    u32::try_from(code).unwrap_or(87),
                    "mock VirtualProtect failure",
                )),
            }
        }
        fn read_rbx(&mut self) -> Result<u64, CpuError> {
            Ok(0)
        }
        fn read_r12(&mut self) -> Result<u64, CpuError> {
            Ok(0)
        }
        fn set_gs_base(&mut self, base: u64) {
            self.gs_base = base;
            self.set_gs_calls.push(base);
        }
        fn gs_base(&self) -> u64 {
            self.gs_base
        }
    }

    // ── Test fixtures ───────────────────────────────────────────────────

    /// A config + shared WinAPI state for the primary thread of a fake guest.
    fn test_env() -> (
        ProcessConfig,
        Arc<Mutex<WinApiState>>,
        Arc<Mutex<wie_winapi::port::GuestHeap>>,
        crate::mt_runtime::LockWaitStats,
    ) {
        let process = ProcessIdentity {
            module_file_name: "quantum-test.exe".to_owned(),
            module_path: r"C:\quantum-test.exe".to_owned(),
            current_directory: r"C:\".to_owned(),
            command_line: "quantum-test.exe".to_owned(),
        };
        let winapi_state = crate::memory::default_winapi_state(
            &DEFAULT_LAYOUT,
            Arc::default(),
            &process,
            wie_cpu::guest_layout::ROOT_GUEST_PROCESS_ID,
            0,
        )
        .expect("winapi state");
        let heap = winapi_state.heap_arc();
        let config = ProcessConfig {
            soft_apis: SoftApiTable::default(),
            environment: crate::memory::default_winapi_environment(
                &DEFAULT_LAYOUT,
                0x1400_0000,
                0,
                0,
                0,
                0,
                0,
            ),
            layout: DEFAULT_LAYOUT,
            stop_bitmap: Arc::<[u8]>::from(Vec::<u8>::new()),
            stop_signal: winapi_state.stop_signal(),
            primary_tid: GuestTid(wie_winapi::port::PRIMARY_THREAD_ID),
            process_id: wie_cpu::guest_layout::ROOT_GUEST_PROCESS_ID,
            static_dll_mains: Vec::new(),
        };
        (
            config,
            Arc::new(Mutex::new(winapi_state)),
            heap,
            crate::mt_runtime::LockWaitStats::new(),
        )
    }

    fn core_for<'a>(
        engine: &'a mut MockEngine,
        config: &'a ProcessConfig,
        winapi: &'a Arc<Mutex<WinApiState>>,
        heap: &'a Arc<Mutex<wie_winapi::port::GuestHeap>>,
        stats: &'a crate::mt_runtime::LockWaitStats,
    ) -> QuantumCore<'a> {
        let link = Box::leak(Box::default());
        let tid = config.primary_tid.0;
        QuantumCore::new(engine, config, winapi, heap, tid, stats, link).expect("core")
    }

    /// Hooks that use the default (worker) behavior everywhere — for tests of
    /// the shared SEH / resolve / dispatch mechanics.
    struct DefaultHooks;

    impl QuantumHooks for DefaultHooks {}

    /// Recording hooks with scripted responses for the primary-side branches.
    #[derive(Default)]
    struct TestHooks {
        /// `zero_rip_begin` response (`None` = worker exit).
        zero_rip: Option<u64>,
        /// `prepare_quantum` response (the per-quantum API index).
        api_index: usize,
        /// `dispatch` response.
        dispatch_step: Option<Step>,
        /// `claim_hook_locked` response.
        claim_step: Option<Step>,
        /// `on_run_fault` response.
        run_fault_step: Option<Step>,
        /// Records: (library, name, api_index) of each dispatch call.
        dispatch_calls: Vec<(String, String, usize)>,
        /// Number of `on_callback_return` calls.
        callback_calls: usize,
        /// Claimed hook addresses.
        claim_calls: Vec<u64>,
        /// Number of `on_seh_continue` observations.
        seh_continues: usize,
        /// Number of `prepare_first_quantum` calls.
        prepare_first_calls: usize,
    }

    impl QuantumHooks for TestHooks {
        fn prepare_quantum(&mut self, _core: &mut QuantumCore<'_>) -> Result<usize> {
            Ok(self.api_index)
        }
        fn prepare_first_quantum(&mut self, _core: &mut QuantumCore<'_>) -> Result<()> {
            self.prepare_first_calls = self.prepare_first_calls.saturating_add(1);
            Ok(())
        }
        fn zero_rip_begin(&mut self, _core: &mut QuantumCore<'_>) -> Result<Option<u64>> {
            Ok(self.zero_rip)
        }
        fn on_run_fault(
            &mut self,
            _core: &mut QuantumCore<'_>,
            _run: &RunUntilHook,
            _error: Option<&CpuError>,
        ) -> Result<Option<Step>> {
            Ok(self.run_fault_step.clone())
        }
        fn claim_hook_locked(
            &mut self,
            _core: &mut QuantumCore<'_>,
            _st: &mut WinApiState,
            address: u64,
        ) -> Result<Option<Step>> {
            self.claim_calls.push(address);
            Ok(self.claim_step.clone())
        }
        fn on_callback_return(
            &mut self,
            _core: &mut QuantumCore<'_>,
            _guard: OrderedState<'_>,
            _address: u64,
            _api_index: usize,
        ) -> Result<Step> {
            self.callback_calls = self.callback_calls.saturating_add(1);
            Ok(Step::Next)
        }
        fn on_seh_continue(
            &mut self,
            _core: &mut QuantumCore<'_>,
            _api_index: usize,
            _address: u64,
            _return_value: u64,
            _return_address: u64,
        ) {
            self.seh_continues = self.seh_continues.saturating_add(1);
        }
        fn dispatch(
            &mut self,
            _core: &mut QuantumCore<'_>,
            _guard: OrderedState<'_>,
            resolved: &ResolvedFakeApi,
            _hook_address: u64,
            api_index: usize,
        ) -> Result<Step> {
            self.dispatch_calls.push((
                resolved.library.to_string(),
                resolved.name.to_string(),
                api_index,
            ));
            Ok(self.dispatch_step.clone().unwrap_or(Step::Next))
        }
    }

    // ── State-machine tests ─────────────────────────────────────────────

    /// One quantum with a resolved soft-API stop: the thread is activated,
    /// its per-thread last-error is published into the engine's GS-relative
    /// TEB slot before the run, and the dispatch hook receives the resolved
    /// metadata.
    #[test]
    fn step_activates_and_publishes_last_error_before_dispatch() {
        let (mut config, winapi, heap, stats) = test_env();
        let (soft_va, _) = config
            .soft_apis
            .intern("KERNEL32.dll", "QuantSink", 0)
            .expect("intern");
        let mut engine = mock_engine();
        engine.script.push_back(hook_run(soft_va));
        let primary = config.primary_tid.0;
        {
            let mut winapi_state = lock(&winapi);
            winapi_state.set_active_last_error(0x2A);
        }
        let mut core = core_for(&mut engine, &config, &winapi, &heap, &stats);
        let mut hooks = TestHooks::default();
        let step = core.step(&mut hooks).expect("step");

        assert!(matches!(step, Step::Next));
        assert_eq!(engine.run_calls.len(), 1);
        assert_eq!(
            engine.run_calls[0].0, 0x1400_1000,
            "runs from the stored RIP"
        );
        let winapi_state = lock(&winapi);
        assert_eq!(winapi_state.active_tid(), primary, "primary stays active");
        drop(winapi_state);
        assert_eq!(
            engine.last_error_writes.last(),
            Some(&0x2A),
            "the active thread's last-error reached the engine's GS-relative TEB slot"
        );
        assert_eq!(hooks.dispatch_calls.len(), 1);
        assert_eq!(hooks.dispatch_calls[0].1, "QuantSink");
    }

    /// While the guest code runs, it sets its own last error through the
    /// in-guest stub and a peer thread becomes the active one, with a
    /// `process.last_error` that is not that peer's either.
    struct PeerTakesOver(u32);

    impl QuantumHooks for PeerTakesOver {
        fn on_run_fault(
            &mut self,
            core: &mut QuantumCore<'_>,
            _run: &RunUntilHook,
            _error: Option<&CpuError>,
        ) -> Result<Option<Step>> {
            core.with_locked(|engine, state| {
                let slot = engine.gs_base() + wie_cpu::guest_layout::TEB_LAST_ERROR_OFFSET;
                engine.mem_write(slot, &5_u32.to_le_bytes())?;
                state.activate_thread(self.0);
                state.set_active_last_error(997);
                state.process.last_error = 0;
                Ok(None)
            })
        }
    }

    /// A heap call takes no lock and is not the active thread, so it may touch
    /// neither the active peer's last error nor lose its own.
    #[test]
    fn heap_fast_path_leaves_every_last_error_alone() {
        const PEER: u32 = 0x999;
        let (config, winapi, heap, stats) = test_env();
        let mut engine = mock_engine();
        // `HeapAlloc(NULL, ..)` answers NULL without needing a guest heap.
        let heap_alloc = wie_winapi::port::encode_export(WinApiId::Kernel32Heapalloc);
        engine.script.push_back(hook_run(heap_alloc));
        engine.script.push_back(compute_run());
        let mut core = core_for(&mut engine, &config, &winapi, &heap, &stats);

        assert!(matches!(
            core.step(&mut PeerTakesOver(PEER)).expect("heap step"),
            Step::Next
        ));
        {
            let state = lock(&winapi);
            assert_eq!(state.active_tid(), PEER);
            assert_eq!(state.active_last_error(), 997, "the peer keeps its error");
        }

        drop(core.step(&mut DefaultHooks).expect("next quantum"));
        let slot = core.engine.gs_base() + wie_cpu::guest_layout::TEB_LAST_ERROR_OFFSET;
        let mut raw = [0_u8; 4];
        core.engine.mem_read(slot, &mut raw).expect("TEB read");
        assert_eq!(u32::from_le_bytes(raw), 5, "the caller keeps its own");
    }

    /// RIP 0 before entry: the hook's entry VA becomes the run begin.
    #[test]
    fn zero_rip_begin_resumes_from_entry_va() {
        let (mut config, winapi, heap, stats) = test_env();
        let (soft_va, _) = config
            .soft_apis
            .intern("KERNEL32.dll", "QuantSink", 0)
            .expect("intern");
        let mut engine = mock_engine();
        engine.rip = 0;
        engine.script.push_back(hook_run(soft_va));
        let mut core = core_for(&mut engine, &config, &winapi, &heap, &stats);
        let mut hooks = TestHooks {
            zero_rip: Some(0x1400_1000),
            ..TestHooks::default()
        };

        let step = core.step(&mut hooks).expect("step");
        assert!(matches!(step, Step::Next));
        assert_eq!(engine.run_calls[0].0, 0x1400_1000);
    }

    /// RIP 0 with no entry VA (worker): the thread exits with the low u32 of
    /// RAX and never runs a guest quantum.
    #[test]
    fn zero_rip_without_entry_exits_with_rax() {
        let (config, winapi, heap, stats) = test_env();
        let mut engine = mock_engine();
        engine.rip = 0;
        engine.rax = 0x2A;
        let mut core = core_for(&mut engine, &config, &winapi, &heap, &stats);
        let mut hooks = TestHooks::default();

        let step = core.step(&mut hooks).expect("step");
        assert!(matches!(step, Step::ExitThread(0x2A)));
        assert!(
            engine.run_calls.is_empty(),
            "no guest run for an exited thread"
        );
    }

    /// A pure-compute slice (no hook, no fault) yields the worker's
    /// `PureCompute` step and never reaches resolution.
    #[test]
    fn pure_compute_slice_returns_pure_compute() {
        let (config, winapi, heap, stats) = test_env();
        let mut engine = mock_engine();
        engine.script.push_back(compute_run());
        let mut core = core_for(&mut engine, &config, &winapi, &heap, &stats);
        let mut hooks = TestHooks::default();

        let step = core.step(&mut hooks).expect("step");
        assert!(matches!(step, Step::PureCompute));
        assert!(hooks.dispatch_calls.is_empty());
    }

    /// A hook whose `on_activated` re-affirms the engine's GS base — the
    /// exact semantics of the runtime's worker hooks (`mt_runtime.rs`), used
    /// here to pin the per-activation re-affirmation contract.
    struct TebReaffirmHooks {
        /// The TEB page VA this thread's engine must be bound to.
        teb_va: u64,
        /// Number of `on_activated` calls (one per quantum).
        activations: usize,
    }

    impl QuantumHooks for TebReaffirmHooks {
        fn on_activated(
            &mut self,
            core: &mut QuantumCore<'_>,
            _st: &mut WinApiState,
        ) -> Result<Option<Step>> {
            self.activations = self.activations.saturating_add(1);
            core.engine().set_gs_base(self.teb_va);
            Ok(None)
        }
    }

    /// Every quantum re-affirms the engine's GS base at activation: a worker's
    /// engine stays bound to ITS TEB page, never drifting to the fixed
    /// primary `GS_BASE`.
    #[test]
    fn activation_reaffirms_engine_gs_base_each_quantum() {
        let (config, winapi, heap, stats) = test_env();
        let worker_teb_va = 0x0000_7000_0040_C000_u64;
        let mut engine = mock_engine();
        // Two pure-compute quanta: both activate (and re-affirm) without any
        // host dispatch, keeping the test focused on the binding.
        engine.script.push_back(compute_run());
        engine.script.push_back(compute_run());
        assert_eq!(
            engine.gs_base,
            wie_cpu::GS_BASE,
            "engine starts at the fixed GS_BASE"
        );
        let mut hooks = TebReaffirmHooks {
            teb_va: worker_teb_va,
            activations: 0,
        };
        {
            let mut core = core_for(&mut engine, &config, &winapi, &heap, &stats);
            assert!(matches!(
                core.step(&mut hooks).expect("first step"),
                Step::PureCompute
            ));
            assert!(matches!(
                core.step(&mut hooks).expect("second step"),
                Step::PureCompute
            ));
        }

        assert_eq!(hooks.activations, 2, "activation runs once per quantum");
        assert_eq!(
            engine.gs_base, worker_teb_va,
            "the engine stays bound to the worker's TEB page"
        );
        assert_eq!(
            engine.set_gs_calls,
            vec![worker_teb_va, worker_teb_va],
            "the binding is re-affirmed on every activation"
        );
    }

    /// The primary thread's engine is never rebound: with the default (no-op)
    /// activation hook it keeps the fixed `GS_BASE`.
    #[test]
    fn primary_engine_keeps_gs_base_through_quanta() {
        let (config, winapi, heap, stats) = test_env();
        let mut engine = mock_engine();
        engine.script.push_back(compute_run());
        let mut core = core_for(&mut engine, &config, &winapi, &heap, &stats);
        let mut hooks = DefaultHooks;

        assert!(matches!(
            core.step(&mut hooks).expect("step"),
            Step::PureCompute
        ));
        assert_eq!(
            engine.gs_base,
            wie_cpu::GS_BASE,
            "primary never leaves the fixed GS_BASE"
        );
        assert!(
            engine.set_gs_calls.is_empty(),
            "the default hooks never call set_gs_base"
        );
    }

    /// `on_run_fault` claims an invalid-memory stop before the shared SEH
    /// handling runs (worker semantics: hard thread exit, no guest SEH).
    #[test]
    fn run_fault_hook_claims_invalid_memory_as_thread_exit() {
        let (config, winapi, heap, stats) = test_env();
        let mut engine = mock_engine();
        engine.script.push_back(Ok(RunUntilHook {
            code: CodeHookOutcome::default(),
            invalid_memory: InvalidMemoryAccess {
                hit: true,
                exception_code: wie_cpu::exception_code::ACCESS_VIOLATION,
                address: 0x5678,
                ..Default::default()
            },
        }));
        let mut core = core_for(&mut engine, &config, &winapi, &heap, &stats);
        let mut hooks = TestHooks {
            run_fault_step: Some(Step::ExitThread(1)),
            ..TestHooks::default()
        };

        let step = core.step(&mut hooks).expect("step");
        assert!(matches!(step, Step::ExitThread(1)));
    }

    /// The SEH continuation trampoline runs the shared mechanics; with no
    /// pending SEH state it stops the session and never journals.
    #[test]
    fn seh_continue_trampoline_without_pending_stops() {
        let (config, winapi, heap, stats) = test_env();
        let mut engine = mock_engine();
        engine
            .script
            .push_back(hook_run(wie_winapi::port::seh_continue_trampoline_va()));
        let mut core = core_for(&mut engine, &config, &winapi, &heap, &stats);
        let mut hooks = TestHooks::default();

        let step = core.step(&mut hooks).expect("step");
        assert!(matches!(
            step,
            Step::Stop(EntryTraceTermination::RuntimeStop(_))
        ));
        assert_eq!(hooks.seh_continues, 0, "no journal observation on failure");
        assert!(hooks.dispatch_calls.is_empty());
    }

    /// The guest-callback return trampoline is delegated to the hooks with the
    /// lock guard (the primary drops it while completing the callback frame).
    #[test]
    fn callback_trampoline_delegates_to_hooks() {
        let (config, winapi, heap, stats) = test_env();
        let mut engine = mock_engine();
        engine
            .script
            .push_back(hook_run(DEFAULT_LAYOUT.callback_return_trampoline_va));
        let mut core = core_for(&mut engine, &config, &winapi, &heap, &stats);
        let mut hooks = TestHooks::default();

        let step = core.step(&mut hooks).expect("step");
        assert!(matches!(step, Step::Next));
        assert_eq!(hooks.callback_calls, 1, "trampoline reached the hooks");
        assert!(
            hooks.dispatch_calls.is_empty(),
            "callback completion never dispatches a fake API"
        );
    }

    /// A hook stop outside the fake-API range is an unresolved fake API: the
    /// session stops with a diagnostic instead of dispatching.
    #[test]
    fn unresolved_fake_api_stops_session() {
        let (config, winapi, heap, stats) = test_env();
        let mut engine = mock_engine();
        engine.script.push_back(hook_run(0x1234));
        let mut core = core_for(&mut engine, &config, &winapi, &heap, &stats);
        let mut hooks = TestHooks::default();

        let step = core.step(&mut hooks).expect("step");
        assert!(matches!(
            step,
            Step::Stop(EntryTraceTermination::RuntimeStop(_))
        ));
        assert!(hooks.dispatch_calls.is_empty());
    }

    /// The default (worker) dispatch policy handles ExitProcess: it marks the
    /// process dying, flushes console state, and exits the thread with RCX.
    #[test]
    fn default_dispatch_handles_exit_process() {
        let (mut config, winapi, heap, stats) = test_env();
        let (exit_va, _) = config
            .soft_apis
            .intern("KERNEL32.dll", "ExitProcess", 0)
            .expect("intern");
        let mut engine = mock_engine();
        engine.rcx = 42;
        engine.script.push_back(hook_run(exit_va));
        let mut core = core_for(&mut engine, &config, &winapi, &heap, &stats);
        let mut hooks = DefaultHooks;

        let step = core.step(&mut hooks).expect("step");
        assert!(matches!(step, Step::ExitThread(42)));
        let winapi_state = lock(&winapi);
        assert!(winapi_state.is_process_dying());
    }

    /// A worker that calls `TerminateProcess(GetCurrentProcess(), code)` ends
    /// the PROCESS with that code and never returns to the guest.
    ///
    /// The guest's own backstop is what makes "returns" wrong: Chromium's
    /// `Process::TerminateCurrentProcessImmediately` ends the call with an
    /// `int3`, so a returning handler produced `[FAULT] exc=0x80000003` and a
    /// child that read as crashed instead of exiting with its code.
    #[test]
    fn default_dispatch_ends_the_process_on_terminate_process_of_itself() {
        let (mut config, winapi, heap, stats) = test_env();
        let (terminate_va, _) = config
            .soft_apis
            .intern("KERNEL32.dll", "TerminateProcess", 0)
            .expect("intern");
        let mut engine = mock_engine();
        engine.rcx = u64::MAX; // GetCurrentProcess()
        engine.rdx = 7;
        engine.script.push_back(hook_run(terminate_va));
        let mut core = core_for(&mut engine, &config, &winapi, &heap, &stats);
        let mut hooks = DefaultHooks;

        let step = core.step(&mut hooks).expect("step");
        assert!(
            matches!(step, Step::ExitThread(7)),
            "the calling thread leaves with the code, got {step:?}"
        );
        let winapi_state = lock(&winapi);
        assert!(winapi_state.is_process_dying(), "peers must stop too");
        assert_eq!(
            winapi_state.worker_exit_code(),
            Some(7),
            "the primary reports the code the guest asked for"
        );
    }

    /// A worker that raises an unhandled exception ends the PROCESS: the
    /// policy records the code the primary must report, marks the process
    /// dying so its peers stop, and leaves the thread — it does not resume the
    /// frame after the `RaiseException`, which on Chromium's out-of-memory path
    /// re-raises forever.
    #[test]
    fn default_dispatch_ends_the_process_on_an_unhandled_exception() {
        let (mut config, winapi, heap, stats) = test_env();
        let (raise_va, _) = config
            .soft_apis
            .intern("KERNEL32.dll", "RaiseException", 0)
            .expect("intern");
        let mut engine = mock_engine();
        engine.rcx = 0xE000_0008;
        engine.rdx = 1; // EXCEPTION_NONCONTINUABLE
        engine.script.push_back(hook_run(raise_va));
        let mut core = core_for(&mut engine, &config, &winapi, &heap, &stats);
        let mut hooks = DefaultHooks;

        let step = core.step(&mut hooks).expect("step");
        assert!(
            matches!(step, Step::ExitThread(0xE000_0008)),
            "the raising thread exits with the exception code, got {step:?}"
        );
        let winapi_state = lock(&winapi);
        assert!(winapi_state.is_process_dying(), "peers must stop too");
        assert_eq!(
            winapi_state.worker_exit_code(),
            Some(0xE000_0008),
            "the primary reports the code the raise named"
        );
    }

    /// `claim_hook_locked` runs before the callback trampoline / SEH / resolve
    /// path and can claim the hook (primary: the static DllMain return).
    #[test]
    fn claim_hook_locked_claims_the_stop() {
        let (config, winapi, heap, stats) = test_env();
        let mut engine = mock_engine();
        engine.script.push_back(hook_run(0x9999));
        let mut core = core_for(&mut engine, &config, &winapi, &heap, &stats);
        let mut hooks = TestHooks {
            claim_step: Some(Step::Next),
            ..TestHooks::default()
        };

        let step = core.step(&mut hooks).expect("step");
        assert!(matches!(step, Step::Next));
        assert_eq!(hooks.claim_calls, vec![0x9999]);
        assert!(
            hooks.dispatch_calls.is_empty(),
            "claimed hooks skip dispatch"
        );
    }

    /// `prepare_first_quantum` runs once before the loop, and the per-quantum
    /// API index flows from `prepare_quantum` into `dispatch`.
    #[test]
    fn api_index_flows_from_prepare_into_dispatch() {
        let (mut config, winapi, heap, stats) = test_env();
        let (soft_va, _) = config
            .soft_apis
            .intern("KERNEL32.dll", "QuantSink", 0)
            .expect("intern");
        let mut engine = mock_engine();
        engine.script.push_back(hook_run(soft_va));
        let mut core = core_for(&mut engine, &config, &winapi, &heap, &stats);
        let mut hooks = TestHooks {
            api_index: 7,
            ..TestHooks::default()
        };

        hooks
            .prepare_first_quantum(&mut core)
            .expect("prepare first");
        let step = core.step(&mut hooks).expect("step");
        assert!(matches!(step, Step::Next));
        assert_eq!(hooks.prepare_first_calls, 1);
        assert_eq!(hooks.dispatch_calls[0].2, 7, "api index reaches dispatch");
    }

    /// A deterministic multi-quantum stop sequence: pure compute, a resolved
    /// dispatch, then ExitProcess — the state machine transitions through
    /// each step with the same core and hooks.
    #[test]
    fn deterministic_stop_sequence_across_quanta() {
        let (mut config, winapi, heap, stats) = test_env();
        let (soft_va, _) = config
            .soft_apis
            .intern("KERNEL32.dll", "QuantSink", 0)
            .expect("intern");
        let (exit_va, _) = config
            .soft_apis
            .intern("KERNEL32.dll", "ExitProcess", 0)
            .expect("intern");
        let mut engine = mock_engine();
        engine.rcx = 7;
        engine.script.push_back(compute_run());
        engine.script.push_back(hook_run(soft_va));
        engine.script.push_back(hook_run(exit_va));
        let mut core = core_for(&mut engine, &config, &winapi, &heap, &stats);
        let mut hooks = TestHooks::default();

        let s1 = core.step(&mut hooks).expect("quantum 1");
        assert!(matches!(s1, Step::PureCompute));
        let s2 = core.step(&mut hooks).expect("quantum 2");
        assert!(matches!(s2, Step::Next));
        // The third quantum runs under the default (worker) dispatch policy so
        // the ExitProcess stop produces the real thread-exit transition.
        let mut defaults = DefaultHooks;
        let s3 = core.step(&mut defaults).expect("quantum 3");
        assert!(matches!(s3, Step::ExitThread(7)));
        assert_eq!(hooks.dispatch_calls.len(), 1);
        assert_eq!(hooks.dispatch_calls[0].0, "KERNEL32.dll");
    }

    /// The guest-side wait instrumentation: `with_locked` blocks on a
    /// peer-held `shared_winapi` and the wait lands in the guest-side stats
    /// (total + max) while profiling is enabled.
    #[test]
    fn with_locked_times_guest_wait_when_enabled() {
        let (config, winapi, heap, stats) = test_env();
        stats.set_enabled(true);
        let mut engine = mock_engine();
        let state_arc = Arc::clone(&winapi);
        let (tx, rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _guard = lock(&state_arc);
            let _ = tx.send(());
            std::thread::sleep(std::time::Duration::from_millis(10));
        });
        let _ = rx.recv();
        {
            let mut core = core_for(&mut engine, &config, &winapi, &heap, &stats);
            core.with_locked(|_engine, _st| {});
        }
        drop(holder.join());
        let snap = stats.snapshot();
        assert!(
            snap.guest_total_ns >= 5_000_000,
            "the 10 ms held lock must be observed on the guest side (got {} ns)",
            snap.guest_total_ns
        );
        assert!(
            snap.guest_max_ns >= 5_000_000,
            "the guest max must capture the same wait (got {} ns)",
            snap.guest_max_ns
        );
        assert_eq!(snap.presenter_total_ns, 0);
        assert_eq!(snap.presenter_max_ns, 0);
    }

    /// A `Sleep` park blocks with NO WinAPI lock held, and completes the parked
    /// call with `Sleep`'s 0 instead of re-entering it.
    ///
    /// This is the property the handler cannot provide: `Sleep` runs inside
    /// `run_handler`, i.e. under the shared state mutex, so a real sleep there
    /// stalls the presenter and every input handler for its whole duration. The
    /// probe thread isolates that: it takes the SAME mutex once the park is
    /// under way, and a held lock would make it wait out the rest of the sleep.
    #[test]
    fn sleep_park_holds_no_winapi_lock_and_completes_with_zero() {
        const SLEEP_MS: u64 = 500;
        const PROBE_DELAY: std::time::Duration = std::time::Duration::from_millis(100);
        const PROBE_BOUND: std::time::Duration = std::time::Duration::from_millis(300);

        let (config, winapi, heap, stats) = test_env();
        let mut engine = mock_engine();
        let probe_state = Arc::clone(&winapi);
        let probe = std::thread::spawn(move || {
            std::thread::sleep(PROBE_DELAY);
            let t0 = Instant::now();
            let guard = lock(&probe_state);
            let waited = t0.elapsed();
            drop(guard);
            waited
        });

        let t0 = Instant::now();
        let mut core = core_for(&mut engine, &config, &winapi, &heap, &stats);
        let result = core.park(
            HostParkReason::Sleep {
                milliseconds: SLEEP_MS,
            },
            &mut || {},
            &mut || {},
        );
        let slept = t0.elapsed();

        assert_eq!(
            result,
            Some(0),
            "Sleep completes the parked call with its own zero"
        );
        assert!(
            slept >= std::time::Duration::from_millis(SLEEP_MS),
            "the park honours the requested sleep, took {slept:?}"
        );
        let waited = probe.join().expect("probe thread");
        assert!(
            waited < PROBE_BOUND,
            "a Sleep park must hold no WinAPI lock: the probe waited {waited:?} \
             for a {SLEEP_MS} ms sleep"
        );
    }

    // ── Event-driven `PthreadWait` park ─────────────────────────────────

    /// A `PthreadWait` park sleeps on the queue the handler queued, ends on the
    /// wake rather than on its slice, and holds no WinAPI lock meanwhile.
    ///
    /// The three properties are one: a blocking API (`GetQueuedCompletion
    /// Status(INFINITE)`, a contended `LockFileEx`, a pthread mutex) is woken by
    /// a peer that needs the same mutex to publish the wake.
    #[test]
    fn pthread_wait_park_ends_on_the_queued_wake_and_holds_no_winapi_lock() {
        const SLICE: Duration = Duration::from_millis(2_000);
        const WAKE_DELAY: Duration = Duration::from_millis(400);
        const PROBE_DELAY: Duration = Duration::from_millis(100);
        const PROBE_BOUND: Duration = Duration::from_millis(200);

        let (config, winapi, heap, stats) = test_env();
        let queue = WakeQueue::new();
        let tid = config.primary_tid.0;
        {
            let mut state = lock(&winapi);
            state.pthread().parks.insert(
                tid,
                PtPark {
                    queue: Arc::clone(&queue),
                    observed: queue.observe(),
                    slice: SLICE,
                },
            );
        }

        let waker = std::thread::spawn(move || {
            std::thread::sleep(WAKE_DELAY);
            queue.wake();
        });
        let probe_state = Arc::clone(&winapi);
        let probe = std::thread::spawn(move || {
            std::thread::sleep(PROBE_DELAY);
            let t0 = Instant::now();
            drop(lock(&probe_state));
            t0.elapsed()
        });

        let mut engine = mock_engine();
        let t0 = Instant::now();
        {
            let mut core = core_for(&mut engine, &config, &winapi, &heap, &stats);
            assert_eq!(
                core.park(HostParkReason::PthreadWait, &mut || {}, &mut || {}),
                None,
                "a retry park completes nothing — the handler re-checks"
            );
        }
        let waited = t0.elapsed();
        waker.join().expect("waker thread");
        let probe_wait = probe.join().expect("probe thread");

        assert!(
            waited >= WAKE_DELAY,
            "the park must block until the wake arrives, returned after {waited:?}"
        );
        assert!(
            waited < SLICE / 2,
            "the wake must end the park, not its {SLICE:?} slice: {waited:?}"
        );
        assert!(
            probe_wait < PROBE_BOUND,
            "a PthreadWait park must hold no WinAPI lock: the probe waited \
             {probe_wait:?} for a park that lasted {waited:?}"
        );
    }

    /// The re-entry rate an idle worker parked in a blocking call sees: once
    /// per handler slice (the handler's own liveness bound), not once per
    /// millisecond as the old `sleep(1ms)` retry did.
    ///
    /// Measured the way the runtime measures it — queue the park, block, count
    /// the re-entry — with the 50 ms slice `GetQueuedCompletionStatus` uses.
    #[test]
    fn an_idle_pthread_wait_park_re_enters_per_slice_not_per_millisecond() {
        const WINDOW: Duration = Duration::from_millis(200);
        const SLICE: Duration = Duration::from_millis(50);
        const MAX_RE_ENTRIES: usize = 12;

        let (config, winapi, heap, stats) = test_env();
        let queue = WakeQueue::new();
        let tid = config.primary_tid.0;
        let mut engine = mock_engine();
        let mut core = core_for(&mut engine, &config, &winapi, &heap, &stats);

        let started = Instant::now();
        let mut re_entries: usize = 0;
        while started.elapsed() < WINDOW {
            // What the handler does when the port hands it nothing.
            {
                let mut state = lock(&winapi);
                state.pthread().parks.insert(
                    tid,
                    PtPark {
                        queue: Arc::clone(&queue),
                        observed: queue.observe(),
                        slice: SLICE,
                    },
                );
            }
            assert_eq!(
                core.park(HostParkReason::PthreadWait, &mut || {}, &mut || {}),
                None
            );
            re_entries = re_entries.saturating_add(1);
        }

        assert!(
            re_entries >= 2,
            "the park must return for the handler to re-check its deadline"
        );
        assert!(
            re_entries <= MAX_RE_ENTRIES,
            "an idle parked worker re-entered {re_entries} times in {WINDOW:?}; \
             a per-millisecond retry reads ~{}",
            WINDOW.as_millis()
        );
    }

    // ── Lock-free VA fast path ──────────────────────────────────────────

    /// `VirtualAlloc` (a string-dispatched soft entry) is handled with only the
    /// engine: the args reach `virtual_alloc` unchanged, RAX carries the base,
    /// and the stop never reaches `dispatch` — i.e. it never took the WinAPI
    /// lock.
    #[test]
    fn virtual_alloc_stop_takes_the_engine_only_fast_path() {
        let (mut config, winapi, heap, stats) = test_env();
        let (soft_va, _) = config
            .soft_apis
            .intern("KERNEL32.dll", "VirtualAlloc", 0)
            .expect("intern");
        let mut engine = mock_engine();
        engine.rcx = 0x1000_0000;
        engine.rdx = 0x2000;
        engine.r8 = 0x3000; // MEM_COMMIT | MEM_RESERVE
        engine.r9 = 0x04; // PAGE_READWRITE
        engine.script.push_back(hook_run(soft_va));
        let mut hooks = TestHooks::default();
        let step = {
            let mut core = core_for(&mut engine, &config, &winapi, &heap, &stats);
            core.step(&mut hooks).expect("step")
        };

        assert!(matches!(step, Step::Next));
        assert_eq!(
            engine.virtual_alloc_calls,
            vec![(0x1000_0000, 0x2000, 0x3000, 0x04)],
            "the handler's argument decode (RCX/RDX/R8/R9) is reproduced exactly"
        );
        assert_eq!(
            engine.rax, 0x2000_0000,
            "the base is the Win64 return value"
        );
        assert!(
            hooks.dispatch_calls.is_empty(),
            "the fast path must not dispatch under the WinAPI lock"
        );
        assert_eq!(
            engine.last_error_writes.last(),
            Some(&0),
            "a successful VirtualAlloc clears the guest last error"
        );
    }

    /// A failing `VirtualProtect` reports `win32_from_cpu_error` through the
    /// guest TEB, and the next activation seam folds that value into the shared
    /// state instead of publishing a stale thread slot over it.
    #[test]
    fn virtual_protect_failure_reports_through_the_guest_teb() {
        const ERROR_INVALID_PARAMETER: u32 = 87;
        let (mut config, winapi, heap, stats) = test_env();
        let (soft_va, _) = config
            .soft_apis
            .intern("KERNEL32.dll", "VirtualProtect", 0)
            .expect("intern");
        let mut engine = mock_engine();
        engine.rcx = 0x1000_0000;
        engine.rdx = 0x1000;
        engine.r8 = 0x40; // PAGE_EXECUTE_READWRITE
        engine.r9 = 0x5000; // lpflOldProtect
        engine.virtual_protect_result = Err(i32::try_from(ERROR_INVALID_PARAMETER).expect("fits"));
        engine.script.push_back(hook_run(soft_va));
        engine.script.push_back(compute_run());
        let primary = config.primary_tid.0;
        let mut hooks = TestHooks::default();
        // One thread keeps its link from one quantum to the next.
        let mut link = ThreadLink::default();
        let mut step = |engine: &mut MockEngine| {
            let mut core =
                QuantumCore::new(engine, &config, &winapi, &heap, primary, &stats, &mut link)
                    .expect("core");
            core.step(&mut hooks).expect("step")
        };

        assert!(matches!(step(&mut engine), Step::Next));
        assert_eq!(
            engine.virtual_protect_calls,
            vec![(0x1000_0000, 0x1000, 0x40)]
        );
        assert_eq!(engine.rax, 0, "a failed VirtualProtect returns FALSE");
        assert_eq!(
            engine.last_error_writes.last(),
            Some(&ERROR_INVALID_PARAMETER),
            "the failure code reached the guest TEB slot directly"
        );

        // The next stop that takes the lock must absorb that value, and no start
        // of a quantum may put the state's stale one back.
        assert!(matches!(step(&mut engine), Step::PureCompute));
        assert!(
            hooks.dispatch_calls.is_empty(),
            "the fast path must not dispatch under the WinAPI lock"
        );
        let winapi_state = lock(&winapi);
        assert_eq!(winapi_state.active_tid(), primary);
        assert_eq!(
            winapi_state.active_last_error(),
            ERROR_INVALID_PARAMETER,
            "the fast path's last error survived the activation publish"
        );
    }

    /// After a finished call the thread enters guest code without the lock. It
    /// needs the lock again when the call did not finish, and as soon as the
    /// process is ending.
    #[test]
    fn a_finished_call_makes_the_next_quantum_start_without_the_lock() {
        let (config, winapi, heap, stats) = test_env();
        let mut engine = mock_engine();
        let mut core = core_for(&mut engine, &config, &winapi, &heap, &stats);
        assert!(
            core.enter_without_lock(&DefaultHooks).is_none(),
            "first quantum"
        );

        assert!(core.activate(&mut DefaultHooks).expect("activate").is_ok());
        {
            let _held = lock(&winapi);
            assert!(core.enter_without_lock(&DefaultHooks).is_some());
        }
        core.link.teb_current = false;
        assert!(
            core.enter_without_lock(&DefaultHooks).is_none(),
            "a parked call"
        );

        core.link.teb_current = true;
        lock(&winapi).scheduler().set_exit_code(3);
        assert!(
            core.enter_without_lock(&DefaultHooks).is_none(),
            "process ending"
        );
    }
}
