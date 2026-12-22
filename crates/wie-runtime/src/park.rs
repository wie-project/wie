//! How a guest thread waits.
//!
//! Every wait of every guest thread goes through [`QuantumCore::wait`]: it
//! registers the thread's inbox with what can end the wait, sleeps on that
//! inbox with no lock held, takes the vCPU back if the thread lent it, and
//! completes the guest's call. What differs between the primary thread and a
//! worker is only what they attend to while they sleep
//! ([`QuantumHooks::attend`]).

use crate::mt_runtime::{LockWaitStats, lock_wait};
use crate::quantum::{QuantumCore, QuantumHooks};
use anyhow::Result;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wie_cpu::CpuEngine;
use wie_cpu::activity::{self, Activity, Wait};
use wie_winapi::port::{
    Attend, HostParkReason, INFINITE, Interest, Parked, ThreadInbox, WAIT_FAILED, WAIT_OBJECT_0,
    WAIT_TIMEOUT, WaitTarget, WakeHub, WinApiState, earliest, sleep_park_duration, take_park,
    wait_multiple_step,
};

/// How a wait ended, for the guest's call.
enum Answer {
    /// The call returns this.
    Return(u32),
    /// The handler runs again and looks for itself.
    Again,
    /// Nothing happened yet: the thread left the wait for its run loop.
    Left,
}

/// `ERROR_TIMEOUT` (winerror.h).
const ERROR_TIMEOUT: u32 = 1460;
/// `STATUS_TIMEOUT` (ntstatus.h).
const STATUS_TIMEOUT: u32 = 0x102;

/// Waits shorter than this keep their vCPU: destroying and making one costs
/// more than the wait, and most guest locks are released within microseconds.
const KEEPS_VCPU: Duration = Duration::from_millis(16);

/// How often a thread with no vCPU left to run on checks that it still has to.
const RECLAIM_CHECK: Duration = Duration::from_millis(500);

/// What `wie snapshot` calls a wait for `reason`.
fn waiting_for(reason: &HostParkReason) -> Activity {
    Activity::Wait(match reason {
        HostParkReason::CriticalSection { .. } => Wait::CriticalSection,
        HostParkReason::PthreadWait => Wait::Port,
        HostParkReason::WaitObject { .. } => Wait::Object,
        HostParkReason::WaitMultiple => Wait::Objects,
        HostParkReason::MsgWaitMultiple | HostParkReason::Message { .. } => Wait::Message,
        HostParkReason::Sleep { .. } | HostParkReason::VBlank => Wait::Sleep,
        HostParkReason::WaitOnAddress { .. } => Wait::Address,
        HostParkReason::ConditionVariable { .. } => Wait::ConditionVariable,
    })
}

/// Whether a wait for `reason` may be long enough to lend the vCPU.
fn may_lend(reason: &HostParkReason) -> bool {
    let long = |ms: u64| Duration::from_millis(ms) >= KEEPS_VCPU;
    match *reason {
        // A lock wait lends it once it has lasted a while; a frame starts when
        // a refresh wait ends.
        HostParkReason::CriticalSection { .. } | HostParkReason::VBlank => false,
        HostParkReason::Sleep { milliseconds } => long(milliseconds),
        HostParkReason::WaitObject { timeout_ms, .. }
        | HostParkReason::ConditionVariable { timeout_ms, .. }
        | HostParkReason::WaitOnAddress { timeout_ms, .. } => long(u64::from(timeout_ms)),
        HostParkReason::PthreadWait
        | HostParkReason::Message { .. }
        | HostParkReason::WaitMultiple
        | HostParkReason::MsgWaitMultiple => true,
    }
}

