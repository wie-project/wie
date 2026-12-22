//! Timer queues (`CreateTimerQueueTimer` and its kin): threadpool timers with an
//! older interface.
//!
//! A queue timer is a [`TpTimer`] with a queue, so due times, periods and
//! callback threads are the threadpool's. What is different is the callback's
//! arguments and how a timer goes away: a delete may leave a callback running,
//! and then the timer lasts until that returns.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;

use super::{
    ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER, ERROR_IO_PENDING, TpRuntime, TpTimer,
    WT_EXECUTELONGFUNCTION, park_on_callbacks, poll_threadpool, poll_threadpool_for_signal,
    tp_lock,
};
use crate::guest_memory::write_u64;
use crate::kernel32::low_u32;
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult, WinApiState};

/// `WT_EXECUTEONLYONCE`: the period does not count.
const WT_EXECUTEONLYONCE: u32 = 0x8;
/// `CompletionEvent` that has the call itself wait for the callbacks.
const WAIT_HERE: u64 = u64::MAX;

/// Timers whose callbacks outlived their deletion.
#[derive(Debug)]
pub(super) struct Deleted {
    timers: Vec<u64>,
    /// Set once the last callback returned; `0` for none.
    event: u64,
}

fn due_in(milliseconds: u32) -> Option<Instant> {
    Instant::now().checked_add(Duration::from_millis(u64::from(milliseconds)))
}

impl TpRuntime {
    /// Whether a callback of `timer` runs, on a thread other than `tid`.
    fn runs_elsewhere(&self, timer: u64, tid: u32) -> bool {
        let own = self
            .running
            .get(&tid)
            .is_some_and(|running| running.object == timer);
        self.timers
            .get(&timer)
            .is_some_and(|timer| timer.running > u32::from(own))
    }
}

/// `HANDLE CreateTimerQueue(void)`
pub(crate) fn handle_create_timer_queue(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let runtime = Arc::clone(ctx.state.os_floor().threadpool());
    let handle = {
        let mut tp = tp_lock(&runtime);
        let handle = tp.alloc();
        let _new = tp.timer_queues.insert(handle);
        handle
    };
    ctx.state.process.last_error = 0;
    ctx.finish(handle)
}

/// `BOOL CreateTimerQueueTimer(PHANDLE phNewTimer, HANDLE TimerQueue,
/// WAITORTIMERCALLBACK Callback, PVOID Parameter, DWORD DueTime, DWORD Period,
/// ULONG Flags)`
pub(crate) fn handle_create_timer_queue_timer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let out_ptr = ctx.engine.read_rcx()?;
    let queue = ctx.engine.read_rdx()?;
    let callback = ctx.engine.read_r8()?;
    let parameter = ctx.engine.read_r9()?;
    let due = low_u32(arg(&mut *ctx.engine, 4)?, "timer due time")?;
    let period_ms = low_u32(arg(&mut *ctx.engine, 5)?, "timer period")?;
    let flags = low_u32(arg(&mut *ctx.engine, 6)?, "timer flags")?;
    if out_ptr == 0 || callback == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let runtime = Arc::clone(ctx.state.os_floor().threadpool());
    let handle = {
        let mut tp = tp_lock(&runtime);
        if queue != 0 && !tp.timer_queues.contains(&queue) {
            drop(tp);
            ctx.state.set_last_error(ERROR_INVALID_HANDLE);
            return ctx.finish(0);
        }
        let handle = tp.alloc();
        let timer = TpTimer {
            callback,
            parameter,
            due: due_in(due),
            period_ms: if flags & WT_EXECUTEONLYONCE != 0 {
                0
            } else {
                period_ms
            },
            running: 0,
            queue: Some(queue),
            long: flags & WT_EXECUTELONGFUNCTION != 0,
        };
        let _new = tp.timers.insert(handle, timer);
        handle
    };
    // Before the poll: the callback may use the handle.
    write_u64(&mut *ctx.engine, out_ptr, handle)?;
    poll_threadpool(&mut *ctx.engine, &mut *ctx.state);
    ctx.state.process.last_error = 0;
    ctx.finish(1)
}

/// `BOOL ChangeTimerQueueTimer(HANDLE TimerQueue, HANDLE Timer, ULONG DueTime,
/// ULONG Period)`. A one-shot timer that already fired stays as it is.
pub(crate) fn handle_change_timer_queue_timer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rdx()?;
    let due = low_u32(ctx.engine.read_r8()?, "timer due time")?;
    let period_ms = low_u32(ctx.engine.read_r9()?, "timer period")?;
    let runtime = Arc::clone(ctx.state.os_floor().threadpool());
    let known = {
        let mut tp = tp_lock(&runtime);
        match tp.timers.get_mut(&handle) {
            Some(timer) if timer.queue.is_some() => {
                if timer.due.is_some() {
                    timer.due = due_in(due);
                    timer.period_ms = period_ms;
                }
                true
            }
            _ => false,
        }
    };
    if !known {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    }
    poll_threadpool(&mut *ctx.engine, &mut *ctx.state);
    ctx.state.process.last_error = 0;
    ctx.finish(1)
}

