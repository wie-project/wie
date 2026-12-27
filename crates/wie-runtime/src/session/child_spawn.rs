//! The shared `CreateProcessW/A` spawn body.
//!
//! One host-side spawn serves both callers of [`crate::WinApiControlSignal::ChildProcessSpawnRequested`]:
//! the primary session pump (`session/pump.rs`) and a guest worker's quantum
//! policy (`quantum.rs`). Chromium launches its renderer/GPU/utility children
//! from worker threads, so the body cannot live in the primary's dispatch.
//!
//! Lock discipline is the reason this is a function and not an inline arm: the
//! WinAPI state lock is held on entry (the handler returned the signal under
//! it) and is dropped before the child's host thread is spawned. The lock is
//! only re-taken through [`QuantumCore::with_locked`] for the short bookkeeping
//! steps (pid, handle registration, the write-back slot) — never across the
//! child's `RuntimeSession` build, which happens on the child's own thread.
//!
//! The child session shares the parent's Hypervisor.framework VM
//! (`wie_cpu::vm::space`): one VM per process is all the framework allows, so a
//! child that cannot join the parent's would have to run interpreted. That is
//! also why the session is built inside the child's host thread rather than
//! here — a vCPU belongs to the thread that created it.

use super::{MAX_API_QUANTUM, RuntimeSession};
use crate::mt_runtime::OrderedState;
use crate::quantum::{QuantumCore, Step};
use crate::trace::EntryTraceTermination;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use wie_cpu::activity::{self, Activity, Wait};
use wie_winapi::port::{InheritedHandle, StartGate};

