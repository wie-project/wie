//! Tests for the present channel (split out of `mod.rs` for the
//! file-size policy; test files are exempt).

#[cfg(test)]
use super::{ContentRev, DEFAULT_BACKGROUND_COLOR, PresentState, SurfaceFrame};
use crate::gdi32::IRect;
use crate::handles::Hwnd;
use std::sync::Arc;

#[test]
fn deferred_publishes_coalesce_per_dispatch() {
    let mut state = PresentState::new();
    let hwnd = Hwnd::from(7);
    state.ensure_surface(hwnd, 200, 100);

    // Two writes in one dispatch (e.g. BitBlt + window-DC TextOut) each
    // defer a publish for the same HWND.
    state.publish_deferred(hwnd);
    state.publish_deferred(hwnd);

    // Nothing is published until the drain.
    assert!(state.published.is_empty());
    assert_eq!(state.pending_publishes.len(), 1);

    let publish_count = state.drain_pending_publishes();
    assert_eq!(
        publish_count, 1,
        "N deferred writes in one dispatch → 1 publish"
    );
    assert!(state.pending_publishes.is_empty());

    let _frame = state.published.get(&hwnd).expect("frame published");
    // The publish moved the painted buffer into the Arc; the surface is
    // empty and will be handed back by the next ensure_surface (B1).
    assert!(
        state
            .surfaces
            .get(&hwnd)
            .is_some_and(|s| s.pixels.is_empty())
    );
}

#[test]
fn deferred_publish_of_two_hwnds_emits_one_frame_each() {
    let mut state = PresentState::new();
    let hwnd_a = Hwnd::from(1);
    let hwnd_b = Hwnd::from(2);
    state.ensure_surface(hwnd_a, 100, 100);
    state.ensure_surface(hwnd_b, 100, 100);
    state.publish_deferred(hwnd_a);
    state.publish_deferred(hwnd_b);
    assert_eq!(state.drain_pending_publishes(), 2);
    assert!(state.published.contains_key(&hwnd_a));
    assert!(state.published.contains_key(&hwnd_b));
}

#[test]
fn request_host_sync_fires_the_stored_wake() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut state = PresentState::new();
    let fired = Arc::new(AtomicBool::new(false));
    let wake_flag = Arc::clone(&fired);
    state.wake = Some(std::sync::Arc::new(move || {
        wake_flag.store(true, Ordering::SeqCst);
    }));

    state.request_host_sync();

    assert!(
        fired.load(Ordering::SeqCst),
        "request_host_sync must fire the same stored wake the publish path fires"
    );
}

#[test]
fn request_host_sync_without_wake_is_a_no_op() {
    // No wake installed (headless runs): the call must be a silent no-op.
    PresentState::new().request_host_sync();
}

/// Registering a top-level stacks it on TOP of the z-order (the last
/// element) and bumps BOTH revisions — the window-set fingerprint the
/// presenter's reconcile keys on, and the z-order fingerprint.
#[test]
fn register_top_level_stacks_top_and_bumps_both_revs() {
    let mut state = PresentState::new();
    let hwnd_a = Hwnd::from(1);
    let hwnd_b = Hwnd::from(2);

    state.register_top_level(hwnd_a);
    assert_eq!(state.windows_rev, 1);
    assert_eq!(state.z_rev, 1);
    assert_eq!(
        state.z_order,
        vec![hwnd_a],
        "the first top-level is the only row"
    );

    state.register_top_level(hwnd_b);
    assert_eq!(state.windows_rev, 2);
    assert_eq!(state.z_rev, 2);
    assert_eq!(
        state.z_order,
        vec![hwnd_a, hwnd_b],
        "creation order, newest on top (back-to-front)"
    );
}

/// Unregistering a top-level removes it from the z-order and bumps the
/// window-set revision unconditionally (the host must drop the stale
/// window even if the destroy raced a create that never registered).
#[test]
fn unregister_top_level_removes_from_z_order() {
    let mut state = PresentState::new();
    let hwnd_a = Hwnd::from(1);
    let hwnd_b = Hwnd::from(2);
    let hwnd_c = Hwnd::from(3);
    state.register_top_level(hwnd_a);
    state.register_top_level(hwnd_b);
    state.register_top_level(hwnd_c);
    let rev_before = state.z_rev;

    state.unregister_top_level(hwnd_b);

    assert_eq!(
        state.z_order,
        vec![hwnd_a, hwnd_c],
        "the destroyed window is gone"
    );
    assert_eq!(state.windows_rev, 4);
    assert_eq!(
        state.z_rev,
        rev_before + 1,
        "a tracked top-level destroy bumps the z-order revision"
    );
}

