//! User APCs: `QueueUserAPC` and the alertable `SleepEx` that runs them.
//!
//! An APC only ever runs on its own thread, inside an alertable wait of that
//! thread, so the queue is state the wait looks at. The callbacks run through
//! the DLL call routine, which returns into the caller of the wait with
//! `WAIT_IO_COMPLETION`.
//!
//! `SleepEx` is the only alertable wait. The `bAlertable` flag of the object
//! waits is ignored: an APC stays queued until the thread's next `SleepEx`.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Instant;

use super::process_thread::thread_object_for_handle;
use super::{ERROR_INVALID_HANDLE, Result, low_u32};
use crate::pthread::WakeQueue;
use crate::{HandlerContext, WinApiHandlerResult};

/// `ERROR_GEN_FAILURE`: what `QueueUserAPC` reports for a thread that ended.
const ERROR_GEN_FAILURE: u32 = 31;
/// `WAIT_IO_COMPLETION`: an alertable wait ended because APCs ran.
const WAIT_IO_COMPLETION: u64 = 0xC0;

/// One queued call: the routine and its first arguments.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Apc {
    pub(crate) routine: u64,
    pub(crate) args: [u64; 3],
}

/// One thread's APCs.
#[derive(Debug, Default)]
struct ThreadApcs {
    pending: VecDeque<Apc>,
    wake: Arc<WakeQueue>,
    /// End of the `SleepEx` in progress (`Some(None)`: no end). A park
    /// re-enters the handler with its original arguments, so only state
    /// remembers how much of the timeout is left.
    sleeping: Option<Option<Instant>>,
}

/// Every thread's APCs, by guest TID.
#[derive(Debug, Default)]
pub(crate) struct ApcQueues {
    threads: HashMap<u32, ThreadApcs>,
}

impl ApcQueues {
    /// Queue `apc` to `tid`, ending its alertable wait.
    pub(crate) fn push(&mut self, tid: u32, apc: Apc) {
        let thread = self.threads.entry(tid).or_default();
        thread.pending.push_back(apc);
        thread.wake.wake();
    }

    /// What wakes an alertable wait of `tid`.
    pub(crate) fn wake_queue(&mut self, tid: u32) -> Arc<WakeQueue> {
        Arc::clone(&self.threads.entry(tid).or_default().wake)
    }
}

/// Service portless overlapped I/O and run any queued user APCs for the
/// current thread, returning `WAIT_IO_COMPLETION` when at least one ran.
pub(crate) fn drain_ready_apcs(
    ctx: &mut HandlerContext<'_>,
) -> Result<Option<WinApiHandlerResult>> {
    let tid = ctx.state.current_tid();
    super::os_floor::service_portless(&mut *ctx.engine, ctx.state);
    let ready: Vec<Apc> = ctx
        .state
        .os_floor()
        .apcs
        .threads
        .entry(tid)
        .or_default()
        .pending
        .drain(..)
        .collect();
    if ready.is_empty() {
        return Ok(None);
    }
    let calls: Vec<(u64, [u64; 4])> = ready
        .iter()
        .map(|apc| {
            let [first, second, third] = apc.args;
            (apc.routine, [first, second, third, 0])
        })
        .collect();
    Ok(Some(crate::dll_lifecycle::call_then_return(
        ctx,
        &calls,
        WAIT_IO_COMPLETION,
    )?))
}

/// `DWORD QueueUserAPC(PAPCFUNC pfnAPC, HANDLE hThread, ULONG_PTR dwData)`
pub(crate) fn handle_queue_user_apc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let routine = ctx.engine.read_rcx()?;
    let handle = ctx.engine.read_rdx()?;
    let data = ctx.engine.read_r8()?;
    let Some(thread) = thread_object_for_handle(ctx.state, handle) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    if thread.is_finished() {
        ctx.state.os_floor().apcs.threads.remove(&thread.tid);
        ctx.state.set_last_error(ERROR_GEN_FAILURE);
        return ctx.finish(0);
    }
    ctx.state.os_floor().apcs.push(
        thread.tid,
        Apc {
            routine,
            args: [data, 0, 0],
        },
    );
    ctx.finish(1)
}

/// `DWORD SleepEx(DWORD dwMilliseconds, BOOL bAlertable)`
pub(crate) fn handle_sleep_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    if low_u32(ctx.engine.read_rdx()?, "SleepEx bAlertable")? == 0 {
        return super::handle_sleep(ctx);
    }
    let timeout_ms = low_u32(ctx.engine.read_rcx()?, "SleepEx dwMilliseconds")?;
    let tid = ctx.state.current_tid();
    let wake = ctx.state.os_floor().apcs.wake_queue(tid);
    // Sampled before the look at the queue, so an APC after it ends the park.
    let observed = wake.observe();
    super::os_floor::service_portless(&mut *ctx.engine, ctx.state);

    let thread = ctx.state.os_floor().apcs.threads.entry(tid).or_default();
    let ready: Vec<Apc> = thread.pending.drain(..).collect();
    if !ready.is_empty() {
        thread.sleeping = None;
        let calls: Vec<(u64, [u64; 4])> = ready
            .iter()
            .map(|apc| {
                let [first, second, third] = apc.args;
                (apc.routine, [first, second, third, 0])
            })
            .collect();
        return crate::dll_lifecycle::call_then_return(ctx, &calls, WAIT_IO_COMPLETION);
    }
    if timeout_ms == 0 {
        thread.sleeping = None;
        return ctx.finish(0);
    }
    let now = Instant::now();
    let deadline = *thread
        .sleeping
        .get_or_insert_with(|| super::os_floor::arm_deadline(timeout_ms));
    if deadline.is_some_and(|deadline| now >= deadline) {
        thread.sleeping = None;
        return ctx.finish(0);
    }
    ctx.state.flush_console();
    Err(super::os_floor::park_until(
        ctx.state, &wake, observed, deadline,
    ))
}