/// Run a child to its exit code.
///
/// One `run_until_stop` is a quantum, not a lifetime: a child that used up its
/// API-stop budget or went idle in `GetMessage` is still running.
fn run_child(child: &mut RuntimeSession, pid: u32) -> u32 {
    /// Longest park on an idle message queue, so a missed wake costs one pass.
    const PARK_CAP: Duration = Duration::from_millis(50);
    loop {
        let summary = match child.run_until_stop(MAX_API_QUANTUM) {
            Ok(summary) => summary,
            Err(error) => {
                tracing::error!(pid, error = %error, "child session stopped with an error");
                return 1;
            }
        };
        match summary.termination {
            EntryTraceTermination::ExitProcess { code } => return code,
            EntryTraceTermination::ApiLimit
            | EntryTraceTermination::GuestCallbackRequested { .. } => {}
            EntryTraceTermination::WaitingForMessage => {
                let wait = child.next_timer_deadline().map_or(PARK_CAP, |deadline| {
                    deadline
                        .saturating_duration_since(Instant::now())
                        .min(PARK_CAP)
                });
                let _wait = activity::enter(Activity::Wait(Wait::Message));
                let Some(signal) = child.guest_handle().message_signal() else {
                    std::thread::sleep(wait);
                    continue;
                };
                let mut triggered = signal.triggered.lock().unwrap_or_else(|e| e.into_inner());
                if !*triggered {
                    triggered = signal
                        .cvar
                        .wait_timeout(triggered, wait)
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
                *triggered = false;
            }
            other => {
                tracing::error!(pid, termination = ?other, "child session stopped");
                return 1;
            }
        }
    }
}

/// The guest-visible bits of one pending child spawn, moved out of the control
/// signal so this module never names the signal type.
#[derive(Debug, Clone)]
pub(crate) struct ChildSpawnRequest {
    /// Child PE already resolved guest→host through the parent's volumes.
    pub(crate) host_path: PathBuf,
    /// The child's whole command line, as `CreateProcess` was given it.
    pub(crate) command_line: String,
    /// The child's whole environment, already resolved by the handler.
    pub(crate) environment: Vec<(String, String)>,
    /// Guest path of the child's current directory.
    pub(crate) current_directory: String,
    /// Objects the child re-registers under the parent's handle values.
    pub(crate) inherited: Vec<InheritedHandle>,
    /// The child's std handles and CRT files.
    pub(crate) stdio: wie_winapi::port::SpawnStdio,
    /// `CREATE_SUSPENDED`: build the child, then park its primary thread on a
    /// [`StartGate`] at suspend count 1 instead of running it.
    pub(crate) create_suspended: bool,
}

/// Spawn a child guest process for the `CreateProcessW/A` handler that emitted
/// [`crate::WinApiControlSignal::ChildProcessSpawnRequested`] on `caller_tid`.
///
/// The child gets its OWN `RuntimeSession` (engine + `WinApiState` — never
/// shared with the parent, though its engine joins the parent's VM), registered
/// as a `Process` kernel object in THIS parent's handle table, so the parent's
/// `GetExitCodeProcess` / `WaitForSingleObject` / `OpenProcess` resolve it. The
/// wrapper host thread builds that session, runs it, and is the single caller of
/// `ProcessObject::finish` (after `run_until_stop` returns — ANY termination,
/// not just `ExitProcess`), so a crashing child cannot hang a waiting parent.
/// The build's outcome comes back over a channel before this returns, so a
/// child that cannot be loaded still reports failure to the guest.
///
/// `guard` is the WinAPI lock guard the caller's dispatch held; it is dropped
/// here for the duration of the build and the thread spawn and must not be
/// re-borrowed by the caller afterwards.
///
/// Always returns [`Step::Next`]: the engine re-executes the fake-API stop, the
/// handler re-enters, takes the pending record, and writes
/// `PROCESS_INFORMATION` (a `None` result reads as FALSE +
/// `ERROR_INVALID_PARAMETER`).
pub(crate) fn spawn_child_process(
    core: &mut QuantumCore<'_>,
    mut guard: OrderedState<'_>,
    caller_tid: u32,
    request: ChildSpawnRequest,
) -> Step {
    let ChildSpawnRequest {
        host_path,
        command_line,
        environment,
        current_directory,
        inherited,
        stdio,
        create_suspended,
    } = request;

    // Snapshot the parent's volume roots while the state lock is held so the
    // child sees the same C:\ / D:\ mapping, its idle policy so the child
    // waits where the parent waits, and the PARENT's pid, which the
    // child reports as `InheritedFromUniqueProcessId` and which a child of a
    // child must state as the spawning session, not the root.
    let (bottle_root, drive_d_root, idle_policy, parent_pid) = {
        let winapi_state = &mut *guard;
        (
            winapi_state.volumes().bottle_root.clone(),
            winapi_state.volumes().drive_d_root.clone(),
            // The child inherits the parent's idle policy. It is a property of
            // the RUN (does an empty message queue mean "this guest is done"),
            // not of the process: a GUI or `--persistent` parent yields on an
            // idle queue because its children — Chromium's GPU, utility and
            // renderer processes — all sit in message loops, and a synthesized
            // `WM_QUIT` is a command to shut down a process that expected to
            // wait. Only a parent that itself runs under `ExitOnIdle` (the
            // trace paths and the regression tests) hands that policy down.
            winapi_state.window_state().message_queue_idle_policy,
            winapi_state.process.process_id,
        )
    };
    drop(guard);

    // The pid is allocated first: everything else about the child's identity —
    // its primary tid, its TEB, `GetCurrentProcessId` — derives from it, so the
    // `dwProcessId` the parent writes into `PROCESS_INFORMATION` is the value
    // the child's own `GetCurrentProcessId` will answer.
    let pid = core.with_locked(|_, winapi_state| winapi_state.scheduler().alloc_child_pid());
    // The child's primary thread lives in the TID block this pid owns, so it is
    // distinct from the parent's primary instead of the same constant reported
    // twice: `GetCurrentThreadId` is a system-wide namespace, and a guest that
    // keys per-thread tables on it would otherwise conflate the two processes.
    let child_primary_tid = wie_winapi::port::session_primary_tid(pid);
    // A `CREATE_SUSPENDED` child's process and primary-thread objects share ONE
    // start gate at suspend count 1: `ResumeThread(hThread)` opens it from the
    // thread handle and `TerminateProcess(hProcess)` aborts it from the process
    // handle, which is exactly the pair of things Chromium's sandbox does with a
    // child it created suspended. A child created running gets an open gate, so
    // the wait below returns at once and costs it nothing.
    let gate = Arc::new(if create_suspended {
        StartGate::suspended()
    } else {
        StartGate::running()
    });
    let (h_process, proc_obj) = core.with_locked(|_, winapi_state| {
        winapi_state
            .scheduler()
            .register_suspended_process(pid, Arc::clone(&gate))
    });
    let (h_thread, thread_obj) = core.with_locked(|_, winapi_state| {
        winapi_state
            .scheduler()
            .register_suspended_detached_thread(child_primary_tid, Arc::clone(&gate))
    });

    // The child session is BUILT on the child's own host thread, and runs
    // there: Hypervisor.framework binds a vCPU to the thread that created it,
    // and the parent's thread already has one (its own), so a session built
    // here could only be `HV_BUSY` or unusable. The session is still fully
    // self-contained — own engine, `WinApiState`, guest memory — and it is
    // built with the parent's state lock released, so a child shares no engine
    // state with its parent.
    //
    // The thread reports whether the build worked before `CreateProcessW`
    // answers, so a child whose PE cannot be loaded still fails the spawn, as
    // it did when the build ran inline.
    let (built, built_report) = std::sync::mpsc::channel::<Result<(), String>>();
    // The command line is what tells a multi-process guest's children apart:
    // Chromium's `--type=…` is the only thing that says which child this is,
    // and every other child log line is unmatchable without it.
    let child_args = command_line.clone();
    let spawned = std::thread::Builder::new()
        .name(format!("wie-child-{pid}"))
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            let mut child = match crate::RuntimeSession::new_with_options(
                &host_path,
                idle_policy,
                crate::DEFAULT_LAYOUT,
                crate::SessionOptions {
                    bottle_root,
                    drive_d_root,
                    command_line: Some(command_line),
                    current_directory: Some(current_directory),
                    process_id: Some(pid),
                    parent_process_id: parent_pid,
                    // `bInheritHandles`: objects re-register under the parent's
                    // handle values, and `STARTF_USESTDHANDLES` redirects the
                    // child's stdin/stdout/stderr onto them.
                    inherited_handles: inherited,
                    stdio,
                    ..crate::SessionOptions::default()
                },
            ) {
                Ok(child) => child,
                Err(error) => {
                    tracing::error!(
                        pid,
                        path = %host_path.display(),
                        error = %error,
                        "failed to build child session"
                    );
                    built.send(Err(error.to_string())).ok();
                    return;
                }
            };
            child.process.with_mut(|_, state| {
                *state.environment_mut() = environment;
                state.scheduler().attach_own_process(Arc::clone(&proc_obj));
            });
            // Built: the image is mapped, the PEB/TEB and the handle table
            // exist, and the parent's cross-process memory ops can already
            // reach this address space. Report that BEFORE parking, because the
            // `PROCESS_INFORMATION` the parent is waiting for is the handle it
            // will resume or kill this child with.
            built.send(Ok(())).ok();
            // One line per child created suspended, before it waits: the
            // difference between this line and the `started` one below is what
            // tells a child that ran from one that was killed while suspended —
            // the accounting that made the orphans visible in the first place.
            if create_suspended {
                tracing::info!(
                    target: "wiegui",
                    pid,
                    backend = %child.cpu_backend(),
                    vcpus = %wie_cpu::vcpu_budget(),
                    args = %child_args,
                    "child guest process created suspended"
                );
            }
            let built_at = std::time::Instant::now();
            if let Some(code) = gate.wait_for_start() {
                // `TerminateProcess` on the suspended child: it never executed
                // an instruction, and dropping the session here is what frees
                // its vCPU, its guest-physical span and its address space. The
                // process object already carries `code`, because `finish` is
                // what aborted the gate.
                tracing::info!(
                    target: "wiegui",
                    pid,
                    code,
                    suspended_ms = built_at.elapsed().as_millis(),
                    "suspended child guest process terminated before it started"
                );
                thread_obj.finish(code);
                return;
            }
            // One line per guest child saying which backend it got: a child that
            // joins the parent's VM (`vm`) or had to fall back to the
            // interpreter (`iced`), which is the difference between milliseconds
            // and seconds of boot. The command line rides along because a
            // multi-process guest is unreadable without it: Chromium's
            // `--type=…` is the only thing that says which child this is.
            tracing::info!(
                target: "wiegui",
                pid,
                backend = %child.cpu_backend(),
                vcpus = %wie_cpu::vcpu_budget(),
                args = %child_args,
                "child guest process started"
            );
            let code = run_child(&mut child, pid);
            tracing::info!(
                target: "wiegui",
                pid,
                code,
                "child guest process exited"
            );
            wie_winapi::port::forget_process_windows(pid);
            child
                .process
                .with_mut(|_, state| wie_winapi::port::close_process_pipes(state));
            proc_obj.finish(code);
            thread_obj.finish(code);
        });

    // (hProcess, hThread, dwProcessId, dwThreadId).
    let spawn_outcome: Option<(u64, u64, u32, u32)> = match spawned {
        Ok(_) => match built_report.recv() {
            // JoinHandle dropped: the child host thread is detached and notifies
            // the Process object when it finishes.
            Ok(Ok(())) => Some((h_process, h_thread, pid, child_primary_tid)),
            Ok(Err(_)) | Err(_) => {
                drop_objects(core, h_process, h_thread, pid);
                None
            }
        },
        Err(error) => {
            tracing::error!(
                pid,
                error = %error,
                "failed to spawn child host thread"
            );
            drop_objects(core, h_process, h_thread, pid);
            None
        }
    };

    if let Some((h_process, h_thread, pid, tid)) = spawn_outcome {
        let recorded = core.with_locked(|_, winapi_state| {
            // The lock was released across the build and a peer may have
            // activated itself since, so reclaim the CALLING thread's identity
            // before the write-back lands in its per-thread slot.
            if winapi_state.active_tid() != caller_tid {
                winapi_state.activate_thread(caller_tid);
            }
            wie_winapi::port::bind_current_tid(caller_tid);
            winapi_state
                .window_state()
                .set_child_spawn_result(caller_tid, h_process, h_thread, pid, tid)
        });
        if !recorded {
            // The write-back slot vanished (the handler's re-entry raced a
            // teardown): the guest will fail closed.
            tracing::warn!(
                pid,
                "child spawned but PROCESS_INFORMATION write-back slot missing"
            );
        }
    }

    // Continue: the engine re-executes the fake API stop and the handler's
    // re-entry writes `PROCESS_INFORMATION`.
    Step::Next
}

/// Forget a child that never ran: the objects its `CreateProcessW` registered go
/// away, so the guest sees a failed spawn rather than a handle to nothing.
fn drop_objects(core: &mut QuantumCore<'_>, h_process: u64, h_thread: u64, pid: u32) {
    core.with_locked(|_, winapi_state| {
        winapi_state.scheduler().remove_object(h_process);
        winapi_state.scheduler().remove_object(h_thread);
        winapi_state.scheduler().forget_process(pid);
    });
}
