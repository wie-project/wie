//! Host readiness behind `WSAEventSelect`: `FD_READ`, `FD_WRITE`, `FD_ACCEPT`
//! and `FD_CLOSE`.
//!
//! A guest that selected network events parks on its event object and makes no
//! Winsock call until that event fires, so something on the host has to watch
//! the socket. One thread does it for every session, through `mio`.
//!
//! Notifications are edge-triggered. That is Winsock's own contract: after it
//! reports `FD_READ` or `FD_ACCEPT` it stays quiet until the guest calls the
//! function that re-enables the event (`recv`, `accept`), which is when
//! [`SocketWatch::rearm`] asks for the current state again.

use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};

use mio::unix::SourceFd;
use mio::{Events, Interest, Poll, Registry, Token};

use super::{FD_ACCEPT_BIT, FD_CLOSE_BIT, FD_READ_BIT, FD_WRITE_BIT, WSAECONNRESET};
use crate::sync_obj::EventObject;

/// The events a watch can report.
pub(super) const WATCHED_EVENTS: u32 =
    1 << FD_READ_BIT | 1 << FD_WRITE_BIT | 1 << FD_ACCEPT_BIT | 1 << FD_CLOSE_BIT;

/// Runs after the event is set, for a guest that waits on it through the
/// threadpool instead of parking a thread.
pub(super) type PoolWake = Box<dyn Fn() + Send + Sync>;

/// What a watch hands to `WSAEnumNetworkEvents`.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct Occurred {
    /// `FD_*` bits since the last enumeration.
    pub(super) bits: u32,
    /// `iErrorCode[FD_CLOSE_BIT]`: 0 for a graceful close.
    pub(super) close_code: u32,
}

/// The side of a watch the host thread reaches.
struct Signal {
    mask: u32,
    event: Arc<EventObject>,
    pool_wake: PoolWake,
    /// Whether the socket is a listener: readable then means `FD_ACCEPT`.
    listener: bool,
    state: Mutex<SignalState>,
}

#[derive(Debug, Default)]
struct SignalState {
    occurred: Occurred,
    /// `FD_CLOSE` is reported once per selection.
    closed: bool,
    /// So is `FD_WRITE`: sends here never answer `WSAEWOULDBLOCK`, which is
    /// what would re-enable it.
    writable: bool,
}

impl Signal {
    fn state(&self) -> MutexGuard<'_, SignalState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Record what the host reported and signal the event if the guest asked
    /// for any of it.
    fn report(&self, readable: bool, writable: bool, closed: Option<u32>) {
        let fresh = {
            let mut state = self.state();
            let mut bits = 0;
            if readable {
                bits |= 1
                    << if self.listener {
                        FD_ACCEPT_BIT
                    } else {
                        FD_READ_BIT
                    };
            }
            if writable && !std::mem::replace(&mut state.writable, true) {
                bits |= 1 << FD_WRITE_BIT;
            }
            if let Some(code) = closed
                && !std::mem::replace(&mut state.closed, true)
            {
                bits |= 1 << FD_CLOSE_BIT;
                state.occurred.close_code = code;
            }
            bits &= self.mask;
            state.occurred.bits |= bits;
            bits != 0
        };
        if fresh {
            self.event.set();
            (self.pool_wake)();
        }
    }
}

/// One selected socket. Dropping it stops the notifications.
pub(super) struct SocketWatch {
    /// A duplicate of the socket, so the descriptor `mio` knows stays valid
    /// for exactly as long as the watch.
    fd: OwnedFd,
    token: Token,
    interest: Interest,
    signal: Arc<Signal>,
}

impl std::fmt::Debug for SocketWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SocketWatch")
            .field("fd", &self.fd)
            .field("mask", &self.signal.mask)
            .finish_non_exhaustive()
    }
}

