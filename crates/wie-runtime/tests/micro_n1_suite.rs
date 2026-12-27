//! N1 micro-suite: process ids + heap core (freestanding PE64).
//!
//! Binaries from `make -C micro-exes`. A missing binary fails the test (see `tests/common/mod.rs`).

mod common;

use common::micro_exe;

fn run_expect_zero(name: &str) {
    let Some(path) = micro_exe(name) else {
        return; // fixture absent: already reported (see tests/common/mod.rs)
    };
    let summary = wie_runtime::run_micro_exe(&path, 256).expect("run_micro_exe");
    assert_eq!(
        summary.exit_code,
        Some(0),
        "{name}: termination={:?} backend={}",
        summary.run.termination,
        summary.cpu_backend
    );
}

#[test]
fn n1_process_ids_exits_zero() {
    run_expect_zero("process_ids.exe");
}

#[test]
fn n1_heap_alloc_exits_zero() {
    run_expect_zero("heap_alloc.exe");
}

#[test]
fn n1_heap_core_exits_zero() {
    run_expect_zero("heap_core.exe");
}

/// String-instruction coverage (MOVS/STOS/SCAS/CMPS + DF).
///
/// Previously built by the Makefile but never executed by any test, which is
/// how the inline-REP tail bug guarded by `rep_lengths` below went unnoticed.
#[test]
fn n1_cpu_string_exits_zero() {
    run_expect_zero("cpu_string.exe");
}

/// Scalar/packed SSE arithmetic (ADDSS/SUBSD/MULPS/DIVPD and friends).
///
/// Same coverage gap as `cpu_string`: built by the Makefile, never executed.
#[test]
fn n1_cpu_fp_exits_zero() {
    run_expect_zero("cpu_fp.exe");
}

/// Integer ALU / shift / flag coverage.
#[test]
fn n1_cpu_math_exits_zero() {
    run_expect_zero("cpu_math.exe");
}

/// Hot 64-bit/32-bit division with non-zero remainders, and one-operand imul.
///
/// Regression guard for a division bug that broke DOOM Retro's clock: a
/// `wie_div64` helper that returned `remainder | quotient`, and a 64-bit
/// remainder that lost its upper half. Fails with exit 1-11 against either
/// defect.
#[test]
fn n1_div_rem_exits_zero() {
    run_expect_zero("div_rem.exe");
}

/// REP MOVS/STOS across every length in [1, 70].
///
/// Regression guard for an inline-REP path that accepted any length in [16, 64]
/// but only emitted full 16-byte SIMD chunks — silently dropping the trailing
/// `len & 15` bytes while still zeroing RCX and advancing RSI/RDI. Verified to
/// fail (exit 51) against the pre-fix lowering.
#[test]
fn n1_rep_lengths_exits_zero() {
    run_expect_zero("rep_lengths.exe");
}
