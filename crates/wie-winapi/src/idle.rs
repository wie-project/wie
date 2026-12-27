//! Host idle / park policy (Phase 6).
//!
//! Clean-room design: park the host thread only on documented blocking waits
//! (`Sleep(n>0)`, empty `GetMessage` under `YieldOnIdle`). Never park pure
//! guest spin loops. Micros stay deterministic via [`IdlePolicy::Yield`] default.
//!
//! Under [`IdlePolicy::Park`] the empty-`GetMessage` park is EVENT-DRIVEN
//! (Painpoint 1): the outer loop blocks on the primary thread's
//! [`crate::wake::ThreadInbox`] until a wake token (`PostMessage`,
//! `SetTimer`, teardown) or the nearest due timer — no sleep-poll quanta and
//! no park-count cap. See `crate::wake`.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// How aggressively the host may sleep while the guest is waiting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IdlePolicy {
    /// Never park: `Sleep(n>0)` is a no-op; empty message queue yields immediately.
    Busy,
    /// Cooperative only: `Sleep(0)` yields; `Sleep(n>0)` no-op; empty `GetMessage`
    /// returns [`crate::WinApiControlSignal::WaitingForMessage`] without sleeping.
    #[default]
    Yield,
    /// Park the host: `Sleep(n>0)` sleeps (capped); empty-message outer loop parks.
    Park,
}

/// Which runtime entry is requesting a default policy when `WIE_IDLE` is unset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleContext {
    /// `run-micro` / regression — prefer fast deterministic runs.
    Micro,
    /// Persistent / interactive `run` — prefer low idle CPU.
    Persistent,
}

impl IdlePolicy {
    /// Parse `WIE_IDLE=busy|yield|park`. Unset → depends on [`IdleContext`].
    ///
    /// `WIE_HOST_SLEEP=1` is **deprecated** and no longer affects the policy enum
    /// or [`should_park_sleep`]; Sleep parking is controlled entirely by [`IdlePolicy::Park`].
    #[must_use]
    pub fn from_env_for(ctx: IdleContext) -> Self {
        match ctx {
            IdleContext::Micro => Self::Yield,
            IdleContext::Persistent => Self::Park,
        }
    }

    /// Short name for profiles / logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::Yield => "yield",
            Self::Park => "park",
        }
    }

    /// Whether `Sleep(milliseconds > 0)` should block the host thread.
    #[must_use]
    pub fn should_park_sleep(self) -> bool {
        matches!(self, Self::Park)
    }

    /// Whether the outer run loop should sleep on empty `GetMessage`.
    #[must_use]
    pub fn should_park_message(self) -> bool {
        matches!(self, Self::Park)
    }
}

/// Hard cap for a single `Sleep` park (ms).
#[must_use]
pub fn idle_sleep_cap_ms() -> u64 {
    60_000
}

/// Duration for `Sleep(requested_ms)` under park policy (after cap).
#[must_use]
pub fn sleep_park_duration(requested_ms: u64) -> Duration {
    let sleep_ms = requested_ms.min(idle_sleep_cap_ms());
    Duration::from_millis(sleep_ms)
}

/// The refresh period of the 60 Hz display DXGI describes.
const REFRESH: Duration = Duration::from_nanos(1_000_000_000 / 60);

/// How long from now to the display's next refresh.
///
/// Refreshes are at fixed times rather than one period after the last wait: a
/// thread woken late then loses nothing, where one that sleeps a period each time
/// falls behind by every wake-up. The display is the 60 Hz one DXGI describes.
#[must_use]
pub fn until_vblank() -> Duration {
    static FIRST: OnceLock<Instant> = OnceLock::new();
    until_refresh(FIRST.get_or_init(Instant::now).elapsed())
}

/// [`until_vblank`], `running` after some refresh.
fn until_refresh(running: Duration) -> Duration {
    const PERIOD: Duration = REFRESH;
    /// Chromium takes a shorter wait for that of a display that is off, and
    /// sleeps on its own instead.
    const SHORTEST: Duration = Duration::from_millis(2);
    let into = running.as_nanos() % PERIOD.as_nanos();
    let left = PERIOD.saturating_sub(Duration::from_nanos(u64::try_from(into).unwrap_or(0)));
    if left < SHORTEST { left + PERIOD } else { left }
}