/// `BOOL DeleteTimerQueueTimer(HANDLE TimerQueue, HANDLE Timer, HANDLE CompletionEvent)`
pub(crate) fn handle_delete_timer_queue_timer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rdx()?;
    let completion = ctx.engine.read_r8()?;
    let runtime = Arc::clone(ctx.state.os_floor().threadpool());
    let known = tp_lock(&runtime)
        .timers
        .get(&handle)
        .is_some_and(|timer| timer.queue.is_some());
    if !known {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    }
    delete(ctx, vec![handle], completion, 0)
}

/// `BOOL DeleteTimerQueue(HANDLE TimerQueue)` and, with `ex`,
/// `BOOL DeleteTimerQueueEx(HANDLE TimerQueue, HANDLE CompletionEvent)`.
pub(crate) fn handle_delete_timer_queue(
    ctx: &mut HandlerContext<'_>,
    ex: bool,
) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let completion = if ex { ctx.engine.read_rdx()? } else { 0 };
    let runtime = Arc::clone(ctx.state.os_floor().threadpool());
    let timers = {
        let tp = tp_lock(&runtime);
        tp.timer_queues.contains(&queue).then(|| {
            tp.timers
                .iter()
                .filter(|(_, timer)| timer.queue == Some(queue))
                .map(|(&handle, _)| handle)
                .collect::<Vec<u64>>()
        })
    };
    let Some(timers) = timers else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    delete(ctx, timers, completion, queue)
}

/// Delete `timers`, and `queue` with them unless it is `0`.
///
/// No callback starts from here on. With one still running the call waits for
/// it ([`WAIT_HERE`]) or fails with `ERROR_IO_PENDING`, which tells the caller
/// that the rest happens by itself. A callback that deletes its own timer does
/// not wait for itself.
fn delete(
    ctx: &mut HandlerContext<'_>,
    timers: Vec<u64>,
    completion: u64,
    queue: u64,
) -> Result<WinApiHandlerResult> {
    let tid = ctx.state.kernel.threads.current_tid();
    let runtime = Arc::clone(ctx.state.os_floor().threadpool());
    let busy = {
        let mut tp = tp_lock(&runtime);
        for handle in &timers {
            if let Some(timer) = tp.timers.get_mut(handle) {
                timer.due = None;
                timer.period_ms = 0;
            }
        }
        timers.iter().any(|&timer| tp.runs_elsewhere(timer, tid))
    };
    if busy && completion == WAIT_HERE {
        // The handler runs again when a callback has returned, and finds the
        // same timers.
        return park_on_callbacks(ctx.state);
    }
    {
        let mut tp = tp_lock(&runtime);
        let _known = tp.timer_queues.remove(&queue);
        for handle in &timers {
            if let Some(timer) = tp.timers.get_mut(handle) {
                // No handle finds it any more; only its callback does.
                timer.queue = None;
            }
        }
        tp.deleted_timers.push(Deleted {
            timers,
            event: if completion == WAIT_HERE {
                0
            } else {
                completion
            },
        });
    }
    if let Some(event) = finish_deletions(ctx.state).last().copied() {
        poll_threadpool_for_signal(&mut *ctx.engine, ctx.state, event);
    }
    if busy {
        ctx.state.set_last_error(ERROR_IO_PENDING);
        return ctx.finish(0);
    }
    ctx.state.process.last_error = 0;
    ctx.finish(1)
}

/// Forget the deleted timers whose callbacks have all returned, and set the
/// events their owners wait on, which are returned.
pub(super) fn finish_deletions(state: &mut WinApiState) -> Vec<u64> {
    let runtime = Arc::clone(state.os_floor().threadpool());
    let events: Vec<u64> = {
        let mut tp = tp_lock(&runtime);
        let (done, waiting) = std::mem::take(&mut tp.deleted_timers)
            .into_iter()
            .partition(|deleted: &Deleted| {
                !deleted
                    .timers
                    .iter()
                    .any(|timer| tp.timers.get(timer).is_some_and(|timer| timer.running > 0))
            });
        tp.deleted_timers = waiting;
        let done: Vec<Deleted> = done;
        for timer in done.iter().flat_map(|deleted| &deleted.timers) {
            let _gone = tp.timers.remove(timer);
        }
        done.iter()
            .map(|deleted| deleted.event)
            .filter(|&event| event != 0)
            .collect()
    };
    for &event in &events {
        let _signalled = state.kernel.sync.signal_event(event);
    }
    events
}
