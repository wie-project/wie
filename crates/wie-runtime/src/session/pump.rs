//! `run_until_stop` quantum loop and quiescent drain for the session.
//!
//! The per-quantum state machine (activate → run → resolve → dispatch →
//! park → finish) lives in `crate::quantum`; this module drives it for the
//! PRIMARY thread and supplies the primary-only behaviors through
//! [`SessionPumpHooks`]: the static DllMain phase, guest-callback completion,
//! session journaling, the host bridges, and child-process spawns.

use super::RuntimeProfile;
use super::callback::{CallbackKind, GuestCallbackCompletion, PendingGuestCallback};
use super::journal_api_return;
use crate::hooks::ResolvedFakeApi;
use crate::quantum::{FastStop, QuantumCore, QuantumHooks, Step};
use crate::trace::{EntryTraceEvent, EntryTraceTermination, RuntimeRunSummary};
use anyhow::{Context, Result};
use foldhash::HashMap;
use std::sync::Arc;

use crate::mt_runtime::OrderedState;
use std::time::Instant;

/// How long a session that flushed for a termination signal waits for its
/// in-process peers; the signal watcher's own deadline bounds the whole exit.
const TERMINATION_FLUSH_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
use wie_cpu::CpuError;
use wie_winapi::port::{
    DLL_PROCESS_ATTACH, DueTimer, DueTimerKind, GuestCallbackRequest, HostParkReason,
    InitOnceCallbackRequest, OuterReturn, StaticDllMain, WOM_DONE, WaveOutCallbackKind,
    WinApiControlSignal, WinApiState, prepare_dll_main_call,
};

/// `process_dying` read through the port, as a plain fn so the three park loops
/// can hand it to `with_winapi_ref` without restating the closure.
fn winapi_is_dying(state: &WinApiState) -> bool {
    state.is_process_dying()
}

/// Whether a parked primary has to leave its wait: the process is over, or a
/// Ctrl+C / host stop waits for the pump's boundary check.
fn park_is_over(process: &crate::mt_runtime::ProcessResources) -> bool {
    wie_winapi::port::session_stop_pending() || process.with_winapi_ref(winapi_is_dying)
}

/// Take the primary's lent vCPU back after a park, BEFORE guest registers are
/// touched (`return_from_win64_api` reads/writes `rsp`/`rax`) or guest code
/// runs again. Idempotent: a vCPU that was never lent (or already reclaimed)
/// reclaims instantly. `Some(termination)` means the reclaim starved on a host
/// stop or a dying process and the session must finish.
fn reclaim_parked_vcpu(
    process: &mut crate::mt_runtime::ProcessResources,
    tid: u32,
) -> Option<EntryTraceTermination> {
    let winapi = &process.shared_winapi;
    let stats = &process.lock_wait_stats;
    let reclaimed = crate::quantum::reclaim_after_park(&mut *process.engine, tid, &mut || {
        wie_winapi::port::session_stop_pending()
            || crate::mt_runtime::lock_wait(winapi, stats).is_process_dying()
    });
    if matches!(reclaimed, Ok(crate::quantum::Reclaim::Ready)) {
        return None;
    }
    if let Err(error) = &reclaimed {
        tracing::warn!(%error, "primary thread lost its vCPU");
    }
    let code = crate::mt_runtime::lock_wait(&process.shared_winapi, &process.lock_wait_stats)
        .worker_exit_code()
        .unwrap_or(1);
    Some(if wie_winapi::port::session_stop_pending() {
        EntryTraceTermination::HostInterrupt
    } else {
        EntryTraceTermination::ExitProcess { code }
    })
}

/// Primary-thread hook state for one `run_until_stop` segment.
///
/// Holds `&mut` references to the session fields the quantum loop touches and
/// the per-segment counters the journaling arms mutate. Process access goes
/// through the [`QuantumCore`] the hooks receive, never through the session.
struct SessionPumpHooks<'a> {
    /// PE entry-point VA to dispatch when RIP is 0 (before entry is reached).
    entry_point_va: u64,
    /// Whether the guest entry point has been reached.
    entry_reached: &'a mut bool,
    /// Next API-stop index (journal ordering; undone on message yield / CS park).
    next_api_index: &'a mut usize,
    /// Consecutive no-hook slice counter (session stop diagnostic).
    no_hook_slices: &'a mut usize,
    /// In-flight bridged guest callbacks.
    pending_callbacks: &'a mut Vec<PendingGuestCallback>,
    /// Intern table of API `library`/`name` strings (see
    /// [`super::RuntimeSession::outer_api_names`]): one refcounted copy per
    /// unique name, looked up by borrowed `&str`, so a hot stop path clones
    /// the cached `Arc` (refcount bump) instead of allocating.
    outer_api_names: &'a mut HashMap<Arc<str>, Arc<str>>,
    /// Whether `WIE_RUNTIME_PROFILE` is active for this session.
    profile_enabled: bool,
    /// Accumulated host-side profile.
    profile: &'a mut RuntimeProfile,
    /// Journaled API events for the run summary.
    events: &'a mut Vec<EntryTraceEvent>,
    /// Statically-loaded guest DLLs awaiting `DllMain(PROCESS_ATTACH)`, in
    /// load order (dependencies before dependents).
    static_dll_mains: Vec<StaticDllMain>,
    /// Index of the next static DllMain to run.
    dll_main_index: usize,
    /// Trampoline each static DllMain returns through.
    dll_main_return_va: u64,
    /// Guest TID of the primary (entry-point) thread.
    primary_tid: u32,
    /// APIs charged toward `max_api` this run segment.
    charged_api: usize,
    /// Fast-path (noisy) API stops not charged toward `max_api`.
    noisy_api: usize,
}

impl<'a> SessionPumpHooks<'a> {
    /// Build the bridged callback for a due WINMM entry, or deliver it in
    /// place when the device uses a non-function callback kind.
    ///
    /// `timeSetEvent` timers and `CALLBACK_FUNCTION` wave-out completions
    /// return `Some(GuestCallbackRequest)` (the caller runs the bridged
    /// callback). `CALLBACK_WINDOW` completions post `MM_WOM_DONE` to the
    /// callback HWND (`dwCallback`), `CALLBACK_EVENT` completions set the
    /// callback event, and a vanished device delivers nothing — all three
    /// return `None` and the caller falls through to normal dispatch.
    fn due_callback_request(
        guard: &mut OrderedState<'_>,
        due: DueTimer,
    ) -> Result<Option<GuestCallbackRequest>> {
        match due.kind {
            DueTimerKind::TimeEvent => Ok(Some(GuestCallbackRequest::timer(
                due.handle,
                due.callback_va,
                due.user_data,
            ))),
            DueTimerKind::WaveOutDone => {
                // Re-query the device record: the due timer's callback_va is
                // the `dwCallback` the device was opened with, but the
                // *delivery* depends on its callback kind.
                let callback_kind = guard
                    .winmm()
                    .wave_out_record(due.handle)
                    .map(|(_, _, _, kind)| WaveOutCallbackKind::from_fdw_open(kind))
                    .unwrap_or(WaveOutCallbackKind::Null);
                match callback_kind {
                    WaveOutCallbackKind::Function => Ok(Some(GuestCallbackRequest::wave_out_done(
                        due.handle,
                        due.callback_va,
                        due.user_data,
                        WOM_DONE,
                    ))),
                    WaveOutCallbackKind::Window => {
                        // The callback HWND is a fake handle with no window
                        // record, so the message lands on the calling
                        // thread's queue — the one running this pump.
                        let tid = guard.current_tid();
                        guard.lock_message_queue().push_to(
                            tid,
                            wie_winapi::port::Hwnd::from(due.callback_va),
                            WOM_DONE,
                            due.handle,
                            0,
                        )?;
                        Ok(None)
                    }
                    WaveOutCallbackKind::Event => {
                        guard.scheduler().signal_event(due.callback_va);
                        Ok(None)
                    }
                    WaveOutCallbackKind::Null => Ok(None),
                }
            }
        }
    }

    /// Shared native-panel bridge dispatch (file dialog, message box, print
    /// dialog, page setup, print job). Take the bridge out first (it lives
    /// behind the shared state lock), then drop the guard: the native panel
    /// blocks the MAIN thread for its whole session, and the winit event loop
    /// needs that SAME lock to service frame/user events while the panel is up
    /// (take_frame, reconcile, hit-testing) — holding it across the bridge
    /// deadlocks into the beachball. This is the GuestCallbackRequested
    /// pattern. On return, under the lock again: reactivate the primary
    /// thread, restore the bridge, write the outcome into the pending slot.
    ///
    /// Continue: the engine re-executes the fake API stop, the handler
    /// re-enters and consumes the pending write-back.
    fn dispatch_native_bridge<B, P>(
        &self,
        core: &mut QuantumCore<'_>,
        guard: OrderedState<'_>,
        take_bridge: impl FnOnce(&mut WinApiState) -> Option<B>,
        invoke: impl FnOnce(Option<&B>) -> P,
        finish: impl FnOnce(&mut WinApiState, Option<B>, P),
    ) -> Step {
        run_native_bridge(core, guard, self.primary_tid, take_bridge, invoke, finish)
    }

    #[allow(clippy::too_many_arguments)]
    fn new(
        entry_point_va: u64,
        entry_reached: &'a mut bool,
        next_api_index: &'a mut usize,
        no_hook_slices: &'a mut usize,
        pending_callbacks: &'a mut Vec<PendingGuestCallback>,
        outer_api_names: &'a mut HashMap<Arc<str>, Arc<str>>,
        profile_enabled: bool,
        profile: &'a mut RuntimeProfile,
        events: &'a mut Vec<EntryTraceEvent>,
        static_dll_mains: Vec<StaticDllMain>,
        dll_main_return_va: u64,
        primary_tid: u32,
    ) -> Self {
        Self {
            entry_point_va,
            entry_reached,
            next_api_index,
            no_hook_slices,
            pending_callbacks,
            outer_api_names,
            profile_enabled,
            profile,
            events,
            static_dll_mains,
            dll_main_index: 0,
            dll_main_return_va,
            primary_tid,
            charged_api: 0,
            noisy_api: 0,
        }
    }

    /// Publish the ACTIVE (primary) thread's last-error into the primary
    /// engine's GS-relative TEB slot so in-guest `GetLastError` stubs stay
    /// coherent with host-side API failures.
    ///
    /// Runs after a bridged guest callback completes (guest WndProc code may
    /// have `SetLastError`'d through the in-guest stub since the last
    /// dispatch): absorb the engine's TEB slot into the primary's per-thread
    /// slot first, then publish it back. Re-activates the primary like the
    /// bridge arms — a worker may have claimed `active` while the callback ran
    /// on the primary engine without the WinAPI lock.
    fn publish_last_error_to_guest(&mut self, core: &mut QuantumCore<'_>) {
        let primary_tid = self.primary_tid;
        core.with_locked(|engine, winapi_state| {
            if winapi_state.active_tid() != primary_tid {
                winapi_state.activate_thread(primary_tid);
            }
            wie_winapi::port::bind_current_tid(primary_tid);
            winapi_state.absorb_guest_last_error(engine);
            winapi_state.publish_last_error_to_guest(engine);
        });
    }

    /// Returns a shareable `Arc<str>` for an API name (`library` or export),
    /// caching the first conversion so every subsequent use — bridged window
    /// messages, charged event journaling — clones a refcounted string
    /// (refcount bump) instead of allocating.
    ///
    /// Takes `&str` and looks the intern up BEFORE any allocation: the stop
    /// path used to clone the resolved `Cow` into an owned `String` first
    /// (a fresh allocation on every soft-API stop) and build a second
    /// `String` map key on a miss. The hit path — every repeat of a dense
    /// export, which is what a hot guest produces — is now allocation-free.
    fn intern_api_name(&mut self, name: &str) -> Arc<str> {
        if let Some(arc) = self.outer_api_names.get(name) {
            return Arc::clone(arc);
        }
        let arc: Arc<str> = Arc::from(name);
        self.outer_api_names.insert(Arc::clone(&arc), arc.clone());
        arc
    }