/// Unregistering a window never registered still bumps the window-set
/// revision (the host reconcile must run) but leaves the z-order
/// revision alone (nothing re-stacked).
#[test]
fn unregister_unknown_window_bumps_set_rev_only() {
    let mut state = PresentState::new();
    state.register_top_level(Hwnd::from(1));
    let z_rev_before = state.z_rev;

    state.unregister_top_level(Hwnd::from(99));

    assert_eq!(state.windows_rev, 2, "the set rev always bumps");
    assert_eq!(
        state.z_rev, z_rev_before,
        "an untracked destroy cannot re-stack the z-order"
    );
}

/// SetWindowPos HWND_TOP moves a window to the top of the z-order; a
/// window already on top is a no-op that must NOT bump the revision (a
/// spurious bump would re-trigger the host reorder for no change).
#[test]
fn z_order_top_moves_window_to_the_top() {
    let mut state = PresentState::new();
    let hwnd_a = Hwnd::from(1);
    let hwnd_b = Hwnd::from(2);
    let hwnd_c = Hwnd::from(3);
    state.register_top_level(hwnd_a);
    state.register_top_level(hwnd_b);
    state.register_top_level(hwnd_c);
    let rev_before = state.z_rev;

    assert!(state.z_order_to_top(hwnd_a));
    assert_eq!(state.z_order, vec![hwnd_b, hwnd_c, hwnd_a]);
    assert_eq!(state.z_rev, rev_before + 1);

    // Repeating the same move changes nothing.
    assert!(
        !state.z_order_to_top(hwnd_a),
        "a window already on top must not bump z_rev"
    );
    assert_eq!(state.z_rev, rev_before + 1);
    assert_eq!(state.z_order, vec![hwnd_b, hwnd_c, hwnd_a]);
}

/// SetWindowPos HWND_BOTTOM moves a window to the back of the z-order.
#[test]
fn z_order_bottom_moves_window_to_the_back() {
    let mut state = PresentState::new();
    let hwnd_a = Hwnd::from(1);
    let hwnd_b = Hwnd::from(2);
    let hwnd_c = Hwnd::from(3);
    state.register_top_level(hwnd_a);
    state.register_top_level(hwnd_b);
    state.register_top_level(hwnd_c);
    let rev_before = state.z_rev;

    assert!(state.z_order_to_bottom(hwnd_c));
    assert_eq!(state.z_order, vec![hwnd_c, hwnd_a, hwnd_b]);
    assert_eq!(state.z_rev, rev_before + 1);

    // A window already at the back is a no-op.
    assert!(!state.z_order_to_bottom(hwnd_c));
    assert_eq!(state.z_rev, rev_before + 1);
}

/// Z-order operations never touch the window-SET revision: they reorder
/// existing host windows but change no membership, so the reconcile
/// latch must not fire.
#[test]
fn z_reorder_leaves_windows_rev_untouched() {
    let mut state = PresentState::new();
    let hwnd_a = Hwnd::from(1);
    let hwnd_b = Hwnd::from(2);
    state.register_top_level(hwnd_a);
    state.register_top_level(hwnd_b);
    let set_rev = state.windows_rev;

    state.z_order_to_top(hwnd_a);
    state.z_order_to_bottom(hwnd_b);

    assert_eq!(
        state.windows_rev, set_rev,
        "a SetWindowPos z-change never changes the window SET"
    );
}

/// An empty frame for the headless record slot.
fn empty_frame() -> SurfaceFrame {
    SurfaceFrame {
        width: 0,
        stride: 0,
        height: 0,
        pixels: Arc::new(Vec::new()),
        background_color: DEFAULT_BACKGROUND_COLOR,
        region: None,
        generation: 0,
        gpu: None,
        clipped: false,
    }
}

#[test]
fn published_frame_carries_recorded_background_color() {
    let mut state = PresentState::new();
    let hwnd = Hwnd::from(9);
    state.set_background_color(hwnd, 0x00F0_F0F0); // COLOR_BTNFACE
    state.record = Some(Box::new(empty_frame()));
    state.ensure_surface(hwnd, 16, 16);
    state.publish(hwnd);

    let frame = state.published.get(&hwnd).expect("published frame");
    assert_eq!(
        frame.background_color, 0x00F0_F0F0,
        "the frame must carry the owning window's background color"
    );
    let recorded = state.record.as_ref().expect("recorded frame");
    assert_eq!(
        recorded.background_color, 0x00F0_F0F0,
        "the headless record slot carries the background too"
    );
}

#[test]
fn published_frame_defaults_to_white_background() {
    // No erase ever recorded a color: the presenter falls back to
    // COLOR_WINDOW-white (notepad's client, and the headless default).
    let mut state = PresentState::new();
    let hwnd = Hwnd::from(10);
    state.ensure_surface(hwnd, 8, 8);
    state.publish(hwnd);
    let frame = state.published.get(&hwnd).expect("published frame");
    assert_eq!(frame.background_color, 0x00FF_FFFF);
}

