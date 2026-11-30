//! The guest-visible hardware counter behind `rdtsc` and the in-guest clock
//! stubs.
//!
//! # One rate, two backends
//!
//! The VM backend's `rdtsc` is `mrs x0, cntvct_el0`, and Hypervisor.framework
//! defines `CNTVCT_EL0 = mach_absolute_time() - vtimer_offset`: the counter is
//! the host's monotonic clock at its own rate (24 MHz on every Apple silicon
//! part), not a cycle count. The interpreter has no such register, so it
//! derives the same rate from the same `mach_timebase_info`. That agreement is
//! load-bearing: the clock stubs are x86 guest code built on `rdtsc`, so a
//! faster or slower tick on one backend would pace a guest's frame limiter
//! differently on it.
//!
//! # The origin is not shared
//!
//! The VM's counter carries the vCPU's `vtimer_offset`, so the two backends
//! disagree by a constant. Only differences are meaningful — which is all a
//! clock consumer uses, and all `rdtsc` promises — so nothing derives a clock
//! epoch from this value.

#![allow(unsafe_code)] // `mach_absolute_time` / `mach_timebase_info` FFI.

use std::sync::OnceLock;

#[cfg(target_os = "macos")]
#[repr(C)]
struct MachTimebaseInfo {
    numer: u32,
    denom: u32,
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut MachTimebaseInfo) -> i32;
}

/// `numer`/`denom` of `ns = ticks * numer / denom`; `1/1` (i.e. nanoseconds)
/// until macOS says otherwise.
#[cfg(target_os = "macos")]
fn timebase() -> (u64, u64) {
    static RATIO: OnceLock<(u64, u64)> = OnceLock::new();
    *RATIO.get_or_init(|| {
        let mut info = MachTimebaseInfo { numer: 1, denom: 1 };
        // SAFETY: `info` is a live out-parameter of the documented C layout.
        let rc = unsafe { mach_timebase_info(&mut info) };
        if rc == 0 && info.numer != 0 && info.denom != 0 {
            (u64::from(info.numer), u64::from(info.denom))
        } else {
            (1, 1)
        }
    })
}

/// Counter ticks per second: the rate a guest's `rdtsc` advances at.
#[must_use]
pub fn counter_hz() -> u64 {
    #[cfg(target_os = "macos")]
    {
        let (numer, denom) = timebase();
        1_000_000_000_u64.saturating_mul(denom) / numer
    }
    // No counter register off macOS: the interpreter's `rdtsc` is nanoseconds
    // since [`counter_ticks`]'s epoch, i.e. a 1 GHz clock.
    #[cfg(not(target_os = "macos"))]
    {
        1_000_000_000
    }
}

/// One reading of that counter.
#[must_use]
pub fn counter_ticks() -> u64 {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: `mach_absolute_time` is a side-effect-free libSystem call.
        unsafe { mach_absolute_time() }
    }
    #[cfg(not(target_os = "macos"))]
    {
        static START: OnceLock<std::time::Instant> = OnceLock::new();
        u64::try_from(
            START
                .get_or_init(std::time::Instant::now)
                .elapsed()
                .as_nanos(),
        )
        .unwrap_or(u64::MAX)
    }
}

/// Largest tick of `ticks` that stays inside `u64` when scaled by `numer /
/// denom`, plus the multiply-shift a guest stub uses to replace a division.
///
/// Returns `(multiplier, shift)`: `value = (ticks * multiplier) >> shift`, with
/// `multiplier = round(2^shift * target / counter)`.
#[must_use]
pub fn counter_scale(target_hz: u64) -> (u64, u32) {
    const SHIFT: u32 = 64;
    let counter = u128::from(counter_hz().max(1));
    let scaled = (u128::from(target_hz) << SHIFT).div_ceil(counter);
    (u64::try_from(scaled).unwrap_or(u64::MAX), SHIFT)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The scale divides back to the target rate: one second of counter ticks
    /// has to come out as `target_hz`, or a guest's clock runs fast or slow.
    #[test]
    fn counter_scale_converts_a_second_exactly() {
        for target in [10_000_000_u64, 1000] {
            let (multiplier, shift) = counter_scale(target);
            let second = counter_hz();
            let scaled = u128::from(second) * u128::from(multiplier);
            let value = u64::try_from(scaled >> shift).unwrap_or(u64::MAX);
            // One rounding step of the multiplier is at most one tick of the
            // target scale over a whole second: allow 1.
            let difference = value.abs_diff(target);
            assert!(
                difference <= 1,
                "target {target}: got {value} from {second} ticks (multiplier {multiplier})"
            );
        }
    }

    /// The counter advances, and by roughly the advertised rate.
    #[test]
    fn counter_ticks_advance_at_counter_hz() {
        let start = counter_ticks();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let elapsed = counter_ticks().saturating_sub(start);
        let minimum = counter_hz() / 1000 / 2 / 2; // 2 ms, allow a 2x slack
        assert!(
            elapsed >= minimum,
            "counter advanced {elapsed} ticks in 2 ms at {} Hz",
            counter_hz()
        );
    }
}
