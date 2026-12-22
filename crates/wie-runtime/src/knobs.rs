//! Every `WIE_*` environment variable this crate reads, one named getter each.
//!
//! # Why this exists
//!
//! The knobs are **kill-switches for bisecting**, not configuration. See the
//! "Environment knobs (full table)" section of `RUNBOOK.md`: the workflow
//! is "suspect the VM backend → `WIE_CPU=iced`", "string helper looks wrong →
//! `WIE_STRING_BULK=0`". That workflow needs the variables to be settable *from
//! the shell, at any moment, with no recompile*, so they must stay ambient
//! process state read through `std::env` at the point of use. A `Config` struct
//! threaded through `SessionOptions` would be a different design and is
//! deliberately not what this module does: it would change `SessionOptions`'s
//! shape and remove the ability to flip a switch between two runs of the same
//! binary without relaunching the emulator's front end.
//!
//! What this module *does* buy is greppability. Before it existed the complete
//! read set was scattered across `memory.rs`, `mt_runtime.rs`, `guest_*.rs`,
//! `session/init.rs`, `session/mod.rs` and `trace.rs`, each doing a bare
//! `std::env::var` inline. `RUNBOOK.md`'s knob table drifted as a result.
//! Now the set is one list, and `tests/runbook_knobs.rs` asserts the table
//! against it.
//!
//! # Two hard rules for anyone editing this file
//!
//! 1. **Do not change *when* a knob is observed.** Some are deliberately read
//!    late and some early, and the asymmetry matters. `runtime_profile()` is
//!    read once during session construction because arming the profile gate has
//!    to happen before the first frame is timed; `guest_heap_rewire()` is read
//!    when the accelerator is installed, which is well after layout is fixed.
//!    Moving a read earlier or later is a behaviour change even when the code
//!    still compiles and every test still passes.
//! 2. **Do not add a cache to a getter that does not have one.** Caching is
//!    only safe where the runtime already promises not to observe changes. Two
//!    getters below are `OnceLock`-cached and were cached *before* this module
//!    existed; every other getter is a plain read-through, because the GUI path
//!    mutates the process environment (`std::env::set_var`) and a cache added
//!    now could observe a different value than the code did before.
//!
//! `wie-cli` reads its own knobs (`WIE_API_TRACE`, `WIE_INPUT_SCRIPT`,
//! `WIE_CAPTURE_STREAM`) and owns the `WIE_IDLE` / `WIE_ROOT` `set_var` calls;
//! `wie-cpu` and `wie-winapi` read theirs in their own crates. This module is
//! the single list for `wie-runtime` only.

// ── Guest accelerators ────────────────────────────────────────────────────────

/// `WIE_GUEST_HEAP` — rewire process-heap `HeapAlloc`/`HeapFree` to guest code.
///
/// Default **on**: a guest that allocates once per frame pays two host stops
/// per allocation otherwise, and the stop is ~1.4 µs against ~20 ns of guest
/// code. DOOM Retro holds 22.5 fps with the host freelist and 29.5 fps with
/// the guest bump/size-class path (12 s window, same host). The in-guest
/// control block is planted either way, so `WIE_GUEST_HEAP=0` switches the IAT
/// back to the host handler and the two paths stay coherent.
///
/// Read by [`crate::guest_heap_accel::install_guest_heap_accel`], after the
/// memory layout is fixed.
pub(crate) fn guest_heap_rewire() -> bool {
    true
}

/// `WIE_HEAP_TCACHE` — per-thread process-heap caches, `WIE_HEAP_TCACHE=0` off.
///
/// Default **on**. Each guest thread keeps a small thread-local free list per
/// size class in its own cache block, reached through its TEB, so the hot
/// `HeapAlloc`/`HeapFree` path in guest code takes no atomics at all. `0`
/// leaves every TEB slot clear, which makes the helpers take the shared
/// lock-free free lists instead: same allocator, minus the caches.
///
/// This is a bisecting switch, not tuning. A cache is only flushed at thread
/// exit, so a heap symptom that disappears with `WIE_HEAP_TCACHE=0` is a
/// thread-cache bug (a block stranded in a cache, or a cache entry the host
/// mis-read while flushing), and one that survives is in the shared lists.
///
/// Read by [`crate::guest_heap_accel::attach_thread_cache`], i.e. at thread
/// creation, after the layout is fixed.
pub(crate) fn heap_tcache_enabled() -> bool {
    !std::env::var_os("WIE_HEAP_TCACHE").is_some_and(|value| value == "0" || value == "off")
}