/// Whether the call that waits for `reason` can be run anew and wait the same
/// way. The waits for several objects say so themselves, once they know their
/// timeout.
fn may_restart(reason: &HostParkReason) -> bool {
    match *reason {
        HostParkReason::PthreadWait
        | HostParkReason::Message { .. }
        | HostParkReason::CriticalSection { .. } => true,
        HostParkReason::WaitObject { timeout_ms, .. }
        | HostParkReason::WaitOnAddress { timeout_ms, .. } => timeout_ms == INFINITE,
        HostParkReason::WaitMultiple
        | HostParkReason::MsgWaitMultiple
        | HostParkReason::Sleep { .. }
        | HostParkReason::VBlank
        | HostParkReason::ConditionVariable { .. } => false,
    }
}

/// When a wait of `timeout_ms` that starts now ends; `None` for never.
fn deadline_of(timeout_ms: u32) -> Option<Instant> {
    (timeout_ms != INFINITE)
        .then(|| Instant::now().checked_add(Duration::from_millis(u64::from(timeout_ms))))
        .flatten()
}

/// Give the vCPU back if guest threads are short of them. A thread that keeps
/// it can be asked again: its inbox gets a token when they run short.
fn lend_vcpu(engine: &mut dyn CpuEngine, inbox: &ThreadInbox) {
    // Said before the look: a shortage that starts in between sees one of them.
    inbox.set_keeps_vcpu(true);
    if engine.release_hw_context_if_scarce() {
        inbox.set_keeps_vcpu(false);
    }
}

/// One wait in progress.
struct Parking<'p, H> {
    winapi: &'p Arc<Mutex<WinApiState>>,
    stats: &'p LockWaitStats,
    tid: u32,
    hub: &'p WakeHub,
    inbox: &'p ThreadInbox,
    engine: &'p mut dyn CpuEngine,
    hooks: &'p mut H,
    lends: bool,
    /// Only a wait with no timeout can be left and started again.
    restartable: bool,
    /// A due `WM_TIMER` ends the wait too.
    hears_timers: bool,
}

impl<'p, H: QuantumHooks> Parking<'p, H> {
    fn attend(&mut self) -> Attend {
        if self.hub.is_ending() {
            return Attend::Leave;
        }
        if self.lends {
            lend_vcpu(self.engine, self.inbox);
        }
        let attended = self.hooks.attend(self.engine, self.restartable);
        match attended {
            Attend::Until(next) if self.hears_timers => {
                let tid = self.tid;
                let timer = self.with_state(|state| state.next_message_timer_deadline(tid));
                Attend::Until(earliest(next, timer))
            }
            attended => attended,
        }
    }

    fn sleep<T>(
        &mut self,
        deadline: Option<Instant>,
        ready: impl FnMut() -> Option<T>,
    ) -> Parked<T> {
        let inbox = self.inbox;
        inbox.park(deadline, ready, || self.attend())
    }

    fn with_state<T>(&self, f: impl FnOnce(&mut WinApiState) -> T) -> T {
        f(&mut lock_wait(self.winapi, self.stats))
    }

