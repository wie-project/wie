//! Waiting for sockets with no lock held.
//!
//! `select`, `WSAPoll` and the blocking `accept` and receives look at their
//! sockets, and if there is nothing they park the guest thread on a queue that
//! the socket watcher wakes. The handler then runs again and looks once more.

use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;

use super::connect::ConnectAttempt;
use super::watch::{HostWatch, Interest};
use super::{HostSocket, POLLERR, POLLHUP, POLLIN, Ws2State, probe_events};
use crate::kernel32::low_u32;
use crate::pthread::WakeQueue;
use crate::wake::earliest;
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiState};

/// How soon to look again at a socket the host would not watch.
const UNWATCHED_LOOK: Duration = Duration::from_millis(8);

/// How long an `accept` waits for the other end to hear that it is connected.
const PEER_SETTLES: Duration = Duration::from_millis(200);

/// One guest call: its thread and its stack pointer, which is the same when the
/// handler runs again. A callback that runs in between has another one.
type Call = (u32, u64);

/// A guest call that waits for sockets, kept until it looks again.
#[derive(Debug)]
pub(super) struct SocketWait {
    deadline: Option<Instant>,
    sockets: Vec<u64>,
    wake: Arc<WakeQueue>,
    watches: Vec<HostWatch>,
}

impl Ws2State {
    /// Have the calls that wait for `socket` look again: it was closed, or got
    /// its host object. Their watches go, since each keeps the host socket open.
    pub(super) fn wake_waits(&mut self, socket: u64) {
        self.wake_polls(socket);
        for wait in self.waits.values_mut() {
            if wait.sockets.contains(&socket) {
                wait.watches.clear();
                wait.wake.wake();
            }
        }
    }

    /// The sockets with a non-blocking `connect` to the listener `socket` that
    /// has not ended yet.
    fn connecting_to(&self, socket: u64) -> Vec<u64> {
        let Some(HostSocket::TcpListener(listener)) = self.sockets.get(&socket) else {
            return Vec::new();
        };
        let Ok(address) = listener.local_addr() else {
            return Vec::new();
        };
        let reaches = |attempt: &ConnectAttempt| {
            attempt.waiter.is_none()
                && attempt.peer.port() == address.port()
                && (address.ip().is_unspecified() || attempt.peer.ip() == address.ip())
        };
        self.connects
            .iter()
            .filter(|(_, attempt)| reaches(attempt))
            .map(|(socket, _)| *socket)
            .collect()
    }

    /// Whether `socket` has something to read, a peer that is gone included.
    pub(super) fn is_readable(&mut self, socket: u64) -> bool {
        probe_events(self, socket, POLLIN) & (POLLIN | POLLERR | POLLHUP) != 0
    }
}

/// One look of a guest call at its sockets.
pub(super) struct Look {
    call: Call,
    /// The deadline of the wait this look ended; `None` for the first look.
    waited: Option<Option<Instant>>,
}

impl Look {
    /// Begin the look of the call that `ctx` handles.
    pub(super) fn begin(ctx: &mut HandlerContext<'_>) -> Result<Self> {
        let call = (ctx.state.current_tid(), ctx.engine.read_rsp()?);
        let wait = ctx.state.ws2().waits.remove(&call);
        Ok(Self {
            call,
            waited: wait.map(|wait| wait.deadline),
        })
    }

    /// There was nothing: park until one of `sockets` may have become readable
    /// or connected. The call may wait `timeout` in all, `None` for ever; the
    /// result is `None` once that is over.
    pub(super) fn park(
        self,
        state: &mut WinApiState,
        sockets: Vec<u64>,
        timeout: Option<Duration>,
    ) -> Option<anyhow::Error> {
        let now = Instant::now();
        let deadline = self
            .waited
            .unwrap_or_else(|| timeout.and_then(|timeout| now.checked_add(timeout)));
        if deadline.is_some_and(|deadline| deadline <= now) {
            return None;
        }
        let wake = WakeQueue::new();
        let observed = wake.observe();
        let winsock = state.ws2();
        let mut watches = Vec::new();
        let mut until = deadline;
        // After the look: the host reports at once what is already true.
        for socket in &sockets {
            if let Some(attempt) = winsock.connects.get(socket) {
                attempt.tell(&wake);
            }
            match watch(winsock, *socket, &wake) {
                Ok(watch) => watches.extend(watch),
                Err(error) => {
                    tracing::debug!(socket, %error, "a socket cannot be watched");
                    until = earliest(until, Some(now + UNWATCHED_LOOK));
                }
            }
        }
        let wait = SocketWait {
            deadline,
            sockets,
            wake: Arc::clone(&wake),
            watches,
        };
        let _finished = winsock.waits.insert(self.call, wait);
        Some(crate::kernel32::os_floor::park_until(
            state, &wake, observed, until,
        ))
    }
}

