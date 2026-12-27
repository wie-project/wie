//! Host readiness: what wakes the calls that wait for a socket, and what is
//! behind `WSAEventSelect` and `WSAAsyncSelect` (`FD_READ`, `FD_WRITE`,
//! `FD_ACCEPT`, `FD_CLOSE`).
//!
//! A guest that waits for a socket makes no Winsock call meanwhile, so something
//! on the host has to watch it. One thread does it for every session, through
//! `mio`.
//!
//! Notifications are edge-triggered. That is Winsock's own contract: after it
//! reports `FD_READ` or `FD_ACCEPT` it stays quiet until the guest calls the
//! function that re-enables the event (`recv`, `accept`), which is when
//! [`SocketWatch::rearm`] asks for the current state again.

use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};

pub(super) use mio::Interest;
use mio::unix::SourceFd;
use mio::{Events, Poll, Registry, Token};

use super::{FD_ACCEPT_BIT, FD_CLOSE_BIT, FD_MAX_EVENTS, FD_READ_BIT, FD_WRITE_BIT, WSAECONNRESET};
use crate::handles::Hwnd;
use crate::present::MessageQueue;
use crate::pthread::WakeQueue;
use crate::sync_obj::EventObject;

/// The events a watch can report.
pub(super) const WATCHED_EVENTS: u32 =
    1 << FD_READ_BIT | 1 << FD_WRITE_BIT | 1 << FD_ACCEPT_BIT | 1 << FD_CLOSE_BIT;

/// How the guest hears of a socket's network events.
#[derive(Debug, Clone)]
pub(super) enum Announce {
    /// `WSAEventSelect`: the object is signalled, and the guest asks what for.
    Event(Arc<EventObject>),
    /// `WSAAsyncSelect`: one window message per network event.
    Window {
        queue: Arc<Mutex<MessageQueue>>,
        window: Hwnd,
        message: u32,
        socket: u64,
    },
}

impl Announce {
    /// Tell the guest that the `FD_*` event at `bit` occurred with `code`.
    pub(super) fn tell(&self, bit: usize, code: u32) {
        match self {
            Self::Event(event) => event.set(),
            Self::Window {
                queue,
                window,
                message,
                socket,
            } => queue
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                // WSAMAKESELECTREPLY(event, error)
                .push_host(
                    *window,
                    *message,
                    *socket,
                    1 << bit | u64::from(code) << 16,
                    0,
                    0,
                ),
        }
    }
}

/// What a watch hands to `WSAEnumNetworkEvents`.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct Occurred {
    /// `FD_*` bits since the last enumeration.
    pub(super) bits: u32,
    /// `iErrorCode[FD_CLOSE_BIT]`: 0 for a graceful close.
    pub(super) close_code: u32,
}

/// Who the host thread tells about a socket. `closed` carries the Winsock code
/// of a peer that is gone, 0 for a graceful close.
pub(super) trait Listener: Send + Sync {
    fn report(&self, readable: bool, writable: bool, closed: Option<u32>);
}

/// A call that waits for the socket looks for itself what happened.
impl Listener for WakeQueue {
    fn report(&self, _readable: bool, _writable: bool, _closed: Option<u32>) {
        self.wake();
    }
}

/// The side of a [`SocketWatch`] the host thread reaches.
struct Signal {
    mask: u32,
    announce: Announce,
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
}

impl Listener for Signal {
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
            // A window gets no second message for what it has not dealt with.
            if matches!(self.announce, Announce::Window { .. }) {
                bits &= !state.occurred.bits;
            }
            state.occurred.bits |= bits;
            bits
        };
        for bit in (0..FD_MAX_EVENTS).filter(|bit| fresh & 1 << bit != 0) {
            let code = if bit == FD_CLOSE_BIT { closed } else { None };
            self.announce.tell(bit, code.unwrap_or(0));
        }
    }
}