    fn park(&mut self, reason: HostParkReason) -> Answer {
        match reason {
            HostParkReason::CriticalSection { cs } => self.lock_released(cs),
            HostParkReason::PthreadWait => self.queue_moved(),
            HostParkReason::Message { until } => match self.attend() {
                Attend::Leave => Answer::Left,
                Attend::Until(next) => {
                    let _sent = self.inbox.wait_until(earliest(until, next));
                    Answer::Again
                }
            },
            HostParkReason::Sleep { milliseconds } => self.slept(sleep_park_duration(milliseconds)),
            HostParkReason::VBlank => self.slept(wie_winapi::port::until_vblank()),
            HostParkReason::WaitObject { handle, timeout_ms } => {
                let target =
                    self.with_state(|state| wie_winapi::port::resolve_wait_target(state, handle));
                let Some(target) = target else {
                    return Answer::Return(WAIT_FAILED);
                };
                target.enter_wait(self.inbox, Interest::Take);
                let ended = self.sleep(deadline_of(timeout_ms), || {
                    target.try_wait().then_some(WAIT_OBJECT_0)
                });
                target.exit_wait(self.inbox, Interest::Take);
                wait_result(ended)
            }
            HostParkReason::WaitMultiple => {
                let tid = self.tid;
                let request = self.with_state(|state| state.scheduler().take_multi_wait(tid));
                let Some(request) = request else {
                    return Answer::Return(WAIT_FAILED);
                };
                self.objects(&request.handles, request.timeout_ms, |_, targets| {
                    wait_multiple_step(targets, request.wait_all)
                })
            }
            HostParkReason::MsgWaitMultiple => {
                let tid = self.tid;
                let request = self.with_state(|state| state.scheduler().take_msg_wait(tid));
                let Some(request) = request else {
                    return Answer::Return(WAIT_FAILED);
                };
                let message = u32::try_from(request.handles.len())
                    .map_or(WAIT_FAILED, |count| WAIT_OBJECT_0.saturating_add(count));
                self.objects(&request.handles, request.timeout_ms, |state, targets| {
                    let object = (!targets.is_empty())
                        .then(|| wait_multiple_step(targets, request.wait_all))
                        .flatten();
                    object.or_else(|| state().thread_has_pending_message(tid).then_some(message))
                })
            }
            HostParkReason::WaitOnAddress {
                timeout_ms,
                nt_status,
            } => self.address_woken(timeout_ms, nt_status),
            HostParkReason::ConditionVariable {
                cv,
                ticket,
                timeout_ms,
            } => {
                let queue = self.with_state(|state| state.scheduler().cv_queue(cv));
                let ended = self.sleep(deadline_of(timeout_ms), || {
                    queue.is_woken(ticket).then_some(())
                });
                let woken = queue.leave(ticket);
                let tid = self.tid;
                self.with_state(|state| state.scheduler().finish_cv_park(tid, woken));
                match ended {
                    Parked::Left => Answer::Left,
                    Parked::Ready(()) | Parked::TimedOut => Answer::Again,
                }
            }
        }
    }

    /// Wait for a release of the guest lock at `lock`; the handler then tries
    /// to take it again.
    fn lock_released(&mut self, lock: u64) -> Answer {
        let queue = self.with_state(|state| wie_winapi::port::resolve_cs_queue(state, lock));
        if queue.spin() {
            return Answer::Again;
        }
        queue.enter(self.inbox);
        let release = || queue.take_release().then_some(());
        let mut ended = self.sleep(Some(Instant::now() + KEEPS_VCPU), release);
        if ended == Parked::TimedOut {
            self.lends = true;
            ended = self.sleep(None, release);
        }
        queue.leave(self.inbox);
        match ended {
            Parked::Left => Answer::Left,
            Parked::Ready(()) | Parked::TimedOut => Answer::Again,
        }
    }

    /// Wait for the queue the handler named to move.
    fn queue_moved(&mut self) -> Answer {
        /// How soon a handler that named no queue runs again.
        const RETRY: Duration = Duration::from_millis(1);
        let tid = self.tid;
        let Some(park) = self.with_state(|state| take_park(state, tid)) else {
            std::thread::sleep(RETRY);
            return Answer::Again;
        };
        park.queue.enter_wait(self.inbox);
        let ended = self.sleep(park.deadline, || {
            (park.queue.observe() != park.observed).then_some(())
        });
        park.queue.exit_wait(self.inbox);
        match ended {
            Parked::Left => Answer::Left,
            Parked::Ready(()) | Parked::TimedOut => Answer::Again,
        }
    }

    fn slept(&mut self, duration: Duration) -> Answer {
        let until = Instant::now().checked_add(duration);
        match self.sleep(until, || None::<()>) {
            Parked::Left => Answer::Left,
            Parked::Ready(()) | Parked::TimedOut => Answer::Return(0),
        }
    }