#[test]
fn background_filled_frame_has_no_black_pixels() {
    // F2 invariant at the present level: a frame whose surface was
    // erased with its recorded background color (the erase-before-clear
    // guarantee) publishes zero 0x000000 pixels.
    let mut state = PresentState::new();
    let hwnd = Hwnd::from(11);
    let background = 0x00FF_FFFF;
    state.set_background_color(hwnd, background);
    state.ensure_surface(hwnd, 32, 24);
    if let Some(surf) = state.surfaces.get_mut(&hwnd) {
        surf.pixels.fill(background);
    }
    state.record = Some(Box::new(empty_frame()));
    state.publish(hwnd);

    let recorded = state.record.as_ref().expect("recorded frame");
    assert!(
        !recorded.pixels.contains(&0x0000_0000),
        "a background-erased frame must contain no unpainted black pixels"
    );
    assert!(
        recorded.pixels.iter().all(|&px| px == 0x00FF_FFFF),
        "every pixel is the erased background"
    );
}

#[test]
fn black_background_is_legitimate_and_recorded() {
    // A window whose class brush is genuinely black (COLOR_WINDOWTEXT)
    // erases to black — that content is legitimate, and the invariant's
    // "outside legitimately black content" clause excludes it. The frame
    // must still record the black background so the presenter clears
    // with it (never the default white-on-black mismatch).
    let mut state = PresentState::new();
    let hwnd = Hwnd::from(12);
    let black = 0x0000_0000;
    state.set_background_color(hwnd, black);
    state.ensure_surface(hwnd, 8, 8);
    if let Some(surf) = state.surfaces.get_mut(&hwnd) {
        surf.pixels.fill(black);
    }
    state.publish(hwnd);
    let frame = state.published.get(&hwnd).expect("published frame");
    assert_eq!(frame.background_color, 0x0000_0000);
}

/// A paint that writes two disjoint sub-rects must publish a frame whose
/// region is their union — the GPU uploads exactly the repainted area.
///
/// The accumulator starts from the post-publish reset: a fresh surface is
/// fully dirty (`None`) and a partial write must not narrow it, so the
/// scenario seeds one full publish first, then hands the buffer back (the
/// next paint cycle's `ensure_surface`) before the partial writes.
#[test]
fn publish_reports_the_union_of_partial_writes() {
    let mut state = PresentState::new();
    let hwnd = Hwnd::from(20);
    state.ensure_surface(hwnd, 200, 100);
    state.publish(hwnd);
    state.ensure_surface(hwnd, 200, 100);
    // Two writes in one repaint cycle, both via the write-primitive seam
    // (`mark_dirty` is what fill_rect_surface / the BitBlt / the text
    // band call).
    state.mark_dirty(
        hwnd,
        IRect {
            left: 10,
            top: 20,
            right: 60,
            bottom: 50,
        },
    );
    state.mark_dirty(
        hwnd,
        IRect {
            left: 120,
            top: 70,
            right: 180,
            bottom: 90,
        },
    );
    state.publish(hwnd);

    let frame = state.published.get(&hwnd).expect("published frame");
    assert_eq!(
        frame.region,
        Some(IRect {
            left: 10,
            top: 20,
            right: 180,
            bottom: 90
        }),
        "the frame region is the union of the cycle's writes"
    );
    assert_eq!(
        frame.stride, frame.width,
        "the row pitch is the logical width (ADR-0001 padding retired)"
    );
    assert_eq!(
        frame.pixels.len(),
        usize::try_from(frame.stride * frame.height).unwrap_or(0),
        "the pixel bytes still carry the FULL padded frame (region is a hint)"
    );
}

/// A dirty rect covering the whole surface normalizes to `None` (full):
/// a full repaint must take the presenter's zero-copy full-frame upload,
/// not a packed full-size region.
#[test]
fn full_surface_dirty_normalizes_to_none() {
    let mut state = PresentState::new();
    let hwnd = Hwnd::from(21);
    state.ensure_surface(hwnd, 64, 32);
    state.mark_dirty(
        hwnd,
        IRect {
            left: 0,
            top: 0,
            right: 64,
            bottom: 32,
        },
    );
    state.publish(hwnd);
    let frame = state.published.get(&hwnd).expect("published frame");
    assert_eq!(
        frame.region, None,
        "a whole-surface repaint is a full frame"
    );
}

/// A publish with NO recorded writes emits a FULL frame (region None): a
/// direct full-surface writer such as the D3D9 Present handler writes the
/// whole surface without marking partial rects, so "nothing recorded"
/// cannot be distinguished from "everything changed" — the hint must
/// never under-report.
#[test]
fn publish_without_recorded_writes_is_full() {
    let mut state = PresentState::new();
    let hwnd = Hwnd::from(22);
    state.ensure_surface(hwnd, 16, 16);
    state.publish(hwnd);
    let first = state.published.get(&hwnd).expect("published frame");
    assert_eq!(first.region, None, "a fresh surface is full");

    // A second publish with no writes (the D3D9 pattern — the surface was
    // written directly, no marks recorded) is full too: the buffer is
    // handed back and published without any `mark_dirty` call.
    state.ensure_surface(hwnd, 16, 16);
    state.publish(hwnd);
    let second = state.published.get(&hwnd).expect("published frame");
    assert_eq!(
        second.region, None,
        "an unmarked publish must fall back to full, never to an empty region"
    );
}