impl SocketWatch {
    /// Watch `fd` for the `mask` of `FD_*` events. What is already true is
    /// reported at once, as `WSAEventSelect` does.
    pub(super) fn start(
        fd: OwnedFd,
        listener: bool,
        mask: u32,
        event: Arc<EventObject>,
        pool_wake: PoolWake,
    ) -> io::Result<Self> {
        let watcher = watcher()?;
        let signal = Arc::new(Signal {
            mask,
            event,
            pool_wake,
            listener,
            state: Mutex::default(),
        });
        let token = Token(watcher.next_token.fetch_add(1, Ordering::Relaxed));
        let interest = if mask & (1 << FD_WRITE_BIT) != 0 && !listener {
            Interest::READABLE | Interest::WRITABLE
        } else {
            Interest::READABLE
        };
        watcher.signals().insert(token, Arc::downgrade(&signal));
        // Built before registering, so an error unwinds through `Drop`.
        let watch = Self {
            fd,
            token,
            interest,
            signal,
        };
        watcher
            .registry
            .register(&mut SourceFd(&watch.fd.as_raw_fd()), token, interest)?;
        Ok(watch)
    }

    /// The guest consumed something: report the event again if there is more.
    pub(super) fn rearm(&self) {
        if let Ok(watcher) = watcher() {
            let outcome = watcher.registry.reregister(
                &mut SourceFd(&self.fd.as_raw_fd()),
                self.token,
                self.interest,
            );
            if let Err(error) = outcome {
                tracing::debug!(%error, "socket watch could not be re-armed");
            }
        }
    }

    /// Report the socket as readable although the host queue is empty: a
    /// readiness probe already moved what was there into WIE's own queue.
    pub(super) fn report_readable(&self) {
        self.signal.report(true, false, None);
    }

    /// Take the events that occurred since the last call.
    pub(super) fn take(&self) -> Occurred {
        std::mem::take(&mut self.signal.state().occurred)
    }
}

impl Drop for SocketWatch {
    fn drop(&mut self) {
        if let Ok(watcher) = watcher() {
            drop(watcher.signals().remove(&self.token));
            // Closing the descriptor removes it anyway.
            let _removed = watcher
                .registry
                .deregister(&mut SourceFd(&self.fd.as_raw_fd()));
        }
    }
}

type SignalTable = foldhash::HashMap<Token, Weak<Signal>>;

/// The process-wide host thread and what it watches.
struct Watcher {
    registry: Registry,
    signals: Mutex<SignalTable>,
    next_token: AtomicUsize,
}

impl Watcher {
    fn signals(&self) -> MutexGuard<'_, SignalTable> {
        self.signals.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn start() -> io::Result<Arc<Self>> {
        let poll = Poll::new()?;
        let watcher = Arc::new(Self {
            registry: poll.registry().try_clone()?,
            signals: Mutex::default(),
            next_token: AtomicUsize::new(0),
        });
        let worker = Arc::clone(&watcher);
        // Detached: it serves every session until the process ends.
        drop(
            std::thread::Builder::new()
                .name("wie-sockets".to_owned())
                .spawn(move || worker.run(poll))?,
        );
        Ok(watcher)
    }

    fn run(&self, mut poll: Poll) {
        let mut events = Events::with_capacity(128);
        loop {
            match poll.poll(&mut events, None) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    tracing::warn!(%error, "socket watcher stopped");
                    return;
                }
            }
            for event in &events {
                let signal = self.signals().get(&event.token()).and_then(Weak::upgrade);
                let Some(signal) = signal else { continue };
                let closed = event
                    .is_read_closed()
                    .then(|| if event.is_error() { WSAECONNRESET } else { 0 });
                signal.report(event.is_readable(), event.is_writable(), closed);
            }
        }
    }
}

/// The watcher, started on first use.
fn watcher() -> io::Result<Arc<Watcher>> {
    static WATCHER: OnceLock<Arc<Watcher>> = OnceLock::new();
    if let Some(watcher) = WATCHER.get() {
        return Ok(Arc::clone(watcher));
    }
    // Two first users may both start one; the loser's thread watches nothing.
    let started = Watcher::start()?;
    Ok(Arc::clone(WATCHER.get_or_init(|| started)))
}