/// A host socket the watcher thread looks at. Dropping it stops that.
pub(super) struct HostWatch {
    /// A duplicate of the socket, so the descriptor `mio` knows stays valid
    /// for exactly as long as the watch.
    fd: OwnedFd,
    token: Token,
    interest: Interest,
    _listener: Arc<dyn Listener>,
}

impl std::fmt::Debug for HostWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostWatch")
            .field("fd", &self.fd)
            .field("interest", &self.interest)
            .finish_non_exhaustive()
    }
}

impl HostWatch {
    /// Tell `listener` whenever `fd` becomes ready for `interest`, and at once
    /// if it already is.
    pub(super) fn start(
        fd: OwnedFd,
        interest: Interest,
        listener: Arc<dyn Listener>,
    ) -> io::Result<Self> {
        let watcher = watcher()?;
        let token = Token(watcher.next_token.fetch_add(1, Ordering::Relaxed));
        watcher.listeners().insert(token, Arc::downgrade(&listener));
        // Built before registering, so an error unwinds through `Drop`.
        let watch = Self {
            fd,
            token,
            interest,
            _listener: listener,
        };
        watcher
            .registry
            .register(&mut SourceFd(&watch.fd.as_raw_fd()), token, interest)?;
        Ok(watch)
    }

    /// Report what is true now once more.
    fn rearm(&self) {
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
}

impl Drop for HostWatch {
    fn drop(&mut self) {
        if let Ok(watcher) = watcher() {
            drop(watcher.listeners().remove(&self.token));
            // Closing the descriptor removes it anyway.
            let _removed = watcher
                .registry
                .deregister(&mut SourceFd(&self.fd.as_raw_fd()));
        }
    }
}

/// The host side of one socket's `WSAEventSelect`.
pub(super) struct SocketWatch {
    host: HostWatch,
    signal: Arc<Signal>,
}

impl std::fmt::Debug for SocketWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SocketWatch")
            .field("host", &self.host)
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
        announce: Announce,
    ) -> io::Result<Self> {
        let signal = Arc::new(Signal {
            mask,
            announce,
            listener,
            state: Mutex::default(),
        });
        let interest = if mask & (1 << FD_WRITE_BIT) != 0 && !listener {
            Interest::READABLE | Interest::WRITABLE
        } else {
            Interest::READABLE
        };
        let host = HostWatch::start(fd, interest, Arc::clone(&signal) as _)?;
        Ok(Self { host, signal })
    }

    /// The guest consumed something: report the event again if there is more.
    pub(super) fn rearm(&self) {
        self.reenable();
        self.host.rearm();
    }

    fn reenable(&self) {
        if matches!(self.signal.announce, Announce::Window { .. }) {
            self.signal.state().occurred.bits &= !(1 << FD_READ_BIT | 1 << FD_ACCEPT_BIT);
        }
    }

    /// Report the socket as readable although the host queue is empty: a
    /// readiness probe already moved what was there into WIE's own queue.
    pub(super) fn report_readable(&self) {
        self.reenable();
        self.signal.report(true, false, None);
    }

    /// Take the events that occurred since the last call.
    pub(super) fn take(&self) -> Occurred {
        std::mem::take(&mut self.signal.state().occurred)
    }
}

type ListenerTable = foldhash::HashMap<Token, Weak<dyn Listener>>;

/// The process-wide host thread and what it watches.
struct Watcher {
    registry: Registry,
    listeners: Mutex<ListenerTable>,
    next_token: AtomicUsize,
}

impl Watcher {
    fn listeners(&self) -> MutexGuard<'_, ListenerTable> {
        self.listeners
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn start() -> io::Result<Arc<Self>> {
        let poll = Poll::new()?;
        let watcher = Arc::new(Self {
            registry: poll.registry().try_clone()?,
            listeners: Mutex::default(),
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
                let listener = self.listeners().get(&event.token()).and_then(Weak::upgrade);
                let Some(listener) = listener else { continue };
                let closed = event
                    .is_read_closed()
                    .then(|| if event.is_error() { WSAECONNRESET } else { 0 });
                listener.report(event.is_readable(), event.is_writable(), closed);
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
