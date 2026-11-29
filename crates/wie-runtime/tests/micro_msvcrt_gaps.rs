//! msvcrt.dll import-census gaps micro-test: fgetwc, getc, vfprintf, _wcmdln,
//! plus the C-library gaps `fminf`, `sqrtf`, `localeconv` and `printf("%llx")`.
//!
//! Binary from micro-exes/msvcrt_gaps (CRT-linked). A missing binary fails the test (see `tests/common/mod.rs`).
//! `__CxxFrameHandler` is exercised by the cpp_exes suite, not here (C micro).
//! The guest reports each added check through its own non-zero exit code (4-7,
//! listed in the fixture's header), so exit 0 means every one of them passed.

mod common;

use common::micro_exe;

#[test]
fn msvcrt_notepad_gap_apis_roundtrip() {
    let Some(path) = micro_exe("msvcrt_gaps.exe") else {
        return; // fixture absent: already reported (see tests/common/mod.rs)
    };
    // "AB" feeds the sequenced reads: fgetwc consumes 'A', getc consumes 'B'.
    let summary = wie_runtime::run_micro_exe_with_options(
        &path,
        256,
        wie_runtime::MicroRunOptions {
            stdin_bytes: b"AB".to_vec(),
            ..wie_runtime::MicroRunOptions::default()
        },
    )
    .expect("run_micro_exe_with_options");
    assert_eq!(
        summary.exit_code,
        Some(0),
        "msvcrt_gaps: termination={:?} backend={}",
        summary.run.termination,
        summary.cpu_backend
    );
}
