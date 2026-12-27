//! Headless capture must stop at the **first published frame**.
//!
//! `--screenshot` used to return from [`run_windowed`] only on
//! `WaitingForMessage` — the guest blocking in GetMessage — so a guest that
//! drains its queue with PeekMessage (the shape of every Qt app, e.g.
//! Audacity) never returned: the capture code below the loop was unreachable
//! and no screenshot was ever written, no matter how many frames the guest
//! published. This test pins the fix: a PeekMessage-spinning guest that
//! paints one frame ends the headless run at that frame.
//!
//! The same mechanism carries `--screenshot-on-frame N`: the stop arms at the
//! Nth published frame instead of the first (default 1), headless and windowed
//! alike. The second test pins that with a guest that publishes many frames.

mod common;

use std::time::Duration;

use common::micro_exe;
use wie_runtime::{GuiControl, GuiOutcome, run_windowed};

/// How long the capture may take. Covers session build, the guest's
/// window/paint round trip and the pump quantum the first frame lands in;
/// deliberately loose because it asserts "bounded", not a benchmark.
const CAPTURE_BOUND: Duration = Duration::from_secs(30);

/// A guest that paints but never blocks in GetMessage still ends a headless
/// run, and the frame it painted is the one the capture takes.
#[test]
fn headless_capture_stops_on_first_published_frame() {
    let Some(path) = micro_exe("gui_paint_spin.exe") else {
        return; // fixture absent: already reported (see tests/common/mod.rs)
    };

    let (tx, rx) = std::sync::mpsc::channel::<
        Result<(Result<GuiOutcome, String>, Option<(u32, u32)>), String>,
    >();
    let runner = std::thread::spawn(move || {
        let built = wie_runtime::RuntimeSession::new(
            &path,
            wie_winapi::MessageQueueIdlePolicy::YieldOnIdle,
        );
        let Ok(mut session) = built else {
            drop(tx.send(Err("session build failed".into())));
            return;
        };
        let handle = session.guest_handle();
        // Headless shape: the caller wants control back at the capture point.
        let control = GuiControl::new();
        control
            .wait_for_input
            .store(false, std::sync::atomic::Ordering::Relaxed);

        let outcome = run_windowed(&mut session, &control).map_err(|e| e.to_string());
        let frame = handle
            .first_guest_window_handle()
            .and_then(|hwnd| handle.take_frame(hwnd))
            .map(|frame| (frame.width, frame.height));
        drop(tx.send(Ok((outcome, frame))));
    });

    let collected = rx
        .recv_timeout(CAPTURE_BOUND)
        .expect("headless capture must stop at the first published frame, not spin forever");
    runner.join().expect("runner thread");

    let (outcome, frame) = collected.expect("session must run");
    let outcome = outcome.expect("the session must not fail");
    assert!(
        matches!(outcome, GuiOutcome::WaitingForMessage),
        "the capture point must read as WaitingForMessage, got {outcome:?}"
    );
    assert_eq!(
        frame,
        Some((320, 200)),
        "the frame the guest painted must be published and takeable"
    );
}

/// The armed stop fires at the Nth published frame, not the first.
///
/// `gui_d3d9_bench` presents in a bare loop (a frame per `Present`) and exits
/// after its frame budget (default 300), so the outcome discriminates the two
/// behaviours: with the frame-5 stop armed the run must unwind at the capture
/// point (`WaitingForMessage`) while the guest is still well short of its
/// frame budget; a stop that fires at frame 1 (or never) either ends too
/// early with one frame published or lets the guest run to `Exited(0)`.
#[test]
fn headless_capture_stops_on_frame_n() {
    let Some(path) = micro_exe("gui_d3d9_bench.exe") else {
        return; // fixture absent: already reported (see tests/common/mod.rs)
    };

    let (tx, rx) = std::sync::mpsc::channel::<Result<(Result<GuiOutcome, String>, u64), String>>();
    let runner = std::thread::spawn(move || {
        let built = wie_runtime::RuntimeSession::new(
            &path,
            wie_winapi::MessageQueueIdlePolicy::YieldOnIdle,
        );
        let Ok(mut session) = built else {
            drop(tx.send(Err("session build failed".into())));
            return;
        };
        let handle = session.guest_handle();
        let control = GuiControl::new();
        control
            .wait_for_input
            .store(false, std::sync::atomic::Ordering::Relaxed);
        control
            .screenshot_frame
            .store(5, std::sync::atomic::Ordering::Relaxed);

        let outcome = run_windowed(&mut session, &control).map_err(|e| e.to_string());
        drop(tx.send(Ok((outcome, handle.published_frames()))));
    });

    let collected = rx
        .recv_timeout(CAPTURE_BOUND)
        .expect("headless capture must stop at frame 5, not spin to the frame budget");
    runner.join().expect("runner thread");

    let (outcome, published) = collected.expect("session must run");
    let outcome = outcome.expect("the session must not fail");
    assert!(
        matches!(outcome, GuiOutcome::WaitingForMessage),
        "the capture point must read as WaitingForMessage, got {outcome:?}"
    );
    assert!(
        (5..300).contains(&published),
        "the stop must land after frame 5 and before the guest's own exit at its budget, got {published}"
    );
}