/// `publish` resets the dirty accumulator: the NEXT cycle's writes start
/// a fresh region instead of accumulating the previous one.
#[test]
fn publish_resets_the_dirty_accumulator() {
    let mut state = PresentState::new();
    let hwnd = Hwnd::from(23);
    state.ensure_surface(hwnd, 100, 100);
    state.publish(hwnd);
    assert_eq!(
        state.surfaces.get(&hwnd).expect("surface").dirty,
        Some(IRect::empty()),
        "the dirty accumulator resets to 'nothing' after a publish"
    );
    // The next write produces a region that starts from scratch.
    state.ensure_surface(hwnd, 100, 100);
    state.mark_dirty(
        hwnd,
        IRect {
            left: 40,
            top: 40,
            right: 55,
            bottom: 55,
        },
    );
    state.publish(hwnd);
    let frame = state.published.get(&hwnd).expect("published frame");
    assert_eq!(
        frame.region,
        Some(IRect {
            left: 40,
            top: 40,
            right: 55,
            bottom: 55
        }),
        "the second cycle's region carries only its own write"
    );
}

/// A new surface is dirty `None` (full): its content is unknown until the
/// first paint, so the first publish must always upload everything.
#[test]
fn new_surface_is_dirty_full() {
    let mut state = PresentState::new();
    let hwnd = Hwnd::from(24);
    state.ensure_surface(hwnd, 32, 32);
    assert_eq!(
        state.surfaces.get(&hwnd).expect("surface").dirty,
        None,
        "a freshly created surface is fully dirty"
    );
}

/// The hand-back keeps the composite accumulating across publishes, and
/// in the steady state it is zero-ALLOC, not zero-copy: the presenter
/// channel pins a clone of every published frame (the host takes it
/// without the big lock, at any time), so the published Arc can no longer
/// be unwrapped on the next paint. The recycled allocation is the
/// DISPLACED channel slot: publishing frame N+1 frees the channel's
/// frame-N clone, which lands in the spare pool and comes back as the
/// next paint base — the very first cycle still pays one clone.
#[test]
fn hand_back_moves_the_published_buffer_zero_copy() {
    let mut state = PresentState::new();
    let hwnd = Hwnd::from(30);
    state.ensure_surface(hwnd, 64, 32);
    // Paint a recognizable pattern, then publish: the buffer leaves the
    // surface and lands in the published Arc plus the channel's slot
    // clone (a refcount bump, not a copy).
    if let Some(surf) = state.surfaces.get_mut(&hwnd) {
        for (i, px) in surf.pixels.iter_mut().enumerate() {
            *px = u32::try_from(i % 7 + 1).unwrap_or(0);
        }
    }
    state.publish(hwnd);
    let published_ptr = state
        .published
        .get(&hwnd)
        .expect("published frame")
        .pixels
        .as_ptr();

    // First paint cycle: the channel pins its clone, so `try_unwrap`
    // fails and no spare exists yet — the fallback CLONES (one alloc,
    // first cycle only). The composite still accumulates.
    state.ensure_surface(hwnd, 64, 32);
    assert_eq!(state.hand_back_unwrap, 0, "the channel pins every frame");
    assert_eq!(
        state.hand_back_clone, 1,
        "no spare yet: one first-cycle clone"
    );
    let surface = state.surfaces.get(&hwnd).expect("surface");
    assert!(
        surface.pixels.iter().any(|&px| px != 0),
        "the reclaimed buffer carries the previously painted content"
    );
    // The published map is empty until the repaint republishes: a
    // presenter take in this window sees None and skips (the old content
    // is being replaced); the next publish re-adds before waking it.
    assert!(
        !state.published.contains_key(&hwnd),
        "the reclaimed entry is gone until the repaint republishes"
    );

    // Republish: the clone flows through a fresh Arc, and the channel's
    // displaced slot (the FIRST frame, still holding the original
    // allocation) lands in the spare pool.
    state.publish(hwnd);
    let republished = state.published.get(&hwnd).expect("republished frame");
    assert_ne!(
        republished.pixels.as_ptr(),
        published_ptr,
        "the republish wraps the cloned buffer in a new Arc"
    );

    // Second paint cycle: `try_unwrap` fails again (the channel pins the
    // new frame), but the displaced first-frame buffer is now a spare —
    // the hand-back takes it with NO clone and NO allocation, and the
    // original published allocation comes back as the paint base.
    state.ensure_surface(hwnd, 64, 32);
    assert_eq!(
        state.hand_back_clone, 1,
        "steady-state hand-backs recycle spares"
    );
    let surface = state.surfaces.get(&hwnd).expect("surface");
    assert_eq!(
        surface.pixels.as_ptr(),
        published_ptr,
        "the displaced channel slot's allocation returns as the paint base"
    );
    assert!(
        surface.pixels.iter().any(|&px| px != 0),
        "the spare carries the painted content (the composite keeps accumulating)"
    );
}

