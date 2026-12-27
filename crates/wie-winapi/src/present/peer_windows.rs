//! The windows of every guest process, by `HWND`.
//!
//! Window handles are system-wide on Windows, and a multi-process guest passes
//! them around: Chromium's GPU process creates the window it presents into and
//! the browser process reparents it under its own. Each session keeps its own
//! window records, so what crosses processes lives here: who owns a handle, how
//! to read and message that owner, and which other process's window an *adopted*
//! one now shows in.
//!
//! The registry's lock is taken under a session's state lock and never the
//! other way round.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use super::window_mirror::MirrorWindow;
use super::{MessageQueue, PresentChannel, SurfaceFrame, WakeCallback};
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
    /// Its owner (`GWLP_HWNDPARENT`), or 0.
    owner: u64,
    link: Link,
}

/// How other processes reach the one that owns a window. Neither end needs that
/// session's state lock.
#[derive(Clone)]
pub(crate) struct Link {
    /// Its presenter channel, whose mirror has the window records.
    pub(crate) channel: Arc<PresentChannel>,
    /// Its message queues.
    pub(crate) queue: Arc<Mutex<MessageQueue>>,
}

static PEERS: LazyLock<Mutex<HashMap<u64, Peer>>> = LazyLock::new(Mutex::default);

fn peers() -> MutexGuard<'static, HashMap<u64, Peer>> {
    PEERS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Record a new window.
pub(crate) fn register(window: u64, process_id: u32, thread_id: u32, link: Link) {
    peers().insert(
        window,
        Peer {
            process_id,
            thread_id,
            adopter: None,
            owner: 0,
            link,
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

fn foreign_link(window: u64, caller: u32) -> Option<Link> {
    peers()
        .get(&window)
        .filter(|peer| peer.process_id != caller)
        .map(|peer| peer.link.clone())
}

/// The record of `window`, when another process than `caller` owns it.
pub(crate) fn foreign_window(window: u64, caller: u32) -> Option<MirrorWindow> {
    foreign_link(window, caller)?
        .channel
        .mirror_windows(|all| {
            all.iter()
                .find(|record| record.handle.as_u64() == window)
                .cloned()
        })?
}

/// The top-level windows of every process but `caller`, oldest first.
pub(crate) fn foreign_top_levels(caller: u32) -> Vec<u64> {
    let mut windows: Vec<u64> = peers()
        .iter()
        .filter(|(_, peer)| peer.process_id != caller)
        .map(|(&window, _)| window)
        .collect();
    windows.sort_unstable();
    windows.retain(|&window| {
        foreign_window(window, caller).is_some_and(|record| record.parent == Hwnd::NULL)
    });
    windows
}

/// Queue a message for `window`; `false` when no other process than `caller`
/// owns it.
pub(crate) fn post(window: u64, caller: u32, message: u32, word: u64, long: u64) -> bool {
    let Some(link) = foreign_link(window, caller) else {
        return false;
    };
    link.queue
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push_host(Hwnd::from(window), message, word, long, 0, 0);
    true
}

/// Record the owner of `window`, by whichever process sets it: a game owned by
/// its editor's window says so itself.
pub(crate) fn set_owner(window: u64, owner: u64) {
    if let Some(peer) = peers().get_mut(&window) {
        peer.owner = owner;
    }
}

/// The owner of `window` when that is another process's window: the host keeps
/// `window` above it.
#[must_use]
pub fn owner_across_processes(window: u64) -> Option<u64> {
    let peers = peers();
    let peer = peers.get(&window)?;
    let owner = peers.get(&peer.owner)?;
    (owner.process_id != peer.process_id).then_some(peer.owner)
}

/// The owner of `window`, when another process than `caller` owns the window.
pub(crate) fn foreign_window_owner(window: u64, caller: u32) -> Option<u64> {
    peers()
        .get(&window)
        .filter(|peer| peer.process_id != caller)
        .map(|peer| peer.owner)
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
