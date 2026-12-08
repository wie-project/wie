//! Wine Tier 1 + Tier 2 primordial-DLL micro-exe (CRT-linked PE64).
//!
//! Binary from `make -C micro-exes wine_primordial_dlls`. A missing binary
//! fails the test (see `tests/common/mod.rs`).

mod common;

use common::micro_exe;

/// `LoadLibraryA` over the 54 Wine 11.0 guest DLLs, then one real exported call
/// per representative library, then `FreeLibrary` over all of them.
#[test]
fn primordial_dlls_load_and_run() {
    let Some(path) = micro_exe("wine_primordial_dlls.exe") else {
        return; // fixture absent: already reported (see tests/common/mod.rs)
    };
    // Each `LoadLibraryA` of a guest PE runs that module's DllMain, and the
    // export checks reach psapi/normaliz/powrprof/setupapi/msacm32/gdiplus code
    // paths on top, so the budget is far above the few-hundred stops the
    // single-DLL micros need.
    let summary = wie_runtime::run_micro_exe(&path, 200_000).expect("run_micro_exe");
    assert_eq!(
        summary.exit_code,
        Some(0),
        "wine_primordial_dlls: termination={:?} backend={}",
        summary.run.termination,
        summary.cpu_backend
    );
}