/// Every publish wraps its buffer in a FRESH Arc allocation: the
/// presenter's `Arc::ptr_eq` present-skip compares consecutive takes, and
/// a repaint must never be mistaken for an unchanged frame. Both Arcs are
/// kept alive here so the comparison is deterministic (a freed Arc's
/// address can be reused by the allocator, so comparing against one would
/// be flaky).
#[test]
fn each_publish_wraps_the_buffer_in_a_fresh_arc() {
    let mut state = PresentState::new();
    let hwnd = Hwnd::from(32);
    state.ensure_surface(hwnd, 64, 32);
    state.publish(hwnd);
    // The presenter's take_frame clone: holds the first frame's Arc alive
    // while the second publish runs (it also forces the clone fallback on
    // the reclaim below, which this test does not assert on).
    let first: Arc<Vec<u32>> = Arc::clone(&state.published.get(&hwnd).expect("first frame").pixels);

    state.ensure_surface(hwnd, 64, 32);
    state.publish(hwnd);
    let second = state
        .published
        .get(&hwnd)
        .expect("second frame")
        .pixels
        .clone();
    assert!(
        !Arc::ptr_eq(&first, &second),
        "a republish always allocates a new Arc — the ptr_eq present-skip never misfires"
    );
}

/// The fallback CLONES when the host still holds the published Arc (the
/// presenter's take_frame clone, or the app's last-presented keep-alive):
/// the scratch buffer is a fresh allocation carrying the same pixels, so
/// the composite still accumulates — at the cost of one copy.
#[test]
fn hand_back_clones_when_the_host_still_holds_the_frame() {
    let mut state = PresentState::new();
    let hwnd = Hwnd::from(31);
    state.ensure_surface(hwnd, 64, 32);
    if let Some(surf) = state.surfaces.get_mut(&hwnd) {
        for (i, px) in surf.pixels.iter_mut().enumerate() {
            *px = u32::try_from(i % 7 + 1).unwrap_or(0);
        }
    }
    state.publish(hwnd);
    // The presenter's take_frame clones the SurfaceFrame, bumping the
    // pixel Arc's refcount — that clone (or the keep-alive) is exactly the
    // documented blocker that forces the fallback.
    let held: Arc<Vec<u32>> = Arc::clone(&state.published.get(&hwnd).expect("published").pixels);
    let published_ptr = state
        .published
        .get(&hwnd)
        .expect("published")
        .pixels
        .as_ptr();

    state.ensure_surface(hwnd, 64, 32);
    assert_eq!(state.hand_back_unwrap, 0);
    assert_eq!(state.hand_back_clone, 1);
    let surface = state.surfaces.get(&hwnd).expect("surface");
    assert_ne!(
        surface.pixels.as_ptr(),
        published_ptr,
        "the clone fallback allocates a fresh buffer"
    );
    assert_eq!(
        surface.pixels, *held,
        "the cloned buffer carries the same pixels (the composite keeps accumulating)"
    );
}

/// A stale top-level (content revision ahead of its last published
/// revision) is republished by `reconcile_and_publish`; the last-published
/// revision catches up, so the same window is then skipped.
#[test]
fn reconcile_publishes_stale_top_levels_and_advances_their_rev() {
    let mut state = PresentState::new();
    let hwnd = Hwnd::from(40);
    state.ensure_surface(hwnd, 32, 16);
    // Paint recognizable content so the reconcile's republish carries it.
    if let Some(surf) = state.surfaces.get_mut(&hwnd) {
        surf.pixels.fill(0x00FF_FFFF);
    }
    state.revisions.content_rev.insert(hwnd, ContentRev(3));
    state
        .revisions
        .last_published_rev
        .insert(hwnd, ContentRev(2));

    assert_eq!(
        state.reconcile_and_publish(),
        1,
        "the stale top-level is republished once"
    );
    assert!(state.published.contains_key(&hwnd));
    assert_eq!(
        state.revisions.last_published_rev.get(&hwnd),
        Some(&ContentRev(3)),
        "the last-published revision catches up to the content revision"
    );

    assert_eq!(
        state.reconcile_and_publish(),
        0,
        "a caught-up window is skipped until the next mutation"
    );
}

