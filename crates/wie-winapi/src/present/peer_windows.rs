//! The windows of every guest process, by `HWND`.
//!
//! Window handles are system-wide on Windows, and a multi-process guest passes
//! them around: Chromium's GPU process creates the window it presents into and
//! the browser process reparents it under its own. Each session keeps its own
//! window records, so what crosses processes lives here: who owns a handle, and
//! which other process's window an *adopted* one now shows in.
//!
//! The registry's lock is taken under a session's state lock and never the
//! other way round.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use super::{PresentChannel, SurfaceFrame, WakeCallback};
use crate::handles::Hwnd;

/// The window an adopted one is shown in, as its publisher reaches it.
#[derive(Clone)]
pub(crate) struct Adopter {
    /// The adopting process's top-level window.
    pub(crate) window: Hwnd,
    /// That process's presenter channel.
    pub(crate) channel: Arc<PresentChannel>,
    /// Wakes that process's presenter.
    pub(crate) wake: Option<WakeCallback>,
}

struct Peer {
    process_id: u32,
    thread_id: u32,
    adopter: Option<Adopter>,
}

static PEERS: LazyLock<Mutex<HashMap<u64, Peer>>> = LazyLock::new(Mutex::default);

fn peers() -> MutexGuard<'static, HashMap<u64, Peer>> {
    PEERS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Record a new window.
pub(crate) fn register(window: u64, process_id: u32, thread_id: u32) {
    peers().insert(
        window,
        Peer {
            process_id,
            thread_id,
            adopter: None,
        },
    );
}

/// Give the adopter of a gone window its own pixels back.
fn abandon(peer: Peer) {
    if let Some(adopter) = peer.adopter {
        adopter.channel.set_covered(adopter.window, false);
    }
}

/// Drop a destroyed window.
pub(crate) fn forget(window: u64) {
    if let Some(peer) = peers().remove(&window) {
        abandon(peer);
    }
}

/// Drop every window of a process that ended.
pub fn forget_process(process_id: u32) {
    for (_, peer) in peers().extract_if(|_, peer| peer.process_id == process_id) {
        abandon(peer);
    }
}

/// `(process id, thread id)` owning `window`, when another process than `caller`
/// does.
pub(crate) fn foreign_owner(window: u64, caller: u32) -> Option<(u32, u32)> {
    peers()
        .get(&window)
        .filter(|peer| peer.process_id != caller)
        .map(|peer| (peer.process_id, peer.thread_id))
}

/// Show `window`, another process's, in `adopter`'s window from now on.
pub(crate) fn adopt(window: u64, adopter: Adopter) {
    if let Some(peer) = peers().get_mut(&window) {
        adopter.channel.set_covered(adopter.window, true);
        peer.adopter = Some(adopter);
    }
}

/// Whether another process adopted `window`.
pub(crate) fn is_adopted(window: u64) -> bool {
    peers()
        .get(&window)
        .is_some_and(|peer| peer.adopter.is_some())
}

/// Publish `frame` in the window that adopted `window`; `false` when none did.
pub(crate) fn publish(window: Hwnd, frame: &SurfaceFrame) -> bool {
    let adopter = peers()
        .get(&window.as_u64())
        .and_then(|peer| peer.adopter.clone());
    let Some(adopter) = adopter else {
        return false;
    };
    let mut frame = frame.clone();
    // Generations are counted per process and the presenter skips a repeated
    // one, so a foreign frame's must not collide with the window's own.
    frame.generation |= 1 << 63;
    frame.clipped = true;
    let (_, should_wake) = adopter.channel.publish_frame(adopter.window, frame);
    if should_wake && let Some(wake) = &adopter.wake {
        wake();
    }
    true
}
