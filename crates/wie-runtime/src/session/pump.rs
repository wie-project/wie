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

use crate::mt_runtime::{OrderedState, ThreadStarter};
use std::time::{Duration, Instant};

/// How long a session that flushed for a termination signal waits for its
/// in-process peers; the signal watcher's own deadline bounds the whole exit.
const TERMINATION_FLUSH_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
use wie_cpu::{CpuEngine, CpuError};
use wie_winapi::port::{
    Attend, DLL_PROCESS_ATTACH, DueTimer, DueTimerKind, GuestCallbackRequest, HostParkReason,
    InitOnceCallbackRequest, OuterReturn, StaticDllMain, WaveOutCallbackKind, WinApiControlSignal,
    WinApiState, earliest, prepare_dll_main_call,
};

/// When the next WINMM timer or finished wave buffer is due.
pub(super) fn winmm_due(state: &WinApiState) -> Option<Instant> {
    let winmm = state.winmm_ref()?;
    let tick = u32::try_from(wie_winapi::port::tick_count_32() & u64::from(u32::MAX)).ok()?;
    let now = Instant::now();
    if winmm.peek_due(tick) {
        return Some(now);
    }
    let left = winmm.next_due_in_ms(tick)?;
    Some(now + Duration::from_millis(u64::from(left)))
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
    /// Stop once this many API calls are charged.
    max_api: usize,
    /// The same for the noisy ones.
    max_noisy_api: usize,
    /// Starts the threads of the process and runs its threadpool.
    starter: Arc<ThreadStarter>,
    /// When the threadpool was last served.
    served_at: Option<Instant>,
    /// See [`crate::mt_runtime::ProcessResources::frame_stop_target`].
    frame_stop_target: u64,
    /// Time spent in waits, for the profile.
    waited_ns: u128,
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
        engine: &mut dyn CpuEngine,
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
                wie_winapi::port::finish_wave_buffer(engine, guard.winmm(), &due);
                // Re-query the device record: the due timer's callback_va is
                // the `dwCallback` the device was opened with, but the
                // *delivery* depends on its callback kind.
                let callback_kind = guard
                    .winmm()
                    .wave_out_record(due.handle)
                    .map(|(_, _, _, kind)| WaveOutCallbackKind::from_fdw_open(kind))
                    .unwrap_or(WaveOutCallbackKind::Null);
                match callback_kind {
                    WaveOutCallbackKind::Function => {
                        Ok(Some(GuestCallbackRequest::wave_done(&due)))
                    }
                    WaveOutCallbackKind::Window => {
                        // The callback HWND is a fake handle with no window
                        // record, so the message lands on the calling
                        // thread's queue — the one running this pump.
                        let tid = guard.current_tid();
                        guard.lock_message_queue().push_to(
                            tid,
                            wie_winapi::port::Hwnd::from(due.callback_va),
                            due.wave_message(),
                            due.handle,
                            due.header_va,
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
        max_api: usize,
        max_noisy_api: usize,
        starter: Arc<ThreadStarter>,
        frame_stop_target: u64,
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
            max_api,
            max_noisy_api,
            starter,
            served_at: None,
            frame_stop_target,
            waited_ns: 0,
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
                enumeration_id,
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
        // the outer API. One-shot callers (WndProc dispatch, an
        // `INIT_ONCE_FN`) are not enumerations and always fall through to
        // completion.
        if let CallbackKind::Enumeration {
            id: enumeration_id, ..
        } = pending.kind
        {
            let next = core.with_locked(|engine, winapi_state| {
                wie_winapi::port::continue_enumeration(
                    engine,
                    winapi_state,
                    enumeration_id,
                    lresult,
                )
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

    /// The checks that end a run, and the housekeeping of the process.
    fn between_quanta(&mut self, core: &mut QuantumCore<'_>, busy: bool) -> Result<Option<Step>> {
        /// The resolution of a Windows timer.
        const TIMER_PERIOD: Duration = Duration::from_millis(1);
        const UNREAD_EVENTS: usize = 256;

        if self.charged_api >= self.max_api || self.noisy_api >= self.max_noisy_api {
            return Ok(Some(Step::Stop(EntryTraceTermination::ApiLimit)));
        }
        // Nobody reads the events of a run without a budget of its own, which
        // would grow to a million of them in each guest process.
        if self.max_api == super::MAX_API_QUANTUM && self.events.len() >= UNREAD_EVENTS {
            self.events.clear();
        }
        // Another thread, or another process, ended this one.
        if core.process_is_over() {
            let code = core.with_locked(|_, state| state.worker_exit_code());
            let end = match code {
                Some(code) => EntryTraceTermination::ExitProcess { code },
                None => stopped_by_a_worker_fault()
                    .unwrap_or(EntryTraceTermination::ExitProcess { code: 1 }),
            };
            return Ok(Some(Step::Stop(end)));
        }
        // Ctrl+C with `WIE_RUNTIME_PROFILE`, a termination signal, or the
        // presenter closing the run (not tied to a diagnostics knob). Here,
        // because a busy guest never returns to its message loop. The signal is
        // for every session, so nobody consumes it.
        if wie_winapi::port::terminating() {
            return Ok(Some(Step::Stop(EntryTraceTermination::HostInterrupt)));
        }
        // A child process ends too, but leaves the request for the program: one
        // that consumed it would keep the program running.
        if wie_winapi::port::session_stop_pending() {
            let is_child = core.with_locked(|_, state| state.process.parent_process_id != 0);
            if is_child
                || wie_winapi::port::take_ctrlc_for_profile_stop()
                || wie_winapi::port::take_host_stop()
            {
                tracing::info!(target: "wiegui", is_child, "host stop requested; unwinding the session");
                return Ok(Some(Step::Stop(EntryTraceTermination::HostInterrupt)));
            }
        }
        // Headless capture: stop once the armed number of frames is published.
        // `WaitingForMessage` hands control back to the GUI loop, whose caller
        // takes the frame. A guest that publishes several frames per quantum
        // overshoots the count.
        if self.frame_stop_target != 0 {
            let target = self.frame_stop_target;
            let published = core.with_locked(|_, state| {
                state
                    .try_present()
                    .is_some_and(|p| p.channel_arc().published_frames() >= target)
            });
            if published {
                return Ok(Some(Step::Stop(EntryTraceTermination::WaitingForMessage)));
            }
        }
        // Between two plain stops only as often as a timer can fire: it takes
        // the state lock.
        if !busy || self.served_at.is_none_or(|at| at.elapsed() >= TIMER_PERIOD) {
            self.served_at = Some(Instant::now());
            let _next = self.starter.serve_threadpool(core.engine());
        }
        // Needs the engine and no lock; limits itself to one pass a second.
        let _ = core.engine().mem_reclaim_host_maps();
        Ok(None)
    }

    /// The primary runs the threadpool and the WINMM timers of the process, also
    /// while it waits.
    fn attend(&mut self, engine: &mut dyn CpuEngine, restartable: bool) -> Attend {
        if wie_winapi::port::session_stop_pending() {
            return Attend::Leave;
        }
        let next = self.starter.serve_threadpool(engine);
        // A timer callback runs at an API stop, so the wait is left for it and
        // entered again. Never two at once.
        if !restartable || !self.pending_callbacks.is_empty() {
            return Attend::Until(next);
        }
        match winmm_due(&self.starter.lock_state()) {
            Some(due) if due <= Instant::now() => Attend::Leave,
            due => Attend::Until(earliest(next, due)),
        }
    }

    fn waited(&mut self, reason: &HostParkReason, time: Duration, returned: bool) {
        self.waited_ns = self.waited_ns.saturating_add(time.as_nanos());
        match reason {
            // The retry is the same API call.
            HostParkReason::CriticalSection { .. } | HostParkReason::ConditionVariable { .. } => {
                *self.next_api_index = self.next_api_index.saturating_sub(1);
            }
            _ if !returned => {}
            HostParkReason::WaitObject { .. }
            | HostParkReason::WaitMultiple
            | HostParkReason::MsgWaitMultiple => {
                self.charged_api = self.charged_api.saturating_add(1);
            }
            // Noisy, but counted: a guest that only sleeps still terminates.
            HostParkReason::Sleep { .. }
            | HostParkReason::VBlank
            | HostParkReason::WaitOnAddress { .. }
            | HostParkReason::PthreadWait
            | HostParkReason::Message { .. } => {
                self.noisy_api = self.noisy_api.saturating_add(1);
            }
        }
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
        crate::guest_stubs::refresh_metrics(core)?;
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
                first,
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
                    next,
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
                let request = Self::due_callback_request(core.engine(), &mut guard, due)?;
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
                                let request =
                                    Self::due_callback_request(core.engine(), &mut guard, due)?;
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
                    Ok(WinApiControlSignal::MessageBoxBridgeRequested { request }) => Ok(
                        run_message_box_bridge(core, guard, self.primary_tid, &request),
                    ),
                    Ok(WinApiControlSignal::TaskDialogBridgeRequested { request }) => Ok(
                        run_task_dialog_bridge(core, guard, self.primary_tid, &request),
                    ),
                    Ok(WinApiControlSignal::PopupMenuBridgeRequested { request }) => Ok(
                        run_popup_menu_bridge(core, guard, self.primary_tid, &request),
                    ),
                    Ok(WinApiControlSignal::FileDialogBridgeRequested { request }) => Ok(
                        run_file_dialog_bridge(core, guard, self.primary_tid, &request),
                    ),
                    Ok(WinApiControlSignal::PrintJobBridgeRequested { request }) => {
                        Ok(run_print_job_bridge(core, guard, self.primary_tid, request))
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
    if matches!(termination, EntryTraceTermination::ExitProcess { code: 0 })
        && let Some(stop) = stopped_by_a_worker_fault()
    {
        *termination = stop;
    }
}

/// How a run ends in which a worker died on an invalid memory access.
fn stopped_by_a_worker_fault() -> Option<EntryTraceTermination> {
    let detail = crate::mt_runtime::worker_fault_first()?;
    tracing::error!(
        target: "wiegui",
        "a guest worker died on an invalid guest memory access ({detail}); \
         ExitProcess would have reported success"
    );
    Some(EntryTraceTermination::RuntimeStop(format!(
        "a guest worker died on an invalid guest memory access ({detail}); \
         ExitProcess would have reported success"
    )))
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
            max_api,
            max_noisy_api,
            Arc::clone(&self.process.starter),
            self.process
                .frame_stop_target
                .load(std::sync::atomic::Ordering::Relaxed),
        );

        let termination = {
            let mut core = QuantumCore::new(
                &mut *self.process.engine,
                &self.process.config,
                &self.process.shared_winapi,
                &self.process.shared_heap,
                primary_tid,
                &self.process.lock_wait_stats,
                &mut self.process.primary_link,
            )?;
            // Static-dependency DllMain(PROCESS_ATTACH) init phase: Windows
            // calls each static dep's DllMain in load order (dependencies
            // first) BEFORE the exe entry point. Skipped when the budget is
            // zero (preparing would push a return address nothing ever pops).
            if max_api > 0 {
                hooks.prepare_first_quantum(&mut core)?;
            }
            match core.run(&mut hooks, &self.process.starter)? {
                Step::Stop(termination) => termination,
                // Primary ExitThread ≈ ExitProcess for the session.
                Step::ExitThread(code) => EntryTraceTermination::ExitProcess { code },
                step => anyhow::bail!("the run loop ended on {step:?}"),
            }
        };
        let mut termination = termination;

        let charged_api = hooks.charged_api;
        let waited_ns = hooks.waited_ns;
        drop(hooks);

        // Fold this segment's parked wall time into the idle-residency
        // counter (Painpoint 1). The hooks borrow owns `profile` during the
        // loop; only after dropping it can we write.
        if self.profile_enabled {
            self.profile.add_idle_residency_ns(waited_ns);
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
                // `--console` runs in such pieces; only `run_micro` minds, and says so.
                tracing::debug!(target: "wiegui", "API stop limit hit");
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
            EntryTraceTermination::RuntimeStop(_) | EntryTraceTermination::UnsupportedApi(_) => {
                // What a program printed as it died usually says why.
                self.process.with_mut(|_, state| state.flush_console());
                self.was_waiting_for_message = false;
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

/// Show the `MessageBox` alert for guest thread `tid`; for workers too, like
/// [`run_file_dialog_bridge`].
pub(crate) fn run_message_box_bridge(
    core: &mut QuantumCore<'_>,
    guard: OrderedState<'_>,
    tid: u32,
    request: &wie_winapi::port::MessageBoxRequest,
) -> Step {
    run_native_bridge(
        core,
        guard,
        tid,
        |winapi_state| winapi_state.present().message_box_bridge.take(),
        |bridge| bridge.map(|hook| hook(&request.caption, &request.text, request.message_box_type)),
        |winapi_state, bridge, picked| {
            winapi_state.present().message_box_bridge = bridge;
            let window_state = winapi_state.window_state();
            if let Some(pending) = window_state.pending_native_message_box.as_mut() {
                pending.pick = picked;
            }
        },
    )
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

/// Show a context menu for guest thread `tid`; for workers too, like
/// [`run_file_dialog_bridge`].
pub(crate) fn run_popup_menu_bridge(
    core: &mut QuantumCore<'_>,
    guard: OrderedState<'_>,
    tid: u32,
    request: &wie_winapi::port::PopupMenuRequest,
) -> Step {
    run_native_bridge(
        core,
        guard,
        tid,
        |winapi_state| winapi_state.present().popup_menu_bridge.take(),
        |bridge| bridge.and_then(|hook| hook(request)),
        |winapi_state, bridge, picked| {
            winapi_state.present().popup_menu_bridge = bridge;
            let pending = &mut winapi_state.window_state().pending_popup_menus;
            drop(pending.insert(tid, wie_winapi::port::PendingPopupMenu::Shown(picked)));
        },
    )
}

/// Print the finished document of guest thread `tid`; for workers too, since
/// Notepad prints from a thread of its own. The pages are moved, never cloned:
/// each takes some 34 MB.
pub(crate) fn run_print_job_bridge(
    core: &mut QuantumCore<'_>,
    guard: OrderedState<'_>,
    tid: u32,
    request: wie_winapi::PrintJobRequest,
) -> Step {
    run_native_bridge(
        core,
        guard,
        tid,
        |winapi_state| winapi_state.window_state().print_job_bridge.take(),
        |bridge| bridge.map(|hook| hook(request)),
        |winapi_state, bridge, succeeded| {
            let window_state = winapi_state.window_state();
            window_state.print_job_bridge = bridge;
            if let Some(pending) = window_state.pending_native_print_job.as_mut() {
                pending.success = succeeded;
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
