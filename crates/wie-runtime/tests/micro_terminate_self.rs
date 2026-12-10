//! `TerminateProcess(GetCurrentProcess(), code)` ends the session with `code`
//! and never returns to the guest.
//!
//! `micro-exes/out/terminate_self.exe` has a WORKER thread call it, which is the
//! shape that broke: Chromium's `Process::TerminateCurrentProcessImmediately`
//! follows the call with an `int3` backstop, so a handler that returned and let
//! the guest continue turned a deliberate exit into
//! `[FAULT] exc=0x80000003` ("unhandled exception", child exit 1) — the browser
//! read a crashed GPU process instead of a clean exit with its own code.
//!
//! Three claims, all of them needed:
//!
//! * the session ends with the guest's code (7), not with 1 and not with 2;
//! * the termination is an `ExitProcess`, i.e. no fault was recorded — a masked
//!   worker fault would arrive as a `RuntimeStop`;
//! * it ends at all: the fixture's primary waits on the worker with a bounded
//!   timeout and exits 2, so a returning handler fails rather than hangs.

mod common;

use common::micro_exe;
use wie_runtime::EntryTraceTermination;

#[test]
fn a_worker_terminating_its_own_process_ends_the_session_with_its_code() {
    let Some(pe) = micro_exe("terminate_self.exe") else {
        return; // fixture absent: already reported (see tests/common/mod.rs)
    };

    let summary = wie_runtime::run_micro_exe(&pe, 256).expect("terminate_self run");

    match &summary.run.termination {
        EntryTraceTermination::ExitProcess { code } => assert_eq!(
            *code, 7,
            "the session ends with the code the worker passed, not the \
             primary's fallback: {code}"
        ),
        other => panic!("a deliberate terminate must not read as a fault: {other:?}"),
    }
    assert_eq!(
        summary.exit_code,
        Some(7),
        "the exit code a parent would observe"
    );
}