/// Watch the host object of `socket`, if it has one yet.
pub(super) fn watch(
    winsock: &Ws2State,
    socket: u64,
    wake: &Arc<WakeQueue>,
) -> std::io::Result<Option<HostWatch>> {
    winsock
        .sockets
        .get(&socket)
        .and_then(HostSocket::duplicate)
        .map(|fd| HostWatch::start(fd?, Interest::READABLE, Arc::clone(wake) as _))
        .transpose()
}

impl HostSocket {
    /// A second descriptor of the host socket; `None` before there is one.
    pub(super) fn duplicate(&self) -> Option<std::io::Result<OwnedFd>> {
        match self {
            Self::TcpStream(stream) => Some(stream.try_clone().map(OwnedFd::from)),
            Self::TcpListener(listener) => Some(listener.try_clone().map(OwnedFd::from)),
            Self::Udp(datagram) => Some(datagram.try_clone().map(OwnedFd::from)),
            Self::Unbound { .. } => None,
        }
    }

    /// How long a blocking receive waits (`SO_RCVTIMEO`).
    fn receive_timeout(&self) -> Option<Duration> {
        match self {
            Self::TcpStream(stream) => stream.read_timeout().ok().flatten(),
            Self::Udp(datagram) => datagram.read_timeout().ok().flatten(),
            Self::TcpListener(_) | Self::Unbound { .. } => None,
        }
    }
}

/// Whether the call to `name` in `ctx` blocks until its socket is readable. A
/// receive of nothing returns at once, and an overlapped one is completed here
/// before it returns, so it waits whatever the mode of the socket.
fn blocks(ctx: &mut HandlerContext<'_>, name: &str, socket: u64) -> Result<bool> {
    let is = |call: &str| name.eq_ignore_ascii_case(call);
    let (wants, overlapped) = if is("accept") || is("wsaaccept") {
        (true, false)
    } else if is("recv") || is("recvfrom") {
        (low_u32(ctx.engine.read_r8()?, "recv len")? != 0, false)
    } else {
        let overlapped = if is("wsarecv") { 5 } else { 7 };
        let buffers = ctx.engine.read_rdx()?;
        let wants = buffers != 0 && crate::guest_memory::read_u32(ctx.engine, buffers)? != 0;
        (wants, arg(ctx.engine, overlapped)? != 0)
    };
    Ok(wants && (overlapped || !ctx.state.ws2().is_nonblocking(socket)))
}

/// What to do before a receiving call runs.
pub(super) enum Before {
    /// Run it: it does not block.
    Run,
    /// `SO_RCVTIMEO` passed.
    TimedOut,
}

/// Wait until the receiving call to `name` in `ctx` can run without blocking.
/// `Err` is the park.
pub(super) fn before_receive(
    ctx: &mut HandlerContext<'_>,
    name: &str,
    socket: u64,
) -> Result<Before> {
    let mut look = Look::begin(ctx)?;
    // On Windows both ends of an accepted connection are connected. A program
    // that makes itself a socket pair sends on the other end at once, but here
    // that end hears of it from the thread of its `connect`.
    if name.eq_ignore_ascii_case("accept") || name.eq_ignore_ascii_case("wsaaccept") {
        let winsock = ctx.state.ws2();
        let connecting = winsock.connecting_to(socket);
        if !connecting.is_empty() && winsock.is_readable(socket) {
            // The wait for a connection, which had no end, is over.
            look.waited = look.waited.filter(Option::is_some);
            return match look.park(ctx.state, connecting, Some(PEER_SETTLES)) {
                Some(park) => Err(park),
                None => Ok(Before::Run),
            };
        }
    }
    if !blocks(ctx, name, socket)? {
        return Ok(Before::Run);
    }
    let winsock = ctx.state.ws2();
    let timeout = match winsock.sockets.get(&socket) {
        // The handler has an answer for these at once.
        None | Some(HostSocket::Unbound { .. }) => return Ok(Before::Run),
        Some(host) => host.receive_timeout(),
    };
    if winsock.is_readable(socket) {
        return Ok(Before::Run);
    }
    match look.park(ctx.state, vec![socket], timeout) {
        Some(park) => Err(park),
        None => Ok(Before::TimedOut),
    }
}
