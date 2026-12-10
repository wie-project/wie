//! A worker parked in `GetQueuedCompletionStatus(INFINITE)` sleeps until a
//! peer posts a packet — it does not poll.
//!
//! `micro-exes/out/iocp_park.exe` blocks a worker on a completion port that is
//! empty, has the primary post a packet 100 ms later, and fails (exit 5) if the
//! worker was never woken. The worker is parked before the packet exists, so
//! the post has to end a park that is already in place: a park the runtime
//! never enters (or enters and misses the wake) leaves the guest's handshake to
//! time out instead of hanging the run.

mod common;

use common::micro_exe;
use wie_runtime::EntryTraceTermination;

#[test]
fn a_worker_parked_in_get_queued_completion_status_is_woken_by_a_post() {
    let Some(pe) = micro_exe("iocp_park.exe") else {
        return; // fixture absent: already reported (see tests/common/mod.rs)
    };

    let summary = wie_runtime::run_micro_exe(&pe, 4096).expect("iocp_park run");

    assert_eq!(
        summary.exit_code,
        Some(0),
        "the parked worker must be woken by the post, not by its own timeout: {:?}",
        summary.run.termination
    );
    assert!(
        matches!(
            summary.run.termination,
            EntryTraceTermination::ExitProcess { code: 0 }
        ),
        "the guest must exit on its own: {:?}",
        summary.run.termination
    );
}
