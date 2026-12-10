//! The shared `CreateProcessW/A` spawn body.
//!
//! One host-side spawn serves both callers of [`crate::WinApiControlSignal::ChildProcessSpawnRequested`]:
//! the primary session pump (`session/pump.rs`) and a guest worker's quantum
//! policy (`quantum.rs`). Chromium launches its renderer/GPU/utility children
//! from worker threads, so the body cannot live in the primary's dispatch.
//!
//! Lock discipline is the reason this is a function and not an inline arm: the
//! WinAPI state lock is held on entry (the handler returned the signal under
//! it) and is dropped before the child `RuntimeSession` is built and before its
//! host thread is spawned. The lock is only re-taken through
//! [`QuantumCore::with_locked`] for the short bookkeeping steps (pid, handle
//! registration, the write-back slot).

use super::MAX_API_QUANTUM;
use crate::mt_runtime::OrderedState;
use crate::quantum::{QuantumCore, Step};
use crate::trace::EntryTraceTermination;
use std::path::PathBuf;
use wie_winapi::port::InheritedHandle;

/// The guest-visible bits of one pending child spawn, moved out of the control
/// signal so this module never names the signal type.
#[derive(Debug, Clone)]
pub(crate) struct ChildSpawnRequest {
    /// Child PE already resolved guest→host through the parent's volumes.
    pub(crate) host_path: PathBuf,
    /// Command-line args after argv[0].
    pub(crate) guest_args: Vec<String>,
    /// Objects the child re-registers under the parent's handle values.
    pub(crate) inherited: Vec<InheritedHandle>,
    /// `STARTF_USESTDHANDLES` handles, when requested.
    pub(crate) std_handles: Option<[u64; 3]>,
}

/// Spawn a child guest process for the `CreateProcessW/A` handler that emitted
/// [`crate::WinApiControlSignal::ChildProcessSpawnRequested`] on `caller_tid`.
///
/// The child gets its OWN `RuntimeSession` (engine + `WinApiState` — never
/// shared with the parent), registered as a `Process` kernel object in THIS
/// parent's handle table, so the parent's `GetExitCodeProcess` /
/// `WaitForSingleObject` / `OpenProcess` resolve it. The wrapper host thread is
/// the single caller of `ProcessObject::finish` (after `run_until_stop`
/// returns — ANY termination, not just `ExitProcess`), so a crashing child
/// cannot hang a waiting parent.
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
        guest_args,
        inherited,
        std_handles,
    } = request;

    // Snapshot the parent's volume roots while the state lock is held so the
    // child sees the same C:\ / D:\ mapping.
    let (bottle_root, drive_d_root) = {
        let winapi_state = &mut *guard;
        (
            winapi_state.volumes().bottle_root.clone(),
            winapi_state.volumes().drive_d_root.clone(),
        )
    };
    drop(guard);

    // Build the child session OUTSIDE the parent's state lock: it is fully
    // self-contained (own engine, WinApiState, guest memory), so a child shares
    // no engine state with its parent.
    let build = crate::RuntimeSession::new_with_options(
        &host_path,
        wie_winapi::port::MessageQueueIdlePolicy::ExitOnIdle,
        crate::DEFAULT_LAYOUT,
        crate::SessionOptions {
            bottle_root,
            drive_d_root,
            guest_args,
            // `bInheritHandles`: objects re-register under the parent's handle
            // values, and `STARTF_USESTDHANDLES` redirects the child's
            // stdin/stdout/stderr onto them.
            inherited_handles: inherited,
            std_handles,
            ..crate::SessionOptions::default()
        },
    );

    // The child's primary thread keeps the session-wide primary tid, so the
    // reported `dwThreadId` is the same constant the parent's own primary uses.
    let child_primary_tid = core.primary_tid();

    // (hProcess, hThread, dwProcessId, dwThreadId).
    let spawn_outcome: Option<(u64, u64, u32, u32)> = match build {
        Ok(mut child) => {
            let pid =
                core.with_locked(|_, winapi_state| winapi_state.scheduler().alloc_child_pid());
            let (h_process, proc_obj) =
                core.with_locked(|_, winapi_state| winapi_state.scheduler().register_process(pid));
            let (h_thread, thread_obj) = core.with_locked(|_, winapi_state| {
                winapi_state.scheduler().register_detached_thread(pid)
            });
            let spawned = std::thread::Builder::new()
                .name(format!("wie-child-{pid}"))
                .stack_size(8 * 1024 * 1024)
                .spawn(move || {
                    let summary = child.run_until_stop(MAX_API_QUANTUM);
                    let code = match &summary {
                        Ok(s) => match &s.termination {
                            EntryTraceTermination::ExitProcess { code } => *code,
                            _ => 1,
                        },
                        Err(error) => {
                            tracing::error!(
                                pid,
                                error = %error,
                                "child session stopped with an error"
                            );
                            1
                        }
                    };
                    tracing::info!(
                        target: "wiegui",
                        pid,
                        code,
                        "child guest process exited"
                    );
                    proc_obj.finish(code);
                    thread_obj.finish(code);
                });
            match spawned {
                Ok(_) => {
                    // JoinHandle dropped: the child host thread is detached and
                    // notifies the Process object when it finishes.
                    Some((h_process, h_thread, pid, child_primary_tid))
                }
                Err(error) => {
                    tracing::error!(
                        pid,
                        error = %error,
                        "failed to spawn child host thread"
                    );
                    core.with_locked(|_, winapi_state| {
                        winapi_state.scheduler().remove_object(h_process);
                        winapi_state.scheduler().remove_object(h_thread);
                        winapi_state.scheduler().forget_process(pid);
                    });
                    None
                }
            }
        }
        Err(error) => {
            tracing::error!(
                path = %host_path.display(),
                error = %error,
                "failed to build child session"
            );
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
