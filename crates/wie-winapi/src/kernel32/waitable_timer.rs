//! Waitable timers: `CreateWaitableTimer[Ex]W`, `SetWaitableTimer[Ex]`,
//! `CancelWaitableTimer`.
//!
//! A timer is an [`EventObject`](crate::sync_obj::EventObject) — manual-reset
//! for a notification timer, auto-reset for a synchronization timer — so every
//! wait path (`WaitFor*`, `MsgWaitFor*`) already handles it. Arming spawns one
//! host thread that sleeps to the due time and sets the event, then again every
//! period. Re-arming or cancelling bumps the timer's generation, which retires
//! the previous thread at its next wake-up; closing the handle drops the event,
//! which retires it too (the thread holds only a `Weak`).
//!
//! Not modelled: the APC completion routine (WIE has no APC delivery point for
//! it) — the timer still signals, and the routine is logged once per arm.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;

use crate::win64_args::arg;
use crate::{HandlerContext, KernelObject, WinApiHandlerResult};

const ERROR_INVALID_HANDLE: u32 = 6;
/// `CREATE_WAITABLE_TIMER_MANUAL_RESET` (synchapi.h).
const CREATE_WAITABLE_TIMER_MANUAL_RESET: u64 = 0x1;
/// 100 ns ticks between 1601-01-01 and 1970-01-01.
const FILETIME_UNIX_EPOCH: u64 = 116_444_736_000_000_000;

fn create(ctx: &mut HandlerContext<'_>, manual_reset: bool) -> Result<WinApiHandlerResult> {
    let state = &mut *ctx.state;
    let (handle, _) = state.kernel.sync.register_event(manual_reset, false);
    state
        .kernel
        .sync
        .waitable_timers
        .insert(handle, Arc::new(AtomicU64::new(0)));
    state.process.last_error = 0;
    ctx.finish(handle)
}

/// `CreateWaitableTimerW(lpTimerAttributes, bManualReset, lpTimerName)`.
pub fn handle_create_waitable_timer_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let manual_reset = ctx.engine.read_rdx()? & 0xffff_ffff != 0;
    create(ctx, manual_reset)
}

/// `CreateWaitableTimerExW(lpTimerAttributes, lpTimerName, dwFlags,
/// dwDesiredAccess)`. `HIGH_RESOLUTION` needs nothing extra: the host thread
/// already sleeps to the requested instant.
pub fn handle_create_waitable_timer_ex_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let flags = ctx.engine.read_r8()?;
    create(ctx, flags & CREATE_WAITABLE_TIMER_MANUAL_RESET != 0)
}

/// Relative delay of a `LARGE_INTEGER` due time: negative is relative 100 ns
/// ticks, positive is an absolute UTC `FILETIME` (already past = now).
fn due_delay(due: i64) -> Duration {
    if due < 0 {
        return Duration::from_nanos(due.unsigned_abs().saturating_mul(100));
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let now_ticks = u64::try_from(now.as_nanos() / 100)
        .unwrap_or(u64::MAX)
        .saturating_add(FILETIME_UNIX_EPOCH);
    let ticks = u64::try_from(due).unwrap_or(0).saturating_sub(now_ticks);
    Duration::from_nanos(ticks.saturating_mul(100))
}

/// `SetWaitableTimer(hTimer, lpDueTime, lPeriod, pfnCompletionRoutine,
/// lpArgToCompletionRoutine, fResume)`; `SetWaitableTimerEx` shares the first
/// five arguments and its wake context / tolerable delay change nothing here.
pub fn handle_set_waitable_timer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let handle = engine.read_rcx()?;
    let due_va = engine.read_rdx()?;
    let period_ms = engine.read_r8()? & 0xffff_ffff;
    let routine = engine.read_r9()?;
    let due = if due_va == 0 {
        0
    } else {
        let mut bytes = [0u8; 8];
        engine.mem_read(due_va, &mut bytes)?;
        i64::from_le_bytes(bytes)
    };
    let _routine_arg = arg(engine, 4)?;

    let state = &mut *ctx.state;
    let (Some(generation), Some(KernelObject::Event(event))) = (
        state.kernel.sync.waitable_timers.get(&handle).cloned(),
        state.kernel.sync.object(handle),
    ) else {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return ctx.finish(0);
    };
    if routine != 0 {
        tracing::warn!(
            handle = format_args!("{handle:#x}"),
            routine = format_args!("{routine:#x}"),
            "SetWaitableTimer completion routine not delivered (no APC support); the timer still signals"
        );
    }
    // Arming resets the timer to non-signaled, as on Windows.
    event.reset();
    let armed = generation.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
    let weak: Weak<crate::sync_obj::EventObject> = Arc::downgrade(event);
    let first = due_delay(due);
    // A signed LONG period: negative is invalid, zero means one-shot.
    let period = Duration::from_millis(u64::from(
        u32::try_from(period_ms).unwrap_or(0) & 0x7fff_ffff,
    ));
    let spawned = std::thread::Builder::new()
        .name("wie-waitable-timer".into())
        .spawn(move || {
            let mut deadline = std::time::Instant::now() + first;
            loop {
                std::thread::sleep(deadline.saturating_duration_since(std::time::Instant::now()));
                if generation.load(Ordering::Acquire) != armed {
                    return;
                }
                let Some(event) = weak.upgrade() else {
                    return;
                };
                event.set();
                if period.is_zero() {
                    return;
                }
                deadline += period;
            }
        });
    if let Err(err) = spawned {
        tracing::warn!(%err, "SetWaitableTimer: could not spawn the timer thread");
        state.process.last_error = 8; // ERROR_NOT_ENOUGH_MEMORY
        return ctx.finish(0);
    }
    state.process.last_error = 0;
    ctx.finish(1)
}

/// `CancelWaitableTimer(hTimer)`: retires the armed thread; the signal state
/// is left as it is, as on Windows.
pub fn handle_cancel_waitable_timer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let state = &mut *ctx.state;
    let Some(generation) = state.kernel.sync.waitable_timers.get(&handle) else {
        state.process.last_error = ERROR_INVALID_HANDLE;
        return ctx.finish(0);
    };
    generation.fetch_add(1, Ordering::AcqRel);
    state.process.last_error = 0;
    ctx.finish(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_due_time_is_100ns_ticks() {
        assert_eq!(due_delay(-10_000), Duration::from_millis(1));
    }

    #[test]
    fn absolute_due_time_in_the_past_is_immediate() {
        assert_eq!(due_delay(1), Duration::ZERO);
    }
}