/// A frame of a swap chain, to stay up for `interval` refreshes, is presented at
/// `now`, and the one before leaves the screen at `last`: when this one does, and
/// how long the caller waits for room in the queue.
///
/// As on Windows, a program that keeps up with the display never waits, and one
/// that is ahead waits once three frames are queued.
#[must_use]
pub(crate) fn queue_frame(
    last: Option<Instant>,
    now: Instant,
    interval: u32,
) -> (Instant, Duration) {
    let end = last.map_or(now, |last| last.max(now)) + REFRESH * interval;
    (end, end.saturating_duration_since(now + REFRESH * 3))
}

/// Park the host thread for a Sleep request when policy allows.
///
/// - `0` ms → always `yield_now` (cooperative).
/// - `n > 0` → `thread::sleep` only if [`IdlePolicy::should_park_sleep`].
pub fn apply_sleep(policy: IdlePolicy, milliseconds: u64) {
    if milliseconds == 0 {
        std::thread::yield_now();
        return;
    }
    if policy.should_park_sleep() {
        std::thread::sleep(sleep_park_duration(milliseconds));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn sleep_zero_does_not_sleep_long() {
        let start = Instant::now();
        apply_sleep(IdlePolicy::Park, 0);
        assert!(start.elapsed() < Duration::from_millis(50));
    }

    #[test]
    fn sleep_nonzero_noop_under_yield() {
        let start = Instant::now();
        apply_sleep(IdlePolicy::Yield, 200);
        assert!(
            start.elapsed() < Duration::from_millis(50),
            "Sleep under Yield must not park"
        );
    }

    #[test]
    fn sleep_nonzero_noop_under_busy() {
        let start = Instant::now();
        apply_sleep(IdlePolicy::Busy, 200);
        assert!(start.elapsed() < Duration::from_millis(50));
    }

    #[test]
    fn sleep_parks_under_park_policy() {
        let start = Instant::now();
        apply_sleep(IdlePolicy::Park, 40);
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(30),
            "expected ~40ms park, got {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "park took too long: {elapsed:?}"
        );
    }

    #[test]
    fn sleep_park_duration_respects_cap_helper() {
        let park_duration = sleep_park_duration(u64::MAX);
        assert!(park_duration <= Duration::from_millis(idle_sleep_cap_ms()));
    }

    #[test]
    fn policy_as_str() {
        assert_eq!(IdlePolicy::Busy.as_str(), "busy");
        assert_eq!(IdlePolicy::Yield.as_str(), "yield");
        assert_eq!(IdlePolicy::Park.as_str(), "park");
    }

    #[test]
    fn should_park_flags() {
        assert!(!IdlePolicy::Yield.should_park_sleep());
        assert!(!IdlePolicy::Busy.should_park_sleep());
        assert!(IdlePolicy::Park.should_park_sleep());
        assert!(!IdlePolicy::Yield.should_park_message());
        assert!(IdlePolicy::Park.should_park_message());
    }

    #[test]
    fn a_program_ahead_of_the_display_presents_at_its_rate() {
        let start = Instant::now();
        // Frames that take no time to draw: only the queue holds them back.
        let (mut now, mut last) = (start, None);
        for frame in 0..60 {
            let (end, wait) = queue_frame(last, now, 1);
            assert_eq!(wait.is_zero(), frame < 3, "frame {frame}");
            now += wait;
            last = Some(end);
        }
        assert_eq!(now - start, REFRESH * 57);
        // One that draws slower than the display never waits.
        for _ in 0..10 {
            now += REFRESH * 2;
            let (end, wait) = queue_frame(last, now, 1);
            last = Some(end);
            assert!(wait.is_zero());
        }
    }

    #[test]
    fn a_vblank_wait_ends_on_a_refresh_and_is_never_too_short() {
        let period = 1_000_000_000_u64 / 60;
        for into in [0, 1, 5_000_000, 14_600_000, 14_700_000, period - 1] {
            let running = 1000 * period + into;
            let wait = until_refresh(Duration::from_nanos(running));
            assert!(wait >= Duration::from_millis(2), "{into}: {wait:?}");
            assert!(wait < Duration::from_millis(19), "{into}: {wait:?}");
            let end = u128::from(running) + wait.as_nanos();
            assert_eq!(end % u128::from(period), 0, "{into}");
        }
    }
}