/// A window with no `content_rev` entry was never mutated — the reconcile
/// diff iterates the mutation set, not the window registry.
#[test]
fn reconcile_ignores_windows_without_a_content_revision() {
    let mut state = PresentState::new();
    let hwnd = Hwnd::from(41);
    state.ensure_surface(hwnd, 8, 8);
    state.publish(hwnd);
    assert_eq!(state.reconcile_and_publish(), 0);
}

/// T4.3 — the gated-off default path must not spawn a render thread.
///
/// The default path is the one every headless run takes (all `RuntimeSession`
/// tests, the whole micro-suite, `trace`): `PresentState` is built through
/// `Default` → `PresentChannel::new` → `CapturePipeline::new`, which starts the
/// gate `AtomicBool::new(false)`, and `wie-winapi` reads no env var for it —
/// the only write site is `set_capture_enabled(true)`, reachable from
/// `GuestHandle::enable_capture_stream`, which only the GUI host and the
/// dedicated capture test call. So the D3D9 handlers rasterize inline and this
/// emu-thread sink publishes, with `present/` spawning nothing.
///
/// A second render thread reintroduced on this path (the commit thread removed
/// 2026-09-25, or an always-on capture stream) trips the counter assertions —
/// before this test, nothing asserted the absence. The reach of the assertion
/// is `spawn_render_thread`: it sees every thread `present/` creates, so a
/// thread created anywhere else would have to be counted there to be caught.
#[test]
fn default_present_path_spawns_no_render_thread() {
    let spawned_before = super::render_threads_spawned();
    let live_before = super::render_threads_live();

    let mut state = PresentState::new();
    assert!(
        !state.channel.capture_enabled(),
        "a fresh PresentState starts with the capture gate closed"
    );
    let hwnd = Hwnd::from(50);
    state.ensure_surface(hwnd, 64, 64);
    state.publish(hwnd);

    assert!(
        state.published.contains_key(&hwnd),
        "the emu-thread sink published the frame"
    );
    assert_eq!(
        state.channel.capture_frames(),
        0,
        "no frame was replayed on a render thread"
    );
    assert_eq!(
        super::render_threads_spawned(),
        spawned_before,
        "the default present path must not spawn a render thread"
    );
    assert_eq!(
        super::render_threads_live(),
        live_before,
        "and must leave none running"
    );
}

/// The positive control for the absence assertion above: the counters do move
/// when a streamer spawns, so `default_present_path_spawns_no_render_thread`
/// cannot pass vacuously. One streamer is exactly one render thread — a second
/// thread beside it would read as `live_before + 2`.
#[test]
fn spawned_streamer_is_one_counted_render_thread_and_leaves_the_gate_closed() {
    let spawned_before = super::render_threads_spawned();
    let live_before = super::render_threads_live();
    let channel = Arc::new(super::PresentChannel::new());

    let streamer = super::spawn_capture_streamer(Arc::clone(&channel), Box::new(|| {}))
        .expect("the capture render thread spawns");

    assert_eq!(
        super::render_threads_spawned(),
        spawned_before + 1,
        "spawning a streamer is counted"
    );
    assert_eq!(
        super::render_threads_live(),
        live_before + 1,
        "one streamer is exactly one render thread"
    );
    assert!(
        !channel.capture_enabled(),
        "spawning the thread must not arm the gate — the caller arms it"
    );
    channel.set_capture_enabled(true);
    assert!(channel.capture_enabled(), "the armed gate is observable");

    drop(streamer);
    assert_eq!(
        super::render_threads_live(),
        live_before,
        "dropping the handle stops and joins the thread"
    );
}

/// A stale top-level with NO surface still catches up: the publish is a
/// no-op, but the revision must not stay stale forever — an idle loop
/// would otherwise republish it on every boundary.
#[test]
fn reconcile_catches_up_revisions_even_without_a_surface() {
    let mut state = PresentState::new();
    let hwnd = Hwnd::from(42);
    state.revisions.content_rev.insert(hwnd, ContentRev(1));

    assert_eq!(state.reconcile_and_publish(), 1);
    assert!(
        !state.published.contains_key(&hwnd),
        "no surface means nothing to publish"
    );
    assert_eq!(
        state.revisions.last_published_rev.get(&hwnd),
        Some(&ContentRev(1))
    );
    assert_eq!(state.reconcile_and_publish(), 0);
}

/// `unregister_top_level` drops a destroyed window's revision
/// bookkeeping: it must not stay stale (an idle reconcile would
/// republish its ghost surface) or leak its entries.
#[test]
fn unregister_top_level_drops_the_revision_bookkeeping() {
    let mut state = PresentState::new();
    let hwnd = Hwnd::from(43);
    state.revisions.content_rev.insert(hwnd, ContentRev(5));
    state
        .revisions
        .last_published_rev
        .insert(hwnd, ContentRev(5));

    state.unregister_top_level(hwnd);

    assert!(!state.revisions.content_rev.contains_key(&hwnd));
    assert!(!state.revisions.last_published_rev.contains_key(&hwnd));
}