    /// Bill one interesting API stop and journal it.
    ///
    /// The single shape for a charged stop, so the lock-free fast paths
    /// (`VirtualAlloc` / `VirtualFree` / `VirtualProtect`) and the dispatched
    /// ones cannot drift: `max_api` accounting, the run summary and the intern
    /// table all see the same thing whichever path handled the call.
    fn journal_charged_stop(
        &mut self,
        api_index: usize,
        hook_address: u64,
        resolved: &ResolvedFakeApi,
        return_value: u64,
        return_address: u64,
    ) {
        self.charged_api = self.charged_api.saturating_add(1);
        // Journal through the intern table: after an export's first stop this
        // is two refcount bumps, not two string allocations, per charged call.
        let library = self.intern_api_name(resolved.library.as_str());
        let name = self.intern_api_name(resolved.name.as_str());
        self.events.push(EntryTraceEvent {
            index: api_index,
            library,
            name,
            fake_target_va: hook_address,
            handled: true,
            return_value: Some(return_value),
            return_address: Some(return_address),
        });
    }

    /// Sets up Win64 calling convention and transfers control to a guest WndProc.
    ///
    /// Stack layout below the original `DispatchMessageA` frame:
    /// ```text
    /// [dispatch_rsp]      return address of DispatchMessageA caller
    /// [dispatch_rsp-8]    alignment padding
    /// [dispatch_rsp-0x28] 32-byte shadow space
    /// [dispatch_rsp-0x30] trampoline return address  ← new RSP / WndProc entry
    /// ```
    fn begin_guest_callback(
        &mut self,
        core: &mut QuantumCore<'_>,
        request: GuestCallbackRequest,
        outer_library: Arc<str>,
        outer_name: Arc<str>,
        outer_fake_va: u64,
    ) -> Result<()> {
        let trampoline = core.layout().callback_return_trampoline_va;
        let dispatch_rsp = core.with_locked(|engine, _| {
            crate::guest_callback::install_guest_callback_frame(engine, &request, trampoline)
        })?;

        self.pending_callbacks.push(PendingGuestCallback {
            dispatch_rsp,
            outer_library,
            outer_name,
            outer_fake_va,
            kind: CallbackKind::OneShot { request },
            resume: None,
        });

        Ok(())
    }

    /// Begins a due WINMM timer callback at the API stop `outer_fake_va`.
    ///
    /// On Windows the timer fires on its own thread; WIE runs it on the
    /// primary at the next stop, so the stop it lands on is not its caller.
    /// The registers are saved here and [`Self::complete_guest_callback`]
    /// restores them and re-executes the stop.
    fn begin_timer_interrupt(
        &mut self,
        core: &mut QuantumCore<'_>,
        request: GuestCallbackRequest,
        outer_library: Arc<str>,
        outer_name: Arc<str>,
        outer_fake_va: u64,
    ) -> Result<()> {
        let trampoline = core.layout().callback_return_trampoline_va;
        let (dispatch_rsp, saved) = core.with_locked(|engine, _| {
            let saved = Box::new(engine.snapshot_thread_context());
            crate::guest_callback::install_guest_callback_frame(engine, &request, trampoline)
                .map(|rsp| (rsp, saved))
        })?;

        self.pending_callbacks.push(PendingGuestCallback {
            dispatch_rsp,
            outer_library,
            outer_name,
            outer_fake_va,
            kind: CallbackKind::OneShot { request },
            resume: Some(saved),
        });

        Ok(())
    }

    /// Begins a guest `FONTENUMPROC` callback for one item of a font
    /// enumeration.
    ///
    /// `dispatch_rsp` is the RSP the frame is installed relative to: the
    /// current RSP for the first item, or the ORIGINAL outer API RSP for a
    /// continuation (so the final completion restores the true outer frame
    /// even though each re-entry grows the stack down by 0x30).
    #[allow(clippy::too_many_arguments)] // one arg per Win64 callback slot
    fn begin_guest_enum_callback(
        &mut self,
        core: &mut QuantumCore<'_>,
        request: GuestCallbackRequest,
        enumeration_id: u64,
        outer_library: Arc<str>,
        outer_name: Arc<str>,
        outer_fake_va: u64,
        dispatch_rsp: u64,
    ) -> Result<()> {
        let trampoline = core.layout().callback_return_trampoline_va;
        core.with_locked(|engine, _| {
            crate::guest_callback::install_guest_enum_callback_frame(
                engine,
                &request,
                trampoline,
                dispatch_rsp,
            )
        })?;

        self.pending_callbacks.push(PendingGuestCallback {
            dispatch_rsp,
            outer_library,
            outer_name,
            outer_fake_va,
            kind: CallbackKind::Enumeration {
                request,
                id: enumeration_id,
            },
            resume: None,
        });

        Ok(())
    }

    /// Begins the guest `INIT_ONCE_FN` of an `InitOnceExecuteOnce` slow path.
    ///
    /// One-shot: the callback runs once and its BOOL completes the outer API
    /// (see [`CallbackKind::InitOnce`]), so there is no continuation.
    fn begin_guest_init_once_callback(
        &mut self,
        core: &mut QuantumCore<'_>,
        request: InitOnceCallbackRequest,
        outer_library: Arc<str>,
        outer_name: Arc<str>,
        outer_fake_va: u64,
    ) -> Result<()> {
        let trampoline = core.layout().callback_return_trampoline_va;
        let dispatch_rsp = core.with_locked(|engine, _| {
            crate::guest_callback::install_guest_init_once_frame(engine, &request, trampoline)
        })?;

        self.pending_callbacks.push(PendingGuestCallback {
            dispatch_rsp,
            outer_library,
            outer_name,
            outer_fake_va,
            kind: CallbackKind::InitOnce(request),
            resume: None,
        });

        Ok(())
    }

    /// Completes the most recent guest WndProc and returns from the outer host API.
    fn complete_guest_callback(
        &mut self,
        core: &mut QuantumCore<'_>,
    ) -> Result<GuestCallbackCompletion> {
        let pending = self
            .pending_callbacks
            .pop()
            .context("callback trampoline hit without a pending guest callback")?;

        // Read the callback's return value (RAX) without restoring the frame
        // yet — a font-enumeration continuation needs it to decide whether to
        // re-enter with the next item.
        let lresult = core
            .with_locked(|engine, _| engine.read_rax())
            .context("failed to read guest callback return value")?;

        // Full-iteration continuation: while the callback returns non-zero and
        // more items remain, re-enter with the next item instead of completing
        // the outer API. One-shot callers (EnumWindows, WndProc dispatch, an
        // `INIT_ONCE_FN`) are not enumerations and always fall through to
        // completion.
        if let CallbackKind::Enumeration {
            id: enumeration_id, ..
        } = pending.kind
            && lresult != 0
        {
            let next = core.with_locked(|engine, winapi_state| {
                wie_winapi::port::advance_enumeration(engine, winapi_state, enumeration_id)
            })?;
            if let Some(next_request) = next {
                // Re-enter with the next item, preserving the ORIGINAL outer
                // frame RSP so the final completion restores it correctly.
                self.begin_guest_enum_callback(
                    core,
                    next_request,
                    enumeration_id,
                    Arc::clone(&pending.outer_library),
                    Arc::clone(&pending.outer_name),
                    pending.outer_fake_va,
                    pending.dispatch_rsp,
                )?;
                return Ok(GuestCallbackCompletion {
                    outer_library: pending.outer_library,
                    outer_name: pending.outer_name,
                    outer_fake_va: pending.outer_fake_va,
                    return_value: lresult,
                    // Not used for a continuation: the pump re-enters the loop
                    // and the next callback runs on the following iteration.
                    return_address: 0,
                });
            }
        }

        // `CreateWindowEx` chains `WM_NCCREATE` → `WM_CREATE` on the same outer
        // frame: a TRUE `WM_NCCREATE` installs the follow-up here, so the guest
        // runs `WM_CREATE` next and THAT return value completes the creation. A
        // FALSE one owes no follow-up and falls through to the completion,
        // which returns NULL for the aborted window. `DestroyWindow` chains its
        // messages the same way.
        let outer_return = pending.kind.outer_return();
        let follow_up = core.with_locked(|engine, winapi_state| {
            wie_winapi::port::callback_follow_up(winapi_state, engine, outer_return, lresult)
        })?;
        if let Some(request) = follow_up {
            let trampoline = core.layout().callback_return_trampoline_va;
            core.with_locked(|engine, _| {
                crate::guest_callback::install_guest_callback_continuation_frame(
                    engine,
                    &request,
                    trampoline,
                    pending.dispatch_rsp,
                )
            })?;
            self.pending_callbacks.push(PendingGuestCallback {
                dispatch_rsp: pending.dispatch_rsp,
                outer_library: Arc::clone(&pending.outer_library),
                outer_name: Arc::clone(&pending.outer_name),
                outer_fake_va: pending.outer_fake_va,
                kind: CallbackKind::OneShot { request },
                resume: None,
            });
            return Ok(GuestCallbackCompletion {
                outer_library: pending.outer_library,
                outer_name: pending.outer_name,
                outer_fake_va: pending.outer_fake_va,
                return_value: lresult,
                // Not used for a continuation: the pump re-enters the loop and
                // `WM_CREATE` runs on the following iteration.
                return_address: 0,
            });
        }

        // An interrupting timer callback completes nothing: the interrupted
        // stop runs again with the registers it had.
        if let Some(saved) = pending.resume {
            core.with_locked(|engine, _| -> Result<()> {
                engine.restore_thread_context(&saved);
                engine
                    .write_rsp(pending.dispatch_rsp)
                    .context("failed to restore RSP after timer callback")?;
                engine
                    .write_rip(pending.outer_fake_va)
                    .context("failed to resume the interrupted API stop")?;
                Ok(())
            })?;
            return Ok(GuestCallbackCompletion {
                outer_library: pending.outer_library,
                outer_name: pending.outer_name,
                outer_fake_va: pending.outer_fake_va,
                return_value: lresult,
                return_address: pending.outer_fake_va,
            });
        }

        let (return_value, return_address) = core.with_locked(|engine, _| {
            // An `INIT_ONCE_FN` has no fixed return: its BOOL both completes (or
            // resets) the guest `INIT_ONCE` word and is what the outer API
            // returns, so the completion happens here, still under the lock.
            let outer_return = match pending.kind {
                CallbackKind::InitOnce(request) => OuterReturn::Fixed(
                    wie_winapi::port::complete_init_once(engine, request, lresult)?,
                ),
                kind => kind.outer_return(),
            };
            crate::guest_callback::finish_guest_callback(engine, pending.dispatch_rsp, outer_return)
        })?;

        tracing::debug!(
            outer_library = %pending.outer_library.as_ref(),
            outer_name = %pending.outer_name.as_ref(),
            callback = pending.kind.callback_address(),
            return_value,
            resume = return_address,
            "completed guest callback"
        );

        Ok(GuestCallbackCompletion {
            outer_library: pending.outer_library,
            outer_name: pending.outer_name,
            outer_fake_va: pending.outer_fake_va,
            return_value,
            return_address,
        })
    }
}

