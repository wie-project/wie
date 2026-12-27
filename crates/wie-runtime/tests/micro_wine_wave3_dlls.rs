//! Wine Wave 3 & non-graphics host DLL micro-exe (CRT-linked PE64).
//!
//! Binary from `make -C micro-exes wine_wave3_dlls`. Exercises live host
//! handlers (`iphlpapi`, `dnsapi`, `secur32`, `netapi32`, `bcrypt`,
//! `bcryptprimitives`, `avrt`, `winspool.drv`, `kernel32` IOCP/pipes) and
//! `LoadLibraryA`/`FreeLibrary` over 26 Wave 3 pure-PE Wine 11.0 DLLs.

mod common;

use common::micro_exe;

#[test]
fn wave3_host_and_wine_dlls_load_and_run() {
    let Some(path) = micro_exe("wine_wave3_dlls.exe") else {
        return; // fixture absent: already reported (see tests/common/mod.rs)
    };
    let summary = wie_runtime::run_micro_exe(&path, 200_000).expect("run_micro_exe");
    assert_eq!(
        summary.exit_code,
        Some(0),
        "wine_wave3_dlls: termination={:?} backend={}",
        summary.run.termination,
        summary.cpu_backend
    );
}