    /// Wait for one or all of several objects, or for whatever else `ready`
    /// looks at.
    fn objects(
        &mut self,
        handles: &[u64],
        timeout_ms: u32,
        ready: impl Fn(&dyn Fn() -> StateGuard<'p>, &[WaitTarget]) -> Option<u32>,
    ) -> Answer {
        let Some(targets) = self.with_state(|state| state.wait_targets(handles)) else {
            return Answer::Return(WAIT_FAILED);
        };
        self.restartable = timeout_ms == INFINITE;
        for target in &targets {
            target.enter_wait(self.inbox, Interest::Watch);
        }
        let ended = {
            let (winapi, stats) = (self.winapi, self.stats);
            let state = || lock_wait(winapi, stats);
            self.sleep(deadline_of(timeout_ms), || ready(&state, &targets))
        };
        for target in &targets {
            target.exit_wait(self.inbox, Interest::Watch);
        }
        wait_result(ended)
    }

    /// Block in `WaitOnAddress` on the registration the handler left.
    fn address_woken(&mut self, timeout_ms: u32, nt_status: bool) -> Answer {
        let tid = self.tid;
        let wait = self.with_state(|state| state.scheduler().take_address_wait(tid));
        let woken = match wait {
            // Not registered: say "woken", which the guest checks for itself.
            None => true,
            Some(wait) => {
                let ended = self.sleep(deadline_of(timeout_ms), || wait.is_woken().then_some(()));
                let woken = wait.finish();
                if ended == Parked::Left && !woken {
                    return Answer::Left;
                }
                woken
            }
        };
        Answer::Return(match (woken, nt_status) {
            (true, false) => 1,
            (true, true) => 0,
            (false, true) => STATUS_TIMEOUT,
            (false, false) => {
                self.with_state(|state| {
                    state.activate_thread(tid);
                    state.set_last_error(ERROR_TIMEOUT);
                });
                0
            }
        })
    }
}

type StateGuard<'a> = crate::mt_runtime::OrderedState<'a>;

fn wait_result(ended: Parked<u32>) -> Answer {
    match ended {
        Parked::Ready(result) => Answer::Return(result),
        Parked::TimedOut => Answer::Return(WAIT_TIMEOUT),
        Parked::Left => Answer::Left,
    }
}

impl QuantumCore<'_> {
    /// Wait for `reason` with no lock held, and complete the guest's call or
    /// leave it to run again. Afterwards the thread has its vCPU, unless the
    /// process is over.
    pub(crate) fn wait<H: QuantumHooks>(
        &mut self,
        reason: HostParkReason,
        hooks: &mut H,
    ) -> Result<()> {
        let _wait = activity::enter(waiting_for(&reason));
        if crate::knobs::mt_debug() {
            tracing::error!("[mt] tid={:#x} waits: {reason:?}", self.tid);
        }
        let started = Instant::now();
        let (hub, inbox) = self.wake_handles();
        let answer = Parking {
            winapi: self.winapi,
            stats: self.lock_wait_stats,
            tid: self.tid,
            hub: &hub,
            inbox: &inbox,
            engine: &mut *self.engine,
            hooks,
            lends: may_lend(&reason),
            restartable: may_restart(&reason),
            hears_timers: matches!(reason, HostParkReason::MsgWaitMultiple),
        }
        .park(reason);
        inbox.set_keeps_vcpu(false);
        self.reclaim_vcpu(&hub)?;
        let returned = match answer {
            Answer::Return(result) if !hub.is_ending() => {
                if let Err(error) = self.engine.return_from_win64_api(u64::from(result)) {
                    tracing::error!(%error, "guest stack corrupted on a wait");
                }
                true
            }
            _ => false,
        };
        hooks.waited(&reason, started.elapsed(), returned);
        Ok(())
    }

    /// Take the lent vCPU back, waiting for one as long as the process lives.
    fn reclaim_vcpu(&mut self, hub: &WakeHub) -> Result<()> {
        let mut warned = false;
        while !hub.is_ending() {
            let ready = self
                .engine
                .reclaim_hw_context(RECLAIM_CHECK)
                .map_err(|e| anyhow::anyhow!("reclaiming a vCPU after a wait: {e:?}"))?;
            if ready || wie_winapi::port::session_stop_pending() {
                break;
            }
            if !std::mem::replace(&mut warned, true) {
                tracing::warn!(
                    tid = self.tid,
                    "woken guest thread is waiting for a free vCPU"
                );
            }
        }
        Ok(())
    }
}