impl QuantumHooks for SessionPumpHooks<'_> {
    fn on_activated(
        &mut self,
        core: &mut QuantumCore<'_>,
        winapi_state: &mut WinApiState,
    ) -> Result<Option<Step>> {
        // Where this engine stood when the last slice cut it, for the profile
        // report's `thread_rips:` block. Before the two early returns below, so
        // a thread on its way out is still sampled.
        crate::thread_rips::record(winapi_state.active_tid(), core.engine(), winapi_state);
        // A worker called `ExitProcess`: the primary runs no more guest code
        // and ends the session with that code once the worker has finished.
        if let Some(code) = winapi_state.worker_exit_code() {
            return Ok(Some(Step::Stop(EntryTraceTermination::ExitProcess {
                code,
            })));
        }
        if winapi_state.is_thread_stopping(winapi_state.active_tid()) {
            return Ok(Some(Step::Park(HostParkReason::PthreadWait)));
        }
        Ok(None)
    }

    fn prepare_quantum(&mut self, core: &mut QuantumCore<'_>) -> Result<usize> {
        let index = *self.next_api_index;
        *self.next_api_index = self
            .next_api_index
            .checked_add(1)
            .context("runtime API index overflow")?;

        // Refresh the host-written guest clock table ahead of this quantum so
        // the in-guest clock stubs (GetTickCount / timeGetTime / QPC / …)
        // observe advancing values with no host stop. Frozen under
        // `WIE_FIXED_CLOCK=1` — the table was written once at session init,
        // so a guest busy-waiting on a constant never spins.
        if !wie_winapi::port::clock_is_fixed() {
            let clock_table_va = core.layout().clock_table.base;
            drop(crate::guest_stubs::refresh_clock_table(
                core.engine(),
                clock_table_va,
            ));
        }
        Ok(index)
    }

    fn prepare_first_quantum(&mut self, core: &mut QuantumCore<'_>) -> Result<()> {
        // Static-dependency DllMain(PROCESS_ATTACH) init phase: Windows calls
        // each static dep's DllMain in load order (dependencies first) BEFORE
        // the exe entry point. Runs once, on the first quantum, guarded by
        // `entry_reached`; completing the phase resets RIP to 0 so the next
        // iteration dispatches the exe entry. Skipped entirely when the
        // budget is zero (preparing would push a return address nothing ever
        // pops) — the caller gates on `max_api > 0`.
        if let Some(first) = self.static_dll_mains.first() {
            prepare_dll_main_call(
                core.engine(),
                first.image_base,
                first.entry_rva,
                DLL_PROCESS_ATTACH,
                1, // lpvReserved: non-zero marks a static (loader) call.
                self.dll_main_return_va,
            )
            .context("failed to prepare first static DllMain call")?;
        }
        Ok(())
    }

    fn zero_rip_begin(&mut self, _core: &mut QuantumCore<'_>) -> Result<Option<u64>> {
        if !*self.entry_reached {
            *self.entry_reached = true;
            tracing::info!(
                target: "wiegui",
                entry = self.entry_point_va,
                "guest entry reached"
            );
        }
        Ok(Some(self.entry_point_va))
    }

    fn claim_hook_locked(
        &mut self,
        core: &mut QuantumCore<'_>,
        _st: &mut WinApiState,
        address: u64,
    ) -> Result<Option<Step>> {
        // A statically-loaded dependency's DllMain returned. RAX carries the
        // BOOL result; FALSE aborts process init (Windows
        // STATUS_DLL_INIT_FAILED semantics) — the exe entry never runs.
        if !*self.entry_reached && address == self.dll_main_return_va {
            let dll_ok = core
                .engine()
                .read_rax()
                .context("failed to read RAX after static DllMain")?;
            let name = self
                .static_dll_mains
                .get(self.dll_main_index)
                .map(|m| m.name.as_str())
                .unwrap_or("?");
            if dll_ok == 0 {
                return Ok(Some(Step::Stop(EntryTraceTermination::RuntimeStop(
                    format!(
                        "{name}!DllMain returned FALSE (DLL_PROCESS_ATTACH) \
                     — process init aborted"
                    ),
                ))));
            }
            self.dll_main_index = self
                .dll_main_index
                .checked_add(1)
                .context("static DllMain index overflow")?;
            if let Some(next) = self.static_dll_mains.get(self.dll_main_index) {
                prepare_dll_main_call(
                    core.engine(),
                    next.image_base,
                    next.entry_rva,
                    DLL_PROCESS_ATTACH,
                    1,
                    self.dll_main_return_va,
                )
                .context("failed to prepare next static DllMain call")?;
            } else {
                // Init phase complete: reset RIP so the next iteration
                // dispatches the exe entry point.
                core.engine()
                    .write_rip(0)
                    .context("failed to reset RIP after static DllMain phase")?;
            }
            return Ok(Some(Step::Next));
        }
        Ok(None)
    }

    fn on_callback_return(
        &mut self,
        core: &mut QuantumCore<'_>,
        guard: OrderedState<'_>,
        _address: u64,
        api_index: usize,
    ) -> Result<Step> {
        // complete_guest_callback needs the lock dropped (it re-locks through
        // the core) — release the guard before running it.
        drop(guard);
        match self.complete_guest_callback(core) {
            Ok(completion) => {
                self.charged_api = self.charged_api.saturating_add(1);
                self.events.push(EntryTraceEvent {
                    index: api_index,
                    library: completion.outer_library,
                    name: completion.outer_name,
                    fake_target_va: completion.outer_fake_va,
                    handled: true,
                    return_value: Some(completion.return_value),
                    return_address: Some(completion.return_address),
                });
                self.publish_last_error_to_guest(core);
                // Do NOT publish a frame here. A guest WndProc is one message
                // of a repaint cycle (parent BitBlt → child control paints
                // across several messages); publishing mid-cycle would emit a
                // frame with the children still missing. The drain happens
                // once at the empty-queue idle boundary
                // (WaitingForMessage) — one frame per full cycle.
                Ok(Step::Next)
            }
            Err(error) => Ok(Step::Stop(EntryTraceTermination::RuntimeStop(format!(
                "failed to complete guest callback: {error}"
            )))),
        }
    }

    fn on_seh_continue(
        &mut self,
        _core: &mut QuantumCore<'_>,
        api_index: usize,
        address: u64,
        return_value: u64,
        return_address: u64,
    ) {
        self.charged_api = self.charged_api.saturating_add(1);
        self.events.push(EntryTraceEvent {
            index: api_index,
            library: "ntdll.dll".into(),
            name: "SehContinue".into(),
            fake_target_va: address,
            handled: true,
            return_value: Some(return_value),
            return_address: Some(return_address),
        });
    }

    fn on_no_hook(&mut self, core: &mut QuantumCore<'_>, begin: u64) -> Result<Step> {
        let no_hook_limit = core.layout().no_hook_slice_limit;
        *self.no_hook_slices = self
            .no_hook_slices
            .checked_add(1)
            .context("no-hook slice count overflow")?;
        if *self.no_hook_slices == 1
            || self.no_hook_slices.is_multiple_of(5)
            || *self.no_hook_slices == no_hook_limit
        {
            let rip = core.engine().read_rip().context("rip after no-hook")?;
            let rsp = core.engine().read_rsp().context("rsp after no-hook")?;
            let rax = core.engine().read_rax().context("rax after no-hook")?;
            let rcx = core.engine().read_rcx().context("rcx after no-hook")?;
            let rdx = core.engine().read_rdx().context("rdx after no-hook")?;
            tracing::debug!(
                slice = *self.no_hook_slices,
                limit = no_hook_limit,
                begin,
                rip,
                rsp,
                rax,
                rcx,
                rdx,
                "runtime no-hook slice"
            );
        }
        if *self.no_hook_slices >= no_hook_limit {
            let rip = core.engine().read_rip().context("rip after no-hook")?;
            let rsp = core.engine().read_rsp().context("rsp after no-hook")?;
            let rax = core.engine().read_rax().context("rax after no-hook")?;
            let rcx = core.engine().read_rcx().context("rcx after no-hook")?;
            let rdx = core.engine().read_rdx().context("rdx after no-hook")?;
            return Ok(Step::Stop(EntryTraceTermination::RuntimeStop(format!(
                "emulation stopped without hitting fake API hook after {} slices: \
                 begin={begin:#018x}; rip={rip:#018x}; rsp={rsp:#018x}; \
                 rax={rax:#018x}; rcx={rcx:#018x}; rdx={rdx:#018x}; \
                 budget={}",
                *self.no_hook_slices,
                core.layout().instruction_budget,
            ))));
        }
        Ok(Step::Next)
    }

    /// A fake-API stop ended the guest's current no-hook run: bank the run's
    /// length (the watchdog's headroom, reported with `WIE_RUNTIME_PROFILE`)
    /// and start the next run at zero.
    ///
    /// The counter is per *run*, not per session. A guest that alternates API
    /// calls with 20M-instruction computes — 7-Zip compressing a block, Doom
    /// Retro building a light table — never approaches the limit, while a guest
    /// that spins with no API in sight still trips it after
    /// `no_hook_slice_limit` consecutive slices. Counting the session total
    /// instead (what this did before) kills any long run at the 40th slice
    /// regardless of how often it talked to the host in between.
    ///
    /// The two safety nets now measure different things and neither is a
    /// duplicate: a guest that loops *through* API calls is bounded by
    /// `--max-api` (every stop is charged), and a guest that never stops at all
    /// is bounded by this counter.
    fn on_hook_stop(&mut self, core: &mut QuantumCore<'_>) {
        self.profile
            .note_no_hook_stretch(*self.no_hook_slices, core.layout().instruction_budget);
        *self.no_hook_slices = 0;
    }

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
        let last_api = match self.events.last() {
            Some(e) => format!("{}!{}", e.library.as_ref(), e.name.as_ref()),
            None => "-".into(),
        };
        Ok(Step::Stop(EntryTraceTermination::RuntimeStop(format!(
            "emulation error (api_index={api_index}, last_api={last_api}): {error}; \
             rip={rip:#018x}; rsp={rsp:#018x}; [rsp+0x160]={slot_val:?}"
        ))))
    }

    fn wants_timing(&self) -> bool {
        self.profile_enabled
    }

    fn on_emu_time(&mut self, _core: &mut QuantumCore<'_>, ns: u128) {
        self.profile.add_emu_ns(ns);
    }

    fn on_resolved(&mut self, _core: &mut QuantumCore<'_>, ns: u128) {
        self.profile.add_resolve_ns(ns);
        // The one place a stop is counted: `dispatch` runs for exactly the same
        // stops, so counting there too reported every host stop twice.
        self.profile.inc_host_stops();
    }

    fn on_fast_stop(&mut self, stop: FastStop<'_>) {
        if self.profile_enabled
            && let Some(ns) = stop.handler_ns
        {
            let export_key = format!(
                "{}!{}",
                stop.resolved.library.as_str(),
                stop.resolved.name.as_str()
            );
            self.profile.record_handler(ns, false, Some(&export_key));
        }
        self.journal_charged_stop(
            stop.api_index,
            stop.hook_address,
            stop.resolved,
            stop.return_value,
            stop.return_address,
        );
    }

    fn dispatch(
        &mut self,
        core: &mut QuantumCore<'_>,
        mut guard: OrderedState<'_>,
        resolved: &ResolvedFakeApi,
        hook_address: u64,
        api_index: usize,
    ) -> Result<Step> {
        tracing::trace!(
            api_index = api_index,
            api = %format!(
                "{}!{}",
                resolved.library.as_str(),
                resolved.name.as_str()
            ),
            "host API stop"
        );
        let export_key = if self.profile_enabled {
            Some(format!(
                "{}!{}",
                resolved.library.as_str(),
                resolved.name.as_str()
            ))
        } else {
            None
        };

        // WINMM `timeSetEvent` dispatch: if a timer is due, run its
        // `LPTIMECALLBACK` (`rcx=handle, rdx=0, r8=user_data, r9=0,
        // [rsp+0x28]=0`) before any other handler. At most one per
        // quantum, and never while a guest callback is already in flight
        // (reentrancy guard — matches the `pending_callbacks.is_empty()`
        // check at `HostPark`).
        //
        // The callback that itself calls `timeSetEvent` naturally enqueues a
        // future record (new `due_tick_ms`); remaining due timers wait for
        // the next boundary because this arm pops at most one entry per
        // quantum.
        if self.pending_callbacks.is_empty() {
            let now = {
                let raw = wie_winapi::port::tick_count_32();
                u32::try_from(raw & u64::from(u32::MAX)).unwrap_or(0)
            };
            let due = guard.pop_next_due_timer(now);
            if let Some(due) = due {
                // Route the due entry. `timeSetEvent` timers and
                // `CALLBACK_FUNCTION` wave-out completions run through the
                // bridged-callback machinery; `CALLBACK_WINDOW` completions
                // are posted to the callback HWND as `MM_WOM_DONE` and
                // `CALLBACK_EVENT` completions set the callback event —
                // neither begins a guest callback, so both fall through to
                // the regular dispatch body below.
                let request = Self::due_callback_request(&mut guard, due)?;
                if let Some(request) = request {
                    self.charged_api = self.charged_api.saturating_add(1);
                    let outer_library = self.intern_api_name(resolved.library.as_str());
                    let outer_name = self.intern_api_name(resolved.name.as_str());
                    self.events.push(EntryTraceEvent {
                        index: api_index,
                        library: Arc::clone(&outer_library),
                        name: Arc::clone(&outer_name),
                        fake_target_va: hook_address,
                        handled: true,
                        return_value: None,
                        return_address: None,
                    });
                    drop(guard);
                    if let Err(error) = self.begin_timer_interrupt(
                        core,
                        request,
                        outer_library,
                        outer_name,
                        hook_address,
                    ) {
                        return Ok(Step::Stop(EntryTraceTermination::RuntimeStop(format!(
                            "failed to begin timer callback: {error}"
                        ))));
                    }
                    return Ok(Step::Next);
                }
            }
        }

        // A worker is exiting the process: this call is never dispatched, and
        // the next activation parks the primary.
        if guard.is_thread_stopping(guard.active_tid()) {
            return Ok(Step::Next);
        }
        if resolved.traits.exit_process()
            && wie_winapi::dll_lifecycle::process_exiting(core.engine(), &mut guard)?
        {
            return Ok(Step::Next);
        }
        if resolved.traits.exit_process() {
            let handler_t0 = self.profile_enabled.then(Instant::now);
            let exit_code_raw = core
                .engine()
                .read_rcx()
                .context("failed to read RCX for ExitProcess")?;
            let exit_code = u32::try_from(exit_code_raw & u64::from(u32::MAX))
                .context("ExitProcess code does not fit u32")?;
            // Caller RIP ([rsp] at the fake-API stop) attributes the exit to
            // the guest module that requested it (exe vs SDL2 vs ucrt).
            let caller_rip = core
                .engine()
                .read_rsp()
                .ok()
                .and_then(|rsp| {
                    let mut slot = [0_u8; 8];
                    core.engine()
                        .mem_read(rsp, &mut slot)
                        .ok()
                        .map(|()| u64::from_le_bytes(slot))
                })
                .unwrap_or(0);
            // A clean exit is not a warning. Every guest that closes normally
            // calls ExitProcess(0), and a WARN there is the last line the user
            // reads after closing the window — reserved for the exit codes
            // that mean something went wrong in the guest.
            if exit_code == 0 {
                tracing::debug!(target: "wie_exit", caller_rip = format_args!("{caller_rip:#x}"), "ExitProcess");
            } else {
                tracing::warn!(target: "wie_exit", code = exit_code, caller_rip = format_args!("{caller_rip:#x}"), "ExitProcess");
            }
            self.events.push(EntryTraceEvent {
                index: api_index,
                library: resolved.library.clone().into(),
                name: resolved.name.clone().into(),
                fake_target_va: hook_address,
                handled: true,
                return_value: None,
                return_address: None,
            });
            if let Some(t0) = handler_t0 {
                self.profile
                    .record_handler(t0.elapsed().as_nanos(), false, export_key.as_deref());
            }
            guard.scheduler().mark_process_dying();
            // Wake every inbox-parked thread (Painpoint 1): teardown is
            // explicit — no park loop may outlive the process decision.
            guard.scheduler().broadcast_shutdown();
            // Flush buffered CRT console output (printf/puts buffer in the
            // guest stream; fwrite bypasses it). Windows flushes stdout at
            // process exit — without this, trailing printf output is silently
            // lost.
            guard.flush_console();
            guard.flush_files_at_exit(core.engine());
            // A non-zero exit code is a failure signal — log it so a live run
            // shows WHY the guest stopped, not just the bare code (micro
            // self-tests exit with the failing stage's code and trace the
            // reason through OutputDebugStringA before exiting).
            if exit_code != 0 {
                tracing::error!(
                    exit_code,
                    "guest exited with a non-zero code (see the guest's OutputDebugStringA trace for the failing stage)"
                );
            }
            return Ok(Step::Stop(EntryTraceTermination::ExitProcess {
                code: exit_code,
            }));
        }

        if resolved.traits.fast_void_sync() {
            let handler_t0 = self.profile_enabled.then(Instant::now);
            core.engine()
                .return_from_win64_api(0)
                .context("failed to return from fast synchronization API")?;
            if let Some(t0) = handler_t0 {
                self.profile
                    .record_handler(t0.elapsed().as_nanos(), true, export_key.as_deref());
            }
            self.noisy_api = self.noisy_api.saturating_add(1);
            // Publish handler writes back to the engine's GS-relative TEB slot.
            core.publish_last_error(&mut guard);
            return Ok(Step::Next);
        }

        if resolved.winapi_id.is_some() && resolved.traits.fast_sync() {
            // Fast host sync (HeapAlloc / HeapFree / MultiByteToWideChar): one
            // dispatch tail. Dense-id dispatch (the trait is only assigned to
            // WinApiId exports), noisy unbilled accounting, no event
            // journaling, and last-error publication — the trailing publish is
            // what keeps a failed MultiByteToWideChar visible to a guest
            // GetLastError stub (its engine's GS-relative TEB read, no host
            // stop).
            let handler_t0 = self.profile_enabled.then(Instant::now);
            let outcome;
            (guard, outcome) = core.run_handler(guard, resolved);
            outcome?;
            if let Some(t0) = handler_t0 {
                self.profile
                    .record_handler(t0.elapsed().as_nanos(), true, export_key.as_deref());
            }
            self.noisy_api = self.noisy_api.saturating_add(1);
            core.publish_last_error(&mut guard);
            return Ok(Step::Next);
        }

        let handler_t0 = self.profile_enabled.then(Instant::now);
        let dispatch_result;
        (guard, dispatch_result) = core.run_handler(guard, resolved);
        let handler_ns = handler_t0.map(|t0| t0.elapsed().as_nanos()).unwrap_or(0);

        match dispatch_result {
            Ok(handler_result) => {
                if resolved.traits.noisy() {
                    if self.profile_enabled {
                        self.profile
                            .record_handler(handler_ns, true, export_key.as_deref());
                    }
                    self.noisy_api = self.noisy_api.saturating_add(1);
                } else {
                    if self.profile_enabled {
                        self.profile
                            .record_handler(handler_ns, false, export_key.as_deref());
                    }
                    self.journal_charged_stop(
                        api_index,
                        hook_address,
                        resolved,
                        handler_result.return_value,
                        handler_result.return_address,
                    );
                }
                core.publish_last_error(&mut guard);
                journal_api_return(
                    api_index,
                    resolved.library.as_str(),
                    resolved.name.as_str(),
                    core.engine(),
                    handler_result.return_value,
                    handler_result.return_address,
                );
                Ok(Step::Next)
            }
            Err(error) => {
                if self.profile_enabled {
                    self.profile
                        .record_handler(handler_ns, false, export_key.as_deref());
                }
                // Owned downcast: the print-job arm MOVES its `PrintJobRequest`
                // (page canvases ~34 MB each) into the bridge — a reference
                // would force a clone. The consumed error is restored for the
                // unsupported-API diagnostic below.
                match error.downcast::<WinApiControlSignal>() {
                    Ok(WinApiControlSignal::WaitingForMessage) => {
                        // WINMM timer poll at the idle boundary: if a
                        // `timeSetEvent` timer is due, dispatch its callback
                        // instead of parking. Reentrancy guard (pending
                        // callbacks non-empty → wait) matches the per-quantum
                        // poll above; at most one timer per boundary.
                        if self.pending_callbacks.is_empty() {
                            let now = {
                                let raw = wie_winapi::port::tick_count_32();
                                u32::try_from(raw & u64::from(u32::MAX)).unwrap_or(0)
                            };
                            let due = guard.pop_next_due_timer(now);
                            if let Some(due) = due {
                                let request = Self::due_callback_request(&mut guard, due)?;
                                if let Some(request) = request {
                                    self.charged_api = self.charged_api.saturating_add(1);
                                    let outer_library =
                                        self.intern_api_name(resolved.library.as_str());
                                    let outer_name = self.intern_api_name(resolved.name.as_str());
                                    self.events.push(EntryTraceEvent {
                                        index: api_index,
                                        library: Arc::clone(&outer_library),
                                        name: Arc::clone(&outer_name),
                                        fake_target_va: hook_address,
                                        handled: true,
                                        return_value: None,
                                        return_address: None,
                                    });
                                    drop(guard);
                                    if let Err(error) = self.begin_timer_interrupt(
                                        core,
                                        request,
                                        outer_library,
                                        outer_name,
                                        hook_address,
                                    ) {
                                        return Ok(Step::Stop(EntryTraceTermination::RuntimeStop(
                                            format!("failed to begin timer callback: {error}"),
                                        )));
                                    }
                                    return Ok(Step::Next);
                                }
                            }
                        }
                        *self.next_api_index = self
                            .next_api_index
                            .checked_sub(1)
                            .context("runtime API index underflow after message yield")?;
                        // The message queue is empty and no idle messages
                        // (timers / paints) remain to synthesize — every
                        // WM_PAINT of this repaint cycle has been dispatched,
                        // so the coalesced publishes are complete. Emit one
                        // frame per full cycle (parent + children) instead of
                        // one per dispatch, which published child-less
                        // intermediate frames during a resize.
                        //
                        // Drain unconditionally — also while a guest callback
                        // is in flight. A modal dialog opened from a bridged
                        // WM_COMMAND (button click → guest WndProc →
                        // DialogBoxParam) runs its in-guest modal GetMessage
                        // loop INSIDE that callback; skipping the drain here
                        // leaves the dialog's painted frame (and the button's
                        // unpressed repaint) unpublished until the callback
                        // pops — the dialog never appears. The empty-queue
                        // quiescence IS the cycle-complete point regardless of
                        // callback nesting, and full-frame publishes make the
                        // emitted snapshot always coherent.
                        guard.present().drain_pending_publishes();
                        // The pull half of the repaint latch: republish every
                        // top-level whose content revision advanced since its
                        // last publish. A mutation that painted this cycle was
                        // already published by the drain (its surface buffer
                        // is now empty, so the publish no-ops); a mutation
                        // that produced no deferred publish still reaches the
                        // host here.
                        guard.present().reconcile_and_publish();
                        Ok(Step::Stop(EntryTraceTermination::WaitingForMessage))
                    }
                    Ok(WinApiControlSignal::GuestCallbackRequested { request }) => {
                        self.charged_api = self.charged_api.saturating_add(1);
                        drop(guard);
                        // Intern once per unique outer API name; every
                        // subsequent bridged message clones the cached Arc
                        // (refcount bump) instead of allocating a fresh Arc
                        // box + string copy per message.
                        let outer_library = self.intern_api_name(resolved.library.as_str());
                        let outer_name = self.intern_api_name(resolved.name.as_str());
                        self.events.push(EntryTraceEvent {
                            index: api_index,
                            library: Arc::clone(&outer_library),
                            name: Arc::clone(&outer_name),
                            fake_target_va: hook_address,
                            handled: true,
                            return_value: None,
                            return_address: None,
                        });
                        if let Err(error) = self.begin_guest_callback(
                            core,
                            request,
                            outer_library,
                            outer_name,
                            hook_address,
                        ) {
                            return Ok(Step::Stop(EntryTraceTermination::RuntimeStop(format!(
                                "failed to begin guest callback: {error}"
                            ))));
                        }
                        Ok(Step::Next)
                    }
                    Ok(WinApiControlSignal::EnumerationCallbackRequested {
                        request,
                        enumeration_id,
                    }) => {
                        self.charged_api = self.charged_api.saturating_add(1);
                        drop(guard);
                        let outer_library = self.intern_api_name(resolved.library.as_str());
                        let outer_name = self.intern_api_name(resolved.name.as_str());
                        self.events.push(EntryTraceEvent {
                            index: api_index,
                            library: Arc::clone(&outer_library),
                            name: Arc::clone(&outer_name),
                            fake_target_va: hook_address,
                            handled: true,
                            return_value: None,
                            return_address: None,
                        });
                        // The first item's frame is installed relative to the
                        // current RSP.
                        let dispatch_rsp = match core.with_locked(|engine, _| engine.read_rsp()) {
                            Ok(rsp) => rsp,
                            Err(error) => {
                                return Ok(Step::Stop(EntryTraceTermination::RuntimeStop(
                                    format!("failed to read RSP for enum callback: {error}"),
                                )));
                            }
                        };
                        if let Err(error) = self.begin_guest_enum_callback(
                            core,
                            request,
                            enumeration_id,
                            outer_library,
                            outer_name,
                            hook_address,
                            dispatch_rsp,
                        ) {
                            return Ok(Step::Stop(EntryTraceTermination::RuntimeStop(format!(
                                "failed to begin enum callback: {error}"
                            ))));
                        }
                        Ok(Step::Next)
                    }
                    Ok(WinApiControlSignal::InitOnceCallbackRequested { request }) => {
                        self.charged_api = self.charged_api.saturating_add(1);
                        drop(guard);
                        let outer_library = self.intern_api_name(resolved.library.as_str());
                        let outer_name = self.intern_api_name(resolved.name.as_str());
                        self.events.push(EntryTraceEvent {
                            index: api_index,
                            library: Arc::clone(&outer_library),
                            name: Arc::clone(&outer_name),
                            fake_target_va: hook_address,
                            handled: true,
                            return_value: None,
                            return_address: None,
                        });
                        if let Err(error) = self.begin_guest_init_once_callback(
                            core,
                            request,
                            outer_library,
                            outer_name,
                            hook_address,
                        ) {
                            return Ok(Step::Stop(EntryTraceTermination::RuntimeStop(format!(
                                "failed to begin InitOnce callback: {error}"
                            ))));
                        }
                        Ok(Step::Next)
                    }
                    Ok(WinApiControlSignal::MessageBoxBridgeRequested { request }) => Ok(self
                        .dispatch_native_bridge(
                            core,
                            guard,
                            |winapi_state| winapi_state.present().message_box_bridge.take(),
                            |bridge| {
                                bridge.map(|hook| {
                                    hook(&request.caption, &request.text, request.message_box_type)
                                })
                            },
                            |winapi_state, bridge, picked| {
                                winapi_state.present().message_box_bridge = bridge;
                                if let Some(pending) = winapi_state
                                    .window_state()
                                    .pending_native_message_box
                                    .as_mut()
                                {
                                    pending.pick = picked;
                                }
                            },
                        )),
                    Ok(WinApiControlSignal::TaskDialogBridgeRequested { request }) => Ok(
                        run_task_dialog_bridge(core, guard, self.primary_tid, &request),
                    ),
                    Ok(WinApiControlSignal::FileDialogBridgeRequested { request }) => Ok(
                        run_file_dialog_bridge(core, guard, self.primary_tid, &request),
                    ),
                    Ok(WinApiControlSignal::PrintJobBridgeRequested { request }) => {
                        // The request is moved in BY VALUE (the ~34 MB page
                        // canvases travel straight into the native pipeline —
                        // never cloned).
                        Ok(self.dispatch_native_bridge(
                            core,
                            guard,
                            |winapi_state| winapi_state.window_state().print_job_bridge.take(),
                            |bridge| bridge.map(|hook| hook(request)),
                            |winapi_state, bridge, succeeded| {
                                let window_state = winapi_state.window_state();
                                window_state.print_job_bridge = bridge;
                                if let Some(pending) =
                                    window_state.pending_native_print_job.as_mut()
                                {
                                    pending.success = succeeded;
                                }
                            },
                        ))
                    }
                    Ok(WinApiControlSignal::ChildProcessSpawnRequested {
                        host_path,
                        command_line,
                        environment,
                        current_directory,
                        inherited,
                        stdio,
                        create_suspended,
                    }) => {
                        // Shared with the worker policy (Chromium spawns its
                        // children from worker threads): the body drops the
                        // state lock around the child build and its host
                        // thread, then writes the result back into THIS
                        // caller's pending slot.
                        let caller_tid = guard.active_tid();
                        Ok(super::child_spawn::spawn_child_process(
                            core,
                            guard,
                            caller_tid,
                            super::child_spawn::ChildSpawnRequest {
                                host_path,
                                command_line,
                                environment,
                                current_directory,
                                inherited,
                                stdio,
                                create_suspended,
                            },
                        ))
                    }
                    Ok(WinApiControlSignal::CrossProcessDuplicateRequested {
                        source_pid,
                        source_handle,
                        target_pid,
                        desired_access,
                        inherit,
                        close_source,
                    }) => {
                        // `DuplicateHandle` with a source or target in another
                        // session: the handler holds THIS session's state lock,
                        // so the two-table copy happens in `session/xproc.rs`
                        // after the guard is dropped — one session lock at a
                        // time, which is what keeps a parent and a child that
                        // duplicate into each other from deadlocking.
                        let caller_tid = guard.active_tid();
                        Ok(super::xproc::complete_duplicate(
                            core,
                            guard,
                            caller_tid,
                            super::xproc::CrossDuplicate {
                                source_pid,
                                source_handle,
                                target_pid,
                                desired_access,
                                inherit,
                                close_source,
                            },
                        ))
                    }
                    Ok(WinApiControlSignal::CrossProcessMemoryRequested { target_pid, op }) => {
                        // `VirtualAllocEx` / `WriteProcessMemory` / … naming
                        // another session: the operation needs the TARGET's
                        // `GuestMemory`, and this handler holds THIS session's
                        // state lock, so `session/xproc.rs` runs it after the
                        // guard is dropped (the caller's engine for the
                        // caller's half, the target's memory for the other).
                        let caller_tid = guard.active_tid();
                        Ok(super::xproc::complete_memory(
                            core,
                            guard,
                            caller_tid,
                            super::xproc::CrossMemory { target_pid, op },
                        ))
                    }
                    Ok(WinApiControlSignal::HostPark { reason }) => {
                        // Per-thread engine: primary regs are already in
                        // `engine`; only persist thread bookkeeping for TLS
                        // tracking.
                        guard.save_active_thread();
                        // The guest is about to block on a wait — flush any
                        // coalesced publishes so the frame reaches the host
                        // before the park. Skipped while a guest callback is
                        // in flight (the callback owns the paint cycle).
                        if self.pending_callbacks.is_empty() {
                            guard.present().drain_pending_publishes();
                        }
                        Ok(Step::Park(reason))
                    }
                    Ok(WinApiControlSignal::ExitThread { code }) => {
                        // Flush pending publishes before the thread exits so
                        // the last painted frame is not lost.
                        if self.pending_callbacks.is_empty() {
                            guard.present().drain_pending_publishes();
                        }
                        Ok(Step::ExitThread(code))
                    }
                    Ok(WinApiControlSignal::UnhandledException { code }) => {
                        // A raise nobody handled ends the process with its
                        // code — Windows' default, there being no debugger and
                        // no top-level filter. One line carries the last host
                        // stops: the API that answered wrongly a few stops
                        // earlier is usually why the guest raised at all.
                        let recent = crate::api_ring::snapshot(core.soft_apis());
                        guard.scheduler().set_exit_code(code);
                        guard.scheduler().mark_process_dying();
                        guard.scheduler().broadcast_shutdown();
                        if self.pending_callbacks.is_empty() {
                            guard.present().drain_pending_publishes();
                        }
                        guard.flush_console();
                        guard.flush_files_at_exit(core.engine());
                        tracing::error!(
                            code = format_args!("{code:#x}"),
                            thread = guard.active_tid(),
                            last_apis = %recent.join(" <- "),
                            "unhandled exception ends the process"
                        );
                        Ok(Step::Stop(EntryTraceTermination::ExitProcess { code }))
                    }
                    Ok(WinApiControlSignal::TerminateProcess { code }) => {
                        // `TerminateProcess(GetCurrentProcess(), code)`: the
                        // guest asked to end the process and Windows does not
                        // resume it. Unlike `ExitProcess` there is NO `DllMain`
                        // detach — that is the documented difference between
                        // the two calls, and the reason this arm does not go
                        // through `dll_lifecycle::process_exiting`.
                        guard.scheduler().set_exit_code(code);
                        guard.scheduler().mark_process_dying();
                        guard.scheduler().broadcast_shutdown();
                        if self.pending_callbacks.is_empty() {
                            guard.present().drain_pending_publishes();
                        }
                        guard.flush_console();
                        guard.flush_files_at_exit(core.engine());
                        // The same one-line context the unhandled-exception arm
                        // carries: a process that ends itself through this call
                        // names its reason in the API that answered just before,
                        // and the caller RIP names the code that asked for it.
                        let recent = crate::api_ring::snapshot(core.soft_apis());
                        let caller_rip = core
                            .engine()
                            .read_rsp()
                            .ok()
                            .and_then(|rsp| {
                                let mut slot = [0_u8; 8];
                                core.engine()
                                    .mem_read(rsp, &mut slot)
                                    .ok()
                                    .map(|()| u64::from_le_bytes(slot))
                            })
                            .unwrap_or(0);
                        // The call site alone does not name the decision: a guest
                        // ends itself through one shared helper
                        // (`base::Process::TerminateCurrentProcessImmediately` in
                        // Chromium), so several different reasons share that RIP and
                        // only the frames above it tell them apart.
                        let backtrace =
                            wie_winapi::port::guest_backtrace(core.engine(), &guard, 16)
                                .into_iter()
                                .map(|(frame_rip, frame_rsp)| {
                                    format!(
                                        "{frame_rip:#x} ({}) rsp={frame_rsp:#x}",
                                        crate::thread_rips::va_symbol(&guard, frame_rip)
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join(" <- ");
                        tracing::warn!(
                            code = format_args!("{code:#x}"),
                            thread = guard.active_tid(),
                            caller_rip = format_args!("{caller_rip:#x}"),
                            backtrace = %backtrace,
                            last_apis = %recent.join(" <- "),
                            "TerminateProcess ends the process"
                        );
                        Ok(Step::Stop(EntryTraceTermination::ExitProcess { code }))
                    }
                    Err(error) => {
                        let api = format!(
                            "{}!{}: {error}",
                            resolved.library.as_str(),
                            resolved.name.as_str(),
                        );
                        // Surface the failure through tracing so a live run
                        // (console or GUI) shows WHY the session stopped — the
                        // guest-fault family (e.g. an unsupported UCRT export)
                        // is otherwise only visible in the entry-trace summary
                        // and headless reproductions.
                        tracing::error!(
                            api = %api,
                            rip = format_args!("{:#x}", hook_address),
                            "unsupported API (session will stop)"
                        );
                        self.events.push(EntryTraceEvent {
                            index: api_index,
                            library: resolved.library.clone().into(),
                            name: resolved.name.clone().into(),
                            fake_target_va: hook_address,
                            handled: false,
                            return_value: None,
                            return_address: None,
                        });
                        Ok(Step::Stop(EntryTraceTermination::UnsupportedApi(api)))
                    }
                }
            }
        }
    }
}

/// A run that reports success while a worker it created was killed by an invalid
/// guest access must not read as success.
///
/// This lives at the run boundary rather than in each caller because that is where
/// it was missed: `run_micro` masked the fault first, and `wie run --persistent` and
/// `wie run --console` kept exiting 0 on the same binary — `--console` never even
/// consulted the record, because it drives a session directly instead of going
/// through `trace.rs`. One rule, applied where every entry point converges.
///
/// The shape it defends: a faulted worker marks the process dying, but the guest
/// usually does not notice and reaches `ExitProcess(0)` anyway (`mt_contention
/// 4 64 40` did so in 12 of 14 faulting runs), so the guest's own success line is
/// **not** evidence that the run was clean. Only a would-be-successful exit is
/// rewritten — a guest that exits non-zero keeps its code, because the fault must
/// not mask the guest's verdict any more than the guest masks the fault.
///
/// `micro-exes/out/mt_worker_fault.exe` is the witness: its worker dies at
/// `0x7e5700000` and the primary still calls `ExitProcess(0)`.
fn mask_a_silent_worker_fault(termination: &mut EntryTraceTermination) {
    if !matches!(termination, EntryTraceTermination::ExitProcess { code: 0 }) {
        return;
    }
    let Some(detail) = crate::mt_runtime::worker_fault_first() else {
        return;
    };
    tracing::error!(
        target: "wiegui",
        "a guest worker died on an invalid guest memory access ({detail}); \
         the guest reached ExitProcess(0), which would have reported success"
    );
    *termination = EntryTraceTermination::RuntimeStop(format!(
        "a guest worker died on an invalid guest memory access ({detail}); \
         ExitProcess would have reported success"
    ));
}

impl super::RuntimeSession {
    /// Runs the guest until it yields, terminates, reaches an unsupported API,
    /// or processes `max_api` additional API calls.
    pub fn run_until_stop(&mut self, max_api: usize) -> Result<RuntimeRunSummary> {
        let primary_tid = self.process.primary_tid();
        let dll_main_return_va = wie_winapi::port::dll_main_return_trampoline_va();
        let static_dll_mains: Vec<StaticDllMain> = if self.entry_reached {
            Vec::new()
        } else {
            self.process.static_dll_mains().to_vec()
        };

        // Ceiling on API stops that did not charge toward `max_api` (noisy
        // fast-path returns): 50× the budget, at least a fixed 50k slack.
        const NOISY_API_FACTOR: usize = 50;
        const NOISY_API_SLACK: usize = 50_000;
        let max_noisy_api = max_api
            .saturating_mul(NOISY_API_FACTOR)
            .max(max_api.saturating_add(NOISY_API_SLACK));

        let mut events: Vec<EntryTraceEvent> = Vec::new();
        let mut termination = EntryTraceTermination::ApiLimit;

        // Painpoint 1 park state: the primary thread's wake inbox and the
        // accumulated idle-residency for this run segment (parked wall time).
        let inbox = self.primary_inbox();
        let mut park_residency_ns: u128 = 0;

        let mut hooks = SessionPumpHooks::new(
            self.entry_point_va.0,
            &mut self.entry_reached,
            &mut self.next_api_index,
            &mut self.no_hook_slices,
            &mut self.pending_callbacks,
            &mut self.outer_api_names,
            self.profile_enabled,
            &mut self.profile,
            &mut events,
            static_dll_mains,
            dll_main_return_va,
            primary_tid,
        );

        // Static-dependency DllMain(PROCESS_ATTACH) init phase: Windows calls
        // each static dep's DllMain in load order (dependencies first) BEFORE
        // the exe entry point. Skipped when the budget is zero (preparing
        // would push a return address nothing ever pops).
        if max_api > 0 {
            let mut core = QuantumCore::new(
                &mut *self.process.engine,
                &self.process.config,
                &self.process.shared_winapi,
                &self.process.shared_heap,
                primary_tid,
                &self.process.lock_wait_stats,
                &mut self.process.primary_link,
            )?;
            hooks.prepare_first_quantum(&mut core)?;
        }

        // Whether the last quantum ended on a plain stop. After a wait the
        // threadpool is always polled: the guest may be about to wait again.
        let mut busy = false;
        'outer: while hooks.charged_api < max_api {
            if hooks.noisy_api >= max_noisy_api {
                termination = EntryTraceTermination::ApiLimit;
                break;
            }

            // Profiling Ctrl+C stop: with `WIE_RUNTIME_PROFILE` armed, a
            // SIGINT ends the whole session here instead of reaching the
            // guest as a key event. Checked at the top of every iteration so
            // responsiveness is bounded by one quantum/API-stop boundary;
            // gate-off cost is a single cached-bool load (no env access in
            // this hot loop).
            if wie_winapi::port::take_ctrlc_for_profile_stop() {
                termination = EntryTraceTermination::HostInterrupt;
                break 'outer;
            }

            // Host-initiated stop: the presenter is closing the run (app/window
            // quit). Same boundary and same unwind as the profiling Ctrl+C, but
            // NOT gated on a diagnostics knob — a quit must work on a plain run,
            // and it must unwind *inside* the pump, because a CPU-busy guest
            // never returns to its message loop for the GUI loop to notice a
            // between-quanta flag. `HostInterrupt` is the right termination: the
            // document's meaning is "the HOST stopped the session", not "a guest
            // exit code".
            // A termination signal: every session (in-process children too)
            // stops here, so none can be relied on to consume a one-shot flag.
            if wie_winapi::port::terminating() {
                termination = EntryTraceTermination::HostInterrupt;
                break 'outer;
            }

            if wie_winapi::port::take_host_stop() {
                tracing::info!(target: "wiegui", "host stop requested; unwinding the session");
                termination = EntryTraceTermination::HostInterrupt;
                break 'outer;
            }

            // Headless capture: stop once the armed number of frames has been
            // published (default 1). Armed per session (a global would also
            // stop in-process children, which read any non-ExitProcess
            // termination as a failure), checked at the same boundary as a
            // host stop — the publish happens inside a quantum, so a
            // GUI-loop-level flag would miss it on a guest that runs for
            // minutes between quanta (Audacity does). The count is the
            // channel's publish counter, so the stop lands at the first
            // quantum boundary at which the target is reached — a guest
            // publishing several frames per quantum overshoots it.
            // `WaitingForMessage` is the capture-point termination: the GUI
            // loop hands control back at it and the caller takes the frame.
            let frame_stop_target = self
                .process
                .frame_stop_target
                .load(std::sync::atomic::Ordering::Relaxed);
            if frame_stop_target != 0 {
                let published = self.process.with_winapi_ref(|state| {
                    state
                        .try_present()
                        .is_some_and(|p| p.channel_arc().published_frames() >= frame_stop_target)
                });
                if published {
                    termination = EntryTraceTermination::WaitingForMessage;
                    break 'outer;
                }
            }

            // Start any CreateThread workers before the next quantum.
            if std::mem::take(&mut busy) {
                self.process.drain_spawns_if_due()?;
            } else {
                self.process.drain_spawns()?;
            }

            // Host-map reclamation (VM backend only; a no-op elsewhere). It
            // used to run inside `dispatch`, under the WinAPI state lock; it
            // needs none of that state, only the engine and its own memory
            // write lock, and the engine rate-limits it to one pass a second.
            // This boundary is outside the lock and is reached by every way a
            // quantum ends — a plain `Next`, a park, a message-loop yield — so
            // an idle guest still gets its pass.
            let _ = self.process.engine.mem_reclaim_host_maps();

            // One shared quantum — activate → run → resolve → dispatch →
            // park/finish decision. The primary-only hooks (DllMain phase,
            // callbacks, bridges, journaling) live in `hooks`; the core owns
            // the lock ordering, active-TID rules, and instruction budget.
            // The core is scoped so its engine borrow drops before the park
            // arm touches `self.process` again.
            let step = {
                let mut core = QuantumCore::new(
                    &mut *self.process.engine,
                    &self.process.config,
                    &self.process.shared_winapi,
                    &self.process.shared_heap,
                    primary_tid,
                    &self.process.lock_wait_stats,
                    &mut self.process.primary_link,
                )?;
                core.step(&mut hooks)?
            };

            match step {
                Step::Next | Step::PureCompute => busy = true,
                Step::Stop(term) => {
                    termination = term;
                    break 'outer;
                }
                Step::ExitThread(code) => {
                    // Primary ExitThread ≈ ExitProcess for the session.
                    termination = EntryTraceTermination::ExitProcess { code };
                    break 'outer;
                }
                Step::Park(reason) => {
                    let _wait = wie_cpu::activity::enter(crate::quantum::waiting_for(&reason));
                    // Under vCPU pressure the primary lends its vCPU while it
                    // blocks, as a worker does (`mt_runtime`'s park arm).
                    crate::quantum::release_before_park(&mut *self.process.engine, &reason);
                    if crate::knobs::mt_debug() {
                        match reason {
                            HostParkReason::WaitObject { handle, timeout_ms } => {
                                tracing::error!(
                                    "[mt] primary park WaitObject handle={handle:#x} timeout={timeout_ms:#x}"
                                );
                            }
                            HostParkReason::PthreadWait => {
                                tracing::error!("[mt] primary park PthreadWait");
                            }
                            HostParkReason::WaitMultiple => {
                                tracing::error!("[mt] primary park WaitMultiple");
                            }
                            HostParkReason::MsgWaitMultiple => {
                                tracing::error!("[mt] primary park MsgWaitMultiple");
                            }
                            HostParkReason::Sleep { milliseconds } => {
                                tracing::error!("[mt] primary park Sleep {milliseconds}ms");
                            }
                            HostParkReason::VBlank => {
                                tracing::error!("[mt] primary park VBlank");
                            }
                            HostParkReason::WaitOnAddress { timeout_ms, .. } => {
                                tracing::error!("[mt] primary park WaitOnAddress {timeout_ms}ms");
                            }
                            HostParkReason::CriticalSection { .. }
                            | HostParkReason::ConditionVariable { .. } => {}
                        }
                    }
                    match reason {
                        HostParkReason::CriticalSection { cs } => {
                            // Clone queue under lock, park **without** process
                            // locks so the CS owner can Leave and wake us.
                            let t0 = Instant::now();
                            let queue = self.process.with_mut(|_, winapi_state| {
                                wie_winapi::port::resolve_cs_queue(winapi_state, cs)
                            });
                            crate::quantum::park_on_lock_queue(&mut *self.process.engine, &queue);
                            park_residency_ns =
                                park_residency_ns.saturating_add(t0.elapsed().as_nanos());
                            // Retry Enter: per-thread engine keeps primary
                            // regs; only restore TLS.
                            self.process.with_mut(|_eng, winapi_state| {
                                winapi_state.activate_thread(primary_tid);
                            });
                            wie_winapi::port::bind_current_tid(primary_tid);
                            // Do not charge API index again — undo increment.
                            *hooks.next_api_index = hooks.next_api_index.saturating_sub(1);
                        }
                        HostParkReason::ConditionVariable {
                            cv,
                            ticket,
                            timeout_ms,
                        } => {
                            drop(self.process.drain_spawns());
                            let t0 = Instant::now();
                            let queue = self
                                .process
                                .with_mut(|_, winapi_state| winapi_state.scheduler().cv_queue(cv));
                            let woken = queue.wait(
                                ticket,
                                timeout_ms,
                                crate::quantum::PARK_WAKE_CAP,
                                || {
                                    drop(self.process.drain_spawns());
                                    self.process.with_winapi_ref(winapi_is_dying)
                                },
                            );
                            park_residency_ns =
                                park_residency_ns.saturating_add(t0.elapsed().as_nanos());
                            self.process.with_mut(|_, winapi_state| {
                                winapi_state.scheduler().finish_cv_park(primary_tid, woken);
                                winapi_state.activate_thread(primary_tid);
                            });
                            wie_winapi::port::bind_current_tid(primary_tid);
                            *hooks.next_api_index = hooks.next_api_index.saturating_sub(1);
                        }
                        HostParkReason::WaitObject { handle, timeout_ms } => {
                            // Detach waitable object, wait **outside** process
                            // locks so workers can ExitThread / SetEvent /
                            // CreateThread.
                            drop(self.process.drain_spawns());
                            let target = self.process.with_mut(|_, winapi_state| {
                                wie_winapi::port::resolve_wait_target(winapi_state, handle)
                            });
                            // Event-driven infinite wait (Painpoint 1):
                            // register on the object's waiter registry FIRST,
                            // then block on the inbox — a signal from any
                            // peer thread delivers a token instead of the old
                            // 50 ms poll slices. Tokens are hints; every wake
                            // re-checks the object state. The 50 ms cap only
                            // bounds `process_dying` / spawn-drain latency.
                            let t0 = Instant::now();
                            // Set when the park was cut short by a due WINMM
                            // timer: the wait result must NOT be written (the
                            // fake API stop re-executes — the same idempotent
                            // re-entry the CS park uses) and the quantum
                            // boundary dispatches the timer.
                            let mut timer_wake = false;
                            let result = match target {
                                Some(target) => {
                                    if timeout_ms == wie_winapi::port::INFINITE {
                                        target.enter_wait(&inbox);
                                        let mut result = wie_winapi::port::WAIT_FAILED;
                                        loop {
                                            if target.try_wait() {
                                                result = wie_winapi::port::WAIT_OBJECT_0;
                                                break;
                                            }
                                            drop(self.process.drain_spawns());
                                            let dying =
                                                self.process.with_winapi_ref(winapi_is_dying);
                                            if dying {
                                                break;
                                            }
                                            // Timer-resolution lane: bound the
                                            // wait by the next due WINMM
                                            // timer (clamped by any
                                            // timeBeginPeriod request, max
                                            // 50 ms liveness). When one is
                                            // due, leave the park WITHOUT
                                            // writing a wait result — the API
                                            // stop re-executes, the quantum
                                            // boundary dispatches the timer,
                                            // and the handler re-parks.
                                            let now = u32::try_from(
                                                wie_winapi::port::tick_count_32()
                                                    & u64::from(u32::MAX),
                                            )
                                            .unwrap_or(0);
                                            let bound = {
                                                let next =
                                                    self.process.with_winapi_ref(|winapi_state| {
                                                        winapi_state
                                                            .winmm_ref()
                                                            .and_then(|w| w.next_due_in_ms(now))
                                                    });
                                                let period =
                                                    self.process.with_winapi_ref(|winapi_state| {
                                                        winapi_state
                                                            .winmm_ref()
                                                            .map_or(0, |w| w.timer_period_ms())
                                                    });
                                                let base = next.unwrap_or(50);
                                                base.min(if period > 0 { period } else { 50 })
                                                    .max(1)
                                            };
                                            crate::quantum::release_before_park(
                                                &mut *self.process.engine,
                                                &reason,
                                            );
                                            let _ = inbox.wait_bounded(
                                                None,
                                                std::time::Duration::from_millis(u64::from(bound)),
                                            );
                                            let due =
                                                self.process.with_winapi_ref(|winapi_state| {
                                                    let now2 = u32::try_from(
                                                        wie_winapi::port::tick_count_32()
                                                            & u64::from(u32::MAX),
                                                    )
                                                    .unwrap_or(0);
                                                    winapi_state
                                                        .winmm_ref()
                                                        .is_some_and(|w| w.peek_due(now2))
                                                });
                                            // A pending Ctrl+C / host stop leaves the
                                            // park the same way, so the pump's
                                            // boundary check can take it; an
                                            // infinite wait would otherwise hold
                                            // the session forever.
                                            if due || wie_winapi::port::session_stop_pending() {
                                                timer_wake = true;
                                                break;
                                            }
                                        }
                                        target.exit_wait(&inbox);
                                        result
                                    } else {
                                        // A bounded park is sliced for the same
                                        // reason the infinite one is: the drain
                                        // is where the session polls the
                                        // threadpool, so one blocking wait would
                                        // hold every armed threadpool wait in
                                        // the process for its whole timeout.
                                        let mut remaining = timeout_ms;
                                        loop {
                                            let slice = remaining.min(50);
                                            let bounded = target.wait(slice);
                                            if bounded != wie_winapi::port::WAIT_TIMEOUT {
                                                break bounded;
                                            }
                                            drop(self.process.drain_spawns());
                                            remaining = remaining.saturating_sub(slice);
                                            if remaining == 0 {
                                                break bounded;
                                            }
                                            if park_is_over(&self.process) {
                                                break wie_winapi::port::WAIT_FAILED;
                                            }
                                        }
                                    }
                                }
                                None => wie_winapi::port::WAIT_FAILED,
                            };
                            park_residency_ns =
                                park_residency_ns.saturating_add(t0.elapsed().as_nanos());
                            if !timer_wake {
                                if let Some(term) =
                                    reclaim_parked_vcpu(&mut self.process, primary_tid)
                                {
                                    termination = term;
                                    break 'outer;
                                }
                                self.process.with_mut(|eng, winapi_state| {
                                    winapi_state.activate_thread(primary_tid);
                                    wie_winapi::port::bind_current_tid(primary_tid);
                                    let _ =
                                        eng.return_from_win64_api(u64::from(result)).map_err(|e| {
                                            tracing::error!(
                                                "guest stack corrupted on wait park: {e}"
                                            )
                                        });
                                });
                                hooks.charged_api = hooks.charged_api.saturating_add(1);
                            }
                        }
                        HostParkReason::PthreadWait => {
                            // Event-driven pthread park (Painpoint 1): the
                            // handler queued a park (wake queue + observed
                            // sequence + bounded slice). Block on it until the
                            // queue's sequence moves (its registry delivers
                            // tokens), the slice expires, or the process starts
                            // dying — then re-enter the idempotent handler.
                            // Shared with the worker park path
                            // (`crate::quantum::park_on_queued_wake`).
                            let t0 = Instant::now();
                            let winapi = self.process.winapi_arc();
                            let stats = Arc::clone(&self.process.lock_wait_stats);
                            crate::quantum::park_on_queued_wake(
                                &winapi,
                                &stats,
                                primary_tid,
                                crate::quantum::PARK_WAKE_CAP,
                                &mut || drop(self.process.drain_spawns()),
                            );
                            park_residency_ns =
                                park_residency_ns.saturating_add(t0.elapsed().as_nanos());
                        }
                        HostParkReason::Sleep { .. } | HostParkReason::VBlank => {
                            // A guest `Sleep` used to sleep INSIDE its handler,
                            // i.e. with the shared state lock held, so the
                            // presenter and every input handler waited out the
                            // whole sleep. Park here instead, with no process
                            // lock held, then complete the call: `Sleep` has no
                            // post-wait state to re-read, so there is nothing to
                            // re-enter (unlike the wait/retry reasons).
                            let t0 = Instant::now();
                            // Pending CreateThread workers start before the
                            // park, not after it: sleep is the guest giving up
                            // the CPU, so a spawn waiting on it may as well run.
                            drop(self.process.drain_spawns());
                            // A host stop or termination signal cuts the sleep
                            // short so the pump's boundary check can take it;
                            // `Sleep(INFINITE)` would otherwise hold it forever.
                            crate::quantum::sleep_unless(crate::quantum::sleep_of(&reason), || {
                                wie_winapi::port::session_stop_pending()
                                    || self.process.with_winapi_ref(winapi_is_dying)
                            });
                            park_residency_ns =
                                park_residency_ns.saturating_add(t0.elapsed().as_nanos());
                            if let Some(term) = reclaim_parked_vcpu(&mut self.process, primary_tid)
                            {
                                termination = term;
                                break 'outer;
                            }
                            self.process.with_mut(|eng, winapi_state| {
                                winapi_state.activate_thread(primary_tid);
                                wie_winapi::port::bind_current_tid(primary_tid);
                                let _ = eng.return_from_win64_api(0).map_err(|e| {
                                    tracing::error!("guest stack corrupted on sleep park: {e}")
                                });
                            });
                            // The in-handler path billed this stop as noisy
                            // (Sleep's trait); keep the run-loop budget honest
                            // so a guest that only sleeps still terminates.
                            hooks.noisy_api = hooks.noisy_api.saturating_add(1);
                        }
                        HostParkReason::WaitOnAddress {
                            timeout_ms,
                            nt_status,
                        } => {
                            let t0 = Instant::now();
                            drop(self.process.drain_spawns());
                            let winapi = self.process.winapi_arc();
                            let stats = Arc::clone(&self.process.lock_wait_stats);
                            let result = crate::quantum::park_on_address(
                                &winapi,
                                &stats,
                                primary_tid,
                                (timeout_ms, nt_status),
                                crate::quantum::PARK_WAKE_CAP,
                                || {
                                    crate::quantum::release_before_park(
                                        &mut *self.process.engine,
                                        &reason,
                                    );
                                    drop(self.process.drain_spawns());
                                    wie_winapi::port::session_stop_pending()
                                        || self.process.with_winapi_ref(winapi_is_dying)
                                },
                            );
                            park_residency_ns =
                                park_residency_ns.saturating_add(t0.elapsed().as_nanos());
                            if let Some(term) = reclaim_parked_vcpu(&mut self.process, primary_tid)
                            {
                                termination = term;
                                break 'outer;
                            }
                            self.process.with_mut(|eng, winapi_state| {
                                winapi_state.activate_thread(primary_tid);
                                wie_winapi::port::bind_current_tid(primary_tid);
                                let _ = eng.return_from_win64_api(u64::from(result)).map_err(|e| {
                                    tracing::error!(
                                        "guest stack corrupted on wait-on-address park: {e}"
                                    )
                                });
                            });
                            // Billed noisy like the Sleep park: a guest that
                            // only waits still terminates.
                            hooks.noisy_api = hooks.noisy_api.saturating_add(1);
                        }
                        HostParkReason::WaitMultiple => {
                            drop(self.process.drain_spawns());
                            let req = self.process.with_mut(|_, winapi_state| {
                                winapi_state.scheduler().take_multi_wait(primary_tid)
                            });
                            let t0 = Instant::now();
                            let result = match req {
                                Some(req) => {
                                    let targets = self.process.with_mut(|_, winapi_state| {
                                        winapi_state.wait_targets(&req.handles)
                                    });
                                    match targets {
                                        Some(targets) => {
                                            if req.timeout_ms == wie_winapi::port::INFINITE {
                                                // Event-driven multi-wait:
                                                // register on EVERY target's
                                                // waiter registry, then
                                                // re-check on each token.
                                                for target in &targets {
                                                    target.enter_wait(&inbox);
                                                }
                                                let mut result = wie_winapi::port::WAIT_FAILED;
                                                loop {
                                                    if let Some(code) =
                                                        wie_winapi::port::wait_multiple_step(
                                                            &targets,
                                                            req.wait_all,
                                                        )
                                                    {
                                                        result = code;
                                                        break;
                                                    }
                                                    drop(self.process.drain_spawns());
                                                    if park_is_over(&self.process) {
                                                        break;
                                                    }
                                                    crate::quantum::release_before_park(
                                                        &mut *self.process.engine,
                                                        &reason,
                                                    );
                                                    // INFINITE wait: no deadline,
                                                    // tokens + 50 ms liveness cap.
                                                    inbox.wait_bounded(
                                                        None,
                                                        std::time::Duration::from_millis(50),
                                                    );
                                                }
                                                for target in &targets {
                                                    target.exit_wait(&inbox);
                                                }
                                                result
                                            } else {
                                                // Sliced like the bounded
                                                // single wait above.
                                                let mut remaining = req.timeout_ms;
                                                loop {
                                                    let slice = remaining.min(50);
                                                    let bounded = wie_winapi::port::wait_multiple(
                                                        &targets,
                                                        req.wait_all,
                                                        slice,
                                                    );
                                                    if bounded != wie_winapi::port::WAIT_TIMEOUT {
                                                        break bounded;
                                                    }
                                                    drop(self.process.drain_spawns());
                                                    remaining = remaining.saturating_sub(slice);
                                                    if remaining == 0 {
                                                        break bounded;
                                                    }
                                                    if park_is_over(&self.process) {
                                                        break wie_winapi::port::WAIT_FAILED;
                                                    }
                                                }
                                            }
                                        }
                                        None => wie_winapi::port::WAIT_FAILED,
                                    }
                                }
                                None => wie_winapi::port::WAIT_FAILED,
                            };
                            park_residency_ns =
                                park_residency_ns.saturating_add(t0.elapsed().as_nanos());
                            if let Some(term) = reclaim_parked_vcpu(&mut self.process, primary_tid)
                            {
                                termination = term;
                                break 'outer;
                            }
                            self.process.with_mut(|eng, winapi_state| {
                                winapi_state.activate_thread(primary_tid);
                                wie_winapi::port::bind_current_tid(primary_tid);
                                let _ = eng.return_from_win64_api(u64::from(result)).map_err(|e| {
                                    tracing::error!("guest stack corrupted on wait park: {e}")
                                });
                            });
                            hooks.charged_api = hooks.charged_api.saturating_add(1);
                        }
                        HostParkReason::MsgWaitMultiple => {
                            // Same re-check loop as the worker arm: handles,
                            // then message availability for the primary, then
                            // the deadline. The guest session runs on its own
                            // host thread here, so the blocking slices do NOT
                            // starve host input: the winit/AppKit loop lives
                            // on the main thread and `GuestHandle::post_message`
                            // locks only the queue mutex and broadcasts a
                            // `MessagePosted` wake token into this inbox.
                            drop(self.process.drain_spawns());
                            let req = self.process.with_mut(|_, winapi_state| {
                                winapi_state.scheduler().take_msg_wait(primary_tid)
                            });
                            let t0 = Instant::now();
                            let result = match req {
                                Some(req) => {
                                    let targets = self.process.with_mut(|_, winapi_state| {
                                        winapi_state.wait_targets(&req.handles)
                                    });
                                    match targets {
                                        Some(targets) => {
                                            for target in &targets {
                                                target.enter_wait(&inbox);
                                            }
                                            let deadline = (req.timeout_ms
                                                != wie_winapi::port::INFINITE)
                                                .then(|| {
                                                    std::time::Instant::now()
                                                        .checked_add(
                                                            std::time::Duration::from_millis(
                                                                u64::from(req.timeout_ms),
                                                            ),
                                                        )
                                                        .unwrap_or_else(std::time::Instant::now)
                                                });
                                            let message_ready = u32::try_from(
                                                u64::from(wie_winapi::port::WAIT_OBJECT_0)
                                                    + req.handles.len() as u64,
                                            )
                                            .unwrap_or(wie_winapi::port::WAIT_FAILED);
                                            let mut result = wie_winapi::port::WAIT_FAILED;
                                            loop {
                                                if !targets.is_empty()
                                                    && let Some(code) =
                                                        wie_winapi::port::wait_multiple_step(
                                                            &targets,
                                                            req.wait_all,
                                                        )
                                                {
                                                    result = code;
                                                    break;
                                                }
                                                let has_message =
                                                    self.process.with_winapi_ref(|winapi_state| {
                                                        winapi_state
                                                            .thread_has_pending_message(primary_tid)
                                                    });
                                                if has_message {
                                                    result = message_ready;
                                                    break;
                                                }
                                                if deadline
                                                    .is_some_and(|d| std::time::Instant::now() >= d)
                                                {
                                                    result = wie_winapi::port::WAIT_TIMEOUT;
                                                    break;
                                                }
                                                drop(self.process.drain_spawns());
                                                let dying =
                                                    self.process.with_winapi_ref(winapi_is_dying);
                                                if dying {
                                                    break;
                                                }
                                                if wie_winapi::port::session_stop_pending() {
                                                    // A profiling Ctrl+C / host
                                                    // stop: return so the pump
                                                    // loop's boundary check
                                                    // takes it instead of
                                                    // parking through it.
                                                    break;
                                                }
                                                let timer_bound =
                                                    self.process.with_winapi_ref(|winapi_state| {
                                                        winapi_state
                                                            .next_message_timer_deadline(
                                                                primary_tid,
                                                            )
                                                            .map(|d| {
                                                                d.saturating_duration_since(
                                                                    std::time::Instant::now(),
                                                                )
                                                            })
                                                    });
                                                let slice = timer_bound.unwrap_or(
                                                    std::time::Duration::from_millis(50),
                                                );
                                                crate::quantum::release_before_park(
                                                    &mut *self.process.engine,
                                                    &reason,
                                                );
                                                inbox.wait_bounded(deadline, slice);
                                            }
                                            for target in &targets {
                                                target.exit_wait(&inbox);
                                            }
                                            result
                                        }
                                        None => wie_winapi::port::WAIT_FAILED,
                                    }
                                }
                                None => wie_winapi::port::WAIT_FAILED,
                            };
                            park_residency_ns =
                                park_residency_ns.saturating_add(t0.elapsed().as_nanos());
                            if let Some(term) = reclaim_parked_vcpu(&mut self.process, primary_tid)
                            {
                                termination = term;
                                break 'outer;
                            }
                            self.process.with_mut(|eng, winapi_state| {
                                winapi_state.activate_thread(primary_tid);
                                wie_winapi::port::bind_current_tid(primary_tid);
                                let _ = eng.return_from_win64_api(u64::from(result)).map_err(|e| {
                                    tracing::error!("guest stack corrupted on msg-wait park: {e}")
                                });
                            });
                            hooks.charged_api = hooks.charged_api.saturating_add(1);
                        }
                    }
                    // Re-entry arms (CS, condvar, pthread wait, a timer-cut
                    // wait) resume guest code by re-executing the API stop:
                    // their vCPU must be back before the next `core.step`.
                    // The return arms already reclaimed inside the arm, so
                    // this is an instant no-op for them.
                    if let Some(term) = reclaim_parked_vcpu(&mut self.process, primary_tid) {
                        termination = term;
                        break 'outer;
                    }
                }
            }
        }

        let charged_api = hooks.charged_api;
        drop(hooks);

        // Fold this segment's parked wall time into the idle-residency
        // counter (Painpoint 1). The hooks borrow owns `profile` during the
        // loop; only after dropping it can we write.
        if self.profile_enabled {
            self.profile.add_idle_residency_ns(park_residency_ns);
        }

        // A termination signal ends the host process once every session has
        // flushed: write this one's views and buffered files now, wait for the
        // others, then die by the signal itself.
        if wie_winapi::port::terminating() {
            self.process
                .with_mut(|engine, state| state.flush_files_at_exit(engine));
            self.live.release();
            wie_winapi::port::wait_for_sessions_flushed(TERMINATION_FLUSH_WAIT);
            wie_winapi::port::finish_termination();
        }

        // Terminal session stops (guest exit / host interrupt / diagnostics)
        // wake every inbox-parked thread: teardown is explicit.
        if matches!(
            termination,
            EntryTraceTermination::ExitProcess { .. }
                | EntryTraceTermination::RuntimeStop(_)
                | EntryTraceTermination::UnsupportedApi(_)
                | EntryTraceTermination::HostInterrupt
        ) {
            self.wake_hub.broadcast(wie_winapi::port::Wake::Shutdown);
        }

        // Per-frame timing sample — sync present accumulators into the
        // profile and log host-stop / instruction deltas on publish. Locks
        // are dropped; only active when `WIE_RUNTIME_PROFILE` (or
        // `enable_frame_timing`) is set.
        if self.profile_enabled {
            self.sample_frame_timing();
        }

        // Join workers if process exited.
        if matches!(termination, EntryTraceTermination::ExitProcess { .. }) {
            self.process.join_workers();
            // Killed from outside, so no guest exit path flushed: what the
            // guest wrote is in its files even so.
            self.process.with_mut(|engine, state| {
                if state.scheduler().killed_with().is_some() {
                    state.flush_console();
                    state.flush_files_at_exit(engine);
                }
            });
        }

        mask_a_silent_worker_fault(&mut termination);

        let (final_rip, final_rsp, pid) = self.process.with_mut(|eng, state| {
            Ok::<_, anyhow::Error>((
                eng.read_rip().context("failed to read final runtime RIP")?,
                eng.read_rsp().context("failed to read final runtime RSP")?,
                state.process.process_id,
            ))
        })?;

        match &termination {
            EntryTraceTermination::ExitProcess { code } => {
                // The pid, because `run_until_stop` drives child sessions too:
                // without it a child's exit is indistinguishable from the
                // process the run was asked to start, and a Chromium child that
                // ends itself reads as "the app exited 0".
                tracing::info!(target: "wiegui", pid, code = *code, "guest exited");
            }
            EntryTraceTermination::ApiLimit => {
                tracing::warn!(target: "wiegui", "API stop limit hit");
            }
            EntryTraceTermination::WaitingForMessage => {
                // Log only meaningful idle transitions: the first idle, or a
                // re-idle after the guest ran (charged API stops) — not the
                // 50 ms poll-loop re-entry with an empty queue.
                if !self.was_waiting_for_message || charged_api > 0 {
                    tracing::debug!(target: "wiegui", "guest went idle waiting for messages");
                }
                self.was_waiting_for_message = true;
            }
            _ => {
                self.was_waiting_for_message = false;
            }
        }

        Ok(RuntimeRunSummary {
            events,
            termination,
            final_rip,
            final_rsp,
        })
    }
}

/// Run one native panel for guest thread `tid` with the state lock dropped.
///
/// See `PrimaryPolicy::dispatch_native_bridge` for the contract.
fn run_native_bridge<B, P>(
    core: &mut QuantumCore<'_>,
    mut guard: OrderedState<'_>,
    tid: u32,
    take_bridge: impl FnOnce(&mut WinApiState) -> Option<B>,
    invoke: impl FnOnce(Option<&B>) -> P,
    finish: impl FnOnce(&mut WinApiState, Option<B>, P),
) -> Step {
    let bridge = take_bridge(&mut guard);
    drop(guard);
    let outcome = invoke(bridge.as_ref());
    core.with_locked(|_, winapi_state| {
        if winapi_state.active_tid() != tid {
            winapi_state.activate_thread(tid);
        }
        wie_winapi::port::bind_current_tid(tid);
        finish(winapi_state, bridge, outcome);
    });
    Step::Next
}

/// Show the `TaskDialogIndirect` alert for guest thread `tid`; for workers too,
/// like [`run_file_dialog_bridge`].
pub(crate) fn run_task_dialog_bridge(
    core: &mut QuantumCore<'_>,
    guard: OrderedState<'_>,
    tid: u32,
    request: &wie_winapi::port::TaskDialogRequest,
) -> Step {
    run_native_bridge(
        core,
        guard,
        tid,
        |winapi_state| winapi_state.present().task_dialog_bridge.take(),
        |bridge| bridge.map(|hook| hook(request)),
        |winapi_state, bridge, picked| {
            winapi_state.present().task_dialog_bridge = bridge;
            if let Some(pending) = winapi_state.window_state().pending_task_dialog.as_mut() {
                pending.pick = picked;
            }
        },
    )
}

/// Show the open/save panel for guest thread `tid`.
///
/// The request is plain data (paths, a name, filters); the pick comes back
/// through the pending record the handler left behind, exactly like the
/// MessageBox alert's chosen id. Workers come here too: Chromium opens its file
/// dialogs from a thread of their own.
pub(crate) fn run_file_dialog_bridge(
    core: &mut QuantumCore<'_>,
    guard: OrderedState<'_>,
    tid: u32,
    request: &wie_winapi::port::FileDialogRequest,
) -> Step {
    run_native_bridge(
        core,
        guard,
        tid,
        |winapi_state| winapi_state.present().file_dialog_bridge.take(),
        |bridge| bridge.and_then(|hook| hook(request)),
        |winapi_state, bridge, picked| {
            winapi_state.present().file_dialog_bridge = bridge;
            if let Some(pending) = winapi_state
                .window_state()
                .pending_native_file_dialog
                .as_mut()
            {
                pending.pick = picked;
            }
        },
    )
}