/// A full-surface painter (a D3D9/GL present) replaces every pixel, so the
/// hand-back must NOT copy the previous frame into the new paint base — that
/// copy was one full-surface memcpy per frame at 1080p. The partial-painter
/// path must keep doing it: it reads the base it does not write.
#[test]
fn full_repaint_hand_back_skips_the_previous_frame_copy() {
    let hwnd = Hwnd::from(0x5150);
    let mut state = PresentState::new();
    // Cycle 1: paint a recognisable pattern and publish (which empties the
    // surface by moving its buffer into the published Arc).
    state.ensure_surface(hwnd, 64, 32);
    if let Some(surface) = state.surfaces.get_mut(&hwnd) {
        surface.pixels.fill(0x00AB_CDEF);
    }
    state.publish(hwnd);
    assert!(
        state
            .surfaces
            .get(&hwnd)
            .is_some_and(|s| s.pixels.is_empty()),
        "publish moves the buffer out"
    );

    // Cycle 2, full repaint: the base must not carry cycle 1's pixels.
    state.ensure_surface_for_full_repaint(hwnd, 64, 32);
    let surface = state.surfaces.get(&hwnd).expect("surface");
    assert_eq!(surface.pixels.len(), 64 * 32);
    assert!(
        surface.pixels.iter().all(|&px| px == 0),
        "a full repaint does not inherit the previous frame"
    );
}

#[test]
fn partial_hand_back_still_carries_the_previous_frame() {
    let hwnd = Hwnd::from(0x5151);
    let mut state = PresentState::new();
    state.ensure_surface(hwnd, 64, 32);
    if let Some(surface) = state.surfaces.get_mut(&hwnd) {
        surface.pixels.fill(0x0012_3456);
    }
    state.publish(hwnd);

    // Cycle 2, partial painter: the base is the previous frame, unchanged.
    state.ensure_surface(hwnd, 64, 32);
    let surface = state.surfaces.get(&hwnd).expect("surface");
    assert!(
        surface.pixels.iter().all(|&px| px == 0x0012_3456),
        "a partial painter reads the base, so the hand-back keeps it"
    );
}

/// A redraw that re-reads a frame the host already presented must not consume
/// the wake of the *next* publish.
///
/// This is the Notepad typing latency, pinned: the presenter re-takes the
/// latest slot on every redraw it is asked for (a caret blink, a coalesced
/// request), and none of those may count as a drain of a later publish.
#[test]
fn re_taking_a_presented_frame_leaves_the_next_publish_woken() {
    let channel = super::PresentChannel::new();
    let hwnd = Hwnd::from(0x77);

    let mut frame = empty_frame();
    frame.width = 4;
    frame.height = 2;
    frame.stride = 4;
    frame.pixels = Arc::new(vec![0x0011_2233; 8]);

    let (_, wake) = channel.publish_frame(hwnd, frame.clone());
    assert!(wake, "the first publish has nothing pending and wakes");
    assert!(channel.take_frame(hwnd).is_some(), "the presenter takes it");

    // Two redraws with no publish behind them — exactly what a caret blink
    // and a coalesced request look like. Both get the frame back (the
    // `Arc::ptr_eq` present-skip needs it) and neither is a drain.
    assert!(
        channel.take_frame(hwnd).is_some(),
        "a re-take returns the frame"
    );
    assert!(channel.take_frame(hwnd).is_some(), "and again");

    let (_, wake) = channel.publish_frame(hwnd, frame.clone());
    assert!(
        wake,
        "a publish with nothing pending must wake the presenter, whatever the \
         host did with the frame before it"
    );
}