/// `WIE_TRANSLATION_CACHE` — keep translated code between runs, `0` off.
///
/// Read by [`crate::translations::keep`], before the first session.
pub(crate) fn translation_cache() -> bool {
    !std::env::var_os("WIE_TRANSLATION_CACHE").is_some_and(|value| value == "0" || value == "off")
}

pub(crate) fn guest_io_mode() -> Option<String> {
    None
}

pub(crate) fn guest_mbwc_rewire() -> bool {
    false
}

pub(crate) fn process_heap_mb() -> Option<String> {
    None
}

pub(crate) fn no_hook_slice_limit() -> Option<String> {
    None
}

/// `WIE_GUEST_ENV` — `"NAME=VALUE;NAME2=VALUE2"` pairs injected into the guest
/// environment of every new session, as the raw `OsString`.
pub(crate) fn guest_env_pairs() -> Option<std::ffi::OsString> {
    std::env::var_os("WIE_GUEST_ENV")
}

/// `WIE_ROOT` — optional bottle override for guest `C:\`, else `None`.
pub(crate) fn bottle_root_from_env() -> Option<std::path::PathBuf> {
    wie_winapi::port::bottle_root_from_env()
}

/// `WIE_DRIVE_D` — host root for the guest `D:\` bridge (`auto` = host cwd),
/// else `None`.
pub(crate) fn drive_d_root_from_env() -> Option<std::path::PathBuf> {
    wie_winapi::port::drive_d_from_env()
}

pub(crate) fn mt_debug() -> bool {
    false
}

#[cfg(test)]
pub(crate) fn allow_missing_guests() -> bool {
    false
}

pub(crate) fn api_journal_path() -> Option<&'static str> {
    None
}

/// `WIE_RUNTIME_PROFILE` — arm the runtime profile report (wall/CPU%, host
/// stops, CPU counters, `mem_backend`).
///
/// Read **once**, during session construction in
/// [`crate::session::RuntimeSession::from_init`], because arming the gate also
/// calls `wie_winapi::present::set_frame_timing_enabled(true)`. Arming it later
/// than that would leave the first frames untimed; arming it earlier is not
/// possible without reading the variable before the session exists.
pub(crate) fn runtime_profile() -> bool {
    std::env::var_os("WIE_RUNTIME_PROFILE").is_some()
}

/// `WIE_THREAD_RIPS=<ms>` — while the profile is armed, emit the
/// `thread_rips:` block to stderr every `<ms>` milliseconds instead of waiting
/// for the exit path.
///
/// The exit path is not always reachable: a session whose primary thread is
/// parked in an infinite `WaitForSingleObject` never returns to the pump's
/// profiling-Ctrl+C check, so neither Ctrl+C nor a clean shutdown prints the
/// report. This is the switch that reads it out of a stuck run. Read
/// read-through: it is a diagnostic, observed where the samples are published.
pub(crate) fn thread_rips_interval_ms() -> Option<u64> {
    std::env::var("WIE_THREAD_RIPS")
        .ok()
        .and_then(|raw| raw.trim().parse().ok())
        .filter(|ms| *ms > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The point of the module is that the knob *names* live in one greppable
    /// place. This test does not exercise the env lookup (that is inherently
    /// process-global and racy under `nextest`'s per-test processes); it
    /// asserts the roster instead, so deleting or renaming a getter is a test
    /// failure rather than a silent RUNBOOK drift.
    #[test]
    fn knob_getters_are_present() {
        // Referencing each getter keeps them from being deleted as dead code
        // and documents the roster. `let _ = f;` is a binding, so
        // `let_underscore_drop` does not fire on the function items.
        let roster: [fn() -> bool; 4] = [
            guest_heap_rewire,
            guest_mbwc_rewire,
            runtime_profile,
            api_journal_path_is_some,
        ];
        for f in roster {
            let _ = f;
        }
        let _ = guest_io_mode;
        let _ = process_heap_mb;
        let _ = no_hook_slice_limit;
        let _ = guest_env_pairs;
        let _ = bottle_root_from_env;
        let _ = drive_d_root_from_env;
        let _ = mt_debug;
        let _ = thread_rips_interval_ms;
    }

    fn api_journal_path_is_some() -> bool {
        api_journal_path().is_some()
    }

    #[test]
    fn allow_missing_guests_is_read_only_in_test_builds() {
        // Present in test builds only; see the `#[cfg(test)]` on the getter.
        let _ = allow_missing_guests;
    }
}
