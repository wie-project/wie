//! Where the ledger lives: `WIE_JIT_CACHE` resolution and the per-platform
//! default cache directory.
//!
//! Split out of `cache_persist.rs` (file-size policy, ADR-002). The test-process
//! guard below is the reason this is a module of its own — it is the one place a
//! suite's determinism depends on, and it is easy to lose in a long file.

use std::path::PathBuf;

/// True when this process is a test process, and the on-disk ledger must stay
/// off for suite determinism.
///
/// `cfg!(test)` alone is NOT sufficient. It is true only for a crate's own
/// `#[cfg(test)] mod tests`, which means the `wie-cpu` rlib gets linked into
/// its unit-test binary with the flag set. Integration tests under
/// `crates/*/tests/` link `wie-cpu` as an ordinary external dependency, so
/// `cfg!(test)` is FALSE there — and `cargo nextest` runs every test in its
/// own process (`NEXTEST_EXECUTION_MODE=process-per-test`). Without the
/// runtime check below, all of those processes would open, read, rewrite and
/// `rename` the SAME `$cache/wie/jit/<pe-hash>.bin` concurrently: a
/// last-writer-wins ledger plus torn-read exposure, i.e. a latent flake and
/// data-corruption source that has nothing to do with the emulator being
/// wrong.
///
/// `cargo-nextest` exports `NEXTEST=1` (plus `NEXTEST_EXECUTION_MODE`,
/// `NEXTEST_RUN_ID`, …) into every test process; that is the marker we key
/// on. Plain `cargo test` exports no distinguishing variable at all (verified:
/// it exports only the same `CARGO_*` set a plain `cargo run` does), so an
/// integration test run under `cargo test` still needs `WIE_JIT_CACHE=0` by
/// hand. `cargo test` is not part of this project's gate — see
/// scripts/check.sh and docs/TESTING.md, which use nextest throughout.
pub(super) fn under_test_process() -> bool {
    // `cfg!(test)`: our own unit tests, which link us with `cfg(test)` set.
    // `NEXTEST`: cargo-nextest, which covers integration tests linked as an
    // external crate (no `cfg(test)` in wie-cpu at all).
    cfg!(test) || std::env::var_os("NEXTEST").is_some()
}

// Test-only directory override for the *next* handle built on this thread.
//
// The ambient ledger is deliberately inert in a test process (see
// `under_test_process`) and `JitShared` builds its handle exactly once, deep
// inside `JitCpu::open_x86_64`, so a test that needs the *engine's own* ledger
// to be live has no other way in: `env::set_var` is `unsafe` under this crate's
// lint set, and a `JitShared` field cannot be swapped after construction. A
// thread-local keeps the override per test (nextest runs one test per process,
// and a unit test's engine is built on the test thread), so two tests cannot
// see each other's directory.
#[cfg(test)]
thread_local! {
    static TEST_DIR: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// Point subsequently constructed ledgers on this thread at `dir`.
#[cfg(test)]
pub(in crate::jit) fn test_set_dir(dir: PathBuf) {
    TEST_DIR.with(|d| *d.borrow_mut() = Some(dir));
}

/// The override installed by [`test_set_dir`], if any.
#[cfg(test)]
pub(super) fn test_dir() -> Option<PathBuf> {
    TEST_DIR.with(|d| d.borrow().clone())
}

/// Pure `WIE_JIT_CACHE` precedence resolver, split out of [`PersistentJitCache::new`]
/// so the whole decision table is unit-testable without mutating the process
/// environment (which would be `unsafe` under this crate's lint set and racy
/// under `cargo test`'s shared-process model).
///
/// An explicit `WIE_JIT_CACHE` always wins — including in tests — so a
/// developer debugging the ledger can point a test run at a scratch dir.
pub(super) fn resolve_config(explicit: Option<String>, under_test: bool) -> Option<PathBuf> {
    match explicit {
        None => (!under_test).then(default_cache_dir),
        Some(v)
            if v.is_empty()
                || v == "0"
                || v.eq_ignore_ascii_case("false")
                || v.eq_ignore_ascii_case("off") =>
        {
            None
        }
        // `WIE_JIT_CACHE` doubles as a boolean switch *and* as a directory
        // override, so it must accept the same "on" spellings as its sibling
        // `WIE_JIT_CODE_CACHE`. Without this arm `WIE_JIT_CACHE=1` — the value
        // every other knob in this table takes for "on", and the value a reader
        // will reach for out of symmetry with `WIE_JIT_CODE_CACHE=1` — falls
        // through to `Some(PathBuf::from(v))` and silently creates a directory
        // literally named `1` in the cwd, then writes the ledger into it.
        Some(v)
            if v == "1"
                || v.eq_ignore_ascii_case("true")
                || v.eq_ignore_ascii_case("on")
                || v.eq_ignore_ascii_case("yes") =>
        {
            (!under_test).then(default_cache_dir)
        }
        Some(v) => Some(PathBuf::from(v)),
    }
}

/// Directory holding persisted machine code (`WIE_JIT_CODE_CACHE`).
///
/// A sibling `code/` subdirectory of the ledger's own directory, so the two
/// caches share one root (one `WIE_CACHE_DIR` to point at, one place to clear)
/// but never the same file: the ledger's `.bin` and the code cache's `.code`
/// have unrelated formats, and resetting one must not touch the other.
pub(crate) fn code_cache_dir() -> PathBuf {
    default_cache_dir().join("code")
}

/// Default cache directory: `$WIE_CACHE_DIR`, else XDG cache home, else the
/// macOS / Linux user-cache convention. `None` disables persistence.
pub(super) fn default_cache_dir() -> PathBuf {
    if let Ok(v) = std::env::var("WIE_CACHE_DIR")
        && !v.is_empty()
    {
        return PathBuf::from(v).join("jit");
    }
    if let Ok(v) = std::env::var("XDG_CACHE_HOME")
        && !v.is_empty()
    {
        return PathBuf::from(v).join("wie").join("jit");
    }
    #[cfg(target_os = "macos")]
    if let Ok(h) = std::env::var("HOME")
        && !h.is_empty()
    {
        return PathBuf::from(h)
            .join("Library")
            .join("Caches")
            .join("wie")
            .join("jit");
    }
    #[allow(unreachable_code)] // Linux branch follows the macOS early return
    if let Ok(h) = std::env::var("HOME")
        && !h.is_empty()
    {
        return PathBuf::from(h).join(".cache").join("wie").join("jit");
    }
    PathBuf::from("wie-jit-cache") // last resort relative dir
}