/// The spare pool keeps TWO buffers per hwnd and drains them oldest-first.
///
/// This is the zero-alloc hand-back, pinned: in steady state two pixel
/// buffers circulate per window — one is the paint base's previous life (the
/// displaced published/channel Arc), the other is still pinned by the host's
/// last-presented keep-alive and only returns once the NEXT frame is
/// presented. A single-slot pool overwrote the first return with the second,
/// so the next `ensure_surface` found no spare and paid a fresh
/// `vec![0; needed]` (an alloc + memset per frame) — the "reuse the
/// per-frame allocations" item on the Notepad page.
#[test]
fn spare_pool_rotates_two_buffers_per_hwnd() {
    let mut state = PresentState::new();
    let hwnd = Hwnd::from(0x78);
    // Only a window with a frame has buffers to return.
    for hwnd in [hwnd, Hwnd::from(0x79)] {
        state.ensure_surface(hwnd, 4, 2);
        state.publish(hwnd);
    }
    let channel = state.channel_arc();

    // Two returns before the guest's next paint: the displaced published
    // frame (stored by `publish`) and the buffer the host released after
    // presenting the newer frame (stored by `store_spare_buffer`).
    channel.store_spare(hwnd, vec![0xA; 8]);
    channel.store_spare(hwnd, vec![0xB; 8]);

    assert_eq!(
        channel.take_spare(hwnd),
        Some(vec![0xA; 8]),
        "the oldest spare is consumed first"
    );
    assert_eq!(
        channel.take_spare(hwnd),
        Some(vec![0xB; 8]),
        "the second spare survived the first store — no overwrite, no re-alloc"
    );
    assert_eq!(channel.take_spare(hwnd), None, "the pool is drained");

    // A third return ahead of any take drops the oldest, never grows.
    channel.store_spare(hwnd, vec![0xC; 8]);
    channel.store_spare(hwnd, vec![0xD; 8]);
    channel.store_spare(hwnd, vec![0xE; 8]);
    assert_eq!(
        channel.take_spare(hwnd),
        Some(vec![0xD; 8]),
        "the bounded pool dropped the oldest (C), not the newest"
    );
    assert_eq!(channel.take_spare(hwnd), Some(vec![0xE; 8]));
    assert_eq!(channel.take_spare(hwnd), None);

    // Per-hwnd isolation: another window's pool is untouched.
    channel.store_spare(hwnd, vec![0xF; 8]);
    channel.store_spare(Hwnd::from(0x79), vec![0x1; 4]);
    assert_eq!(channel.take_spare(Hwnd::from(0x79)), Some(vec![0x1; 4]));
    assert_eq!(
        channel.take_spare(Hwnd::from(0x79)),
        None,
        "one window's spares never satisfy another's hand-back"
    );
    assert_eq!(channel.take_spare(hwnd), Some(vec![0xF; 8]));
}

#[test]
fn first_frame_per_hwnd_tracks_has_frame_and_always_wakes() {
    let channel = super::PresentChannel::new();
    let hwnd_a = Hwnd::from(0x80);
    let hwnd_b = Hwnd::from(0x81);
    let frame = empty_frame();

    assert!(!channel.has_frame(hwnd_a));
    assert!(!channel.has_frame(hwnd_b));
    assert_eq!(channel.first_frame_rev(), 0);

    // First publish for `a`: bumps `first_frame_rev`, sets `has_frame(a)`, wakes.
    let (_, wake_a1) = channel.publish_frame(hwnd_a, frame.clone());
    assert!(wake_a1);
    assert!(channel.has_frame(hwnd_a));
    assert!(!channel.has_frame(hwnd_b));
    assert_eq!(channel.first_frame_rev(), 1);

    // Second publish for `a` while first is still untaken: `first_frame_rev`
    // does not change, and normal pending-frame coalescing suppresses wake.
    let (_, wake_a2) = channel.publish_frame(hwnd_a, frame.clone());
    assert!(!wake_a2);
    assert_eq!(channel.first_frame_rev(), 1);

    // First publish for `b` while `a` still has a pending frame: must still
    // bump `first_frame_rev` and wake so the host reconciles `b`.
    let (_, wake_b1) = channel.publish_frame(hwnd_b, frame);
    assert!(wake_b1);
    assert!(channel.has_frame(hwnd_b));
    assert_eq!(channel.first_frame_rev(), 2);
}

/// A frame nobody takes (a window with no host window) must not suppress the
/// wake of another window's publishes.
#[test]
fn an_untaken_frame_does_not_gate_another_window() {
    let channel = super::PresentChannel::new();
    let (stuck, live) = (Hwnd::from(0x90), Hwnd::from(0x91));
    let frame = empty_frame();
    drop(channel.publish_frame(stuck, frame.clone()));
    drop(channel.publish_frame(live, frame.clone()));
    assert!(channel.take_frame(live).is_some());
    let (_, wake) = channel.publish_frame(live, frame.clone());
    assert!(wake, "the live window's own slot was drained");
    let (_, wake) = channel.publish_frame(live, frame);
    assert!(!wake, "its pending frame already woke the host");
}

/// A closed window keeps nothing, and a buffer the host still had on screen is
/// not kept for it either.
#[test]
fn a_closed_window_leaves_no_pictures_behind() {
    let mut state = PresentState::new();
    let (closed, open) = (Hwnd::from(1), Hwnd::from(2));
    for hwnd in [closed, open] {
        state.ensure_surface(hwnd, 100, 100);
        state.publish(hwnd);
    }
    let channel = state.channel_arc();
    channel.store_spare(closed, vec![0; 8]);
    state.publish_deferred(closed);

    state.forget_window(closed);
    channel.store_spare(closed, vec![0; 8]);

    assert_eq!(state.drain_pending_publishes(), 0);
    assert!(channel.take_frame(closed).is_none());
    assert!(channel.take_spare(closed).is_none());
    assert!(!state.surfaces.contains_key(&closed) && !state.published.contains_key(&closed));
    assert!(channel.take_frame(open).is_some());
}
