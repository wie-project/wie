//! A primary thread with nothing to do sleeps until someone sends it something.

mod common;

use common::micro_exe;
use std::time::{Duration, Instant};

const WM_APP: u32 = 0x8000;

/// A message from another host thread (what the window does with an input event)
/// ends the wait, and one that came first is not slept through.
#[test]
fn a_posted_message_ends_the_wait_of_the_primary_thread() {
    const LONG: Duration = Duration::from_secs(30);
    let Some(path) = micro_exe("crt_hello.exe") else {
        return; // fixture absent: already reported (see tests/common/mod.rs)
    };
    let session =
        wie_runtime::RuntimeSession::new(&path, wie_winapi::MessageQueueIdlePolicy::ExitOnIdle)
            .expect("session builds");
    let short = Duration::from_millis(20);
    assert!(
        session.wait_for_message(Some(short)) >= short,
        "nothing came"
    );

    let handle = session.guest_handle();
    let started = Instant::now();
    let poster = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(30));
        handle.post_message(0x1001, WM_APP, 0xDEAD, 0xBEEF);
        handle
    });
    let _waited = session.wait_for_message(Some(LONG));
    let handle = poster.join().expect("poster");
    assert!(started.elapsed() < LONG, "the post ended the wait");

    handle.post_message(0x1001, WM_APP, 1, 0);
    assert!(session.wait_for_message(Some(LONG)) < LONG);
}
