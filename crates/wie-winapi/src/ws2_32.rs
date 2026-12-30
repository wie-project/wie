//! Handles `WS2_32.dll` — Winsock / network APIs (string dispatch).
//!
//! Host strategy: real sockets via `std::net` (no FFI — `unsafe` is denied in
//! this crate). `Ws2State` owns the guest `SOCKET` → host socket table and
//! lives in a `DllStateMap` slot, heap-allocated on first load.
//!
//! Address families and socket types: `AF_INET` and `AF_INET6`, `SOCK_STREAM`
//! (TCP) and `SOCK_DGRAM` (UDP). The host socket is materialised lazily —
//! `socket()` records the family and type, and `bind`/`connect`/`sendto` turn
//! that into a `TcpListener`, `TcpStream`, or `UdpSocket`. That mirrors Winsock
//! (where the kernel only commits an endpoint on bind/connect) and it is what
//! lets one guest handle describe a socket whose host shape is not known yet.
//!
//! Blocking semantics: handlers run synchronously on the guest thread, so a
//! blocking `recv`/`accept` blocks the guest thread exactly like a parked wait
//! (`WaitForSingleObject`). The WinAPI mutex stays held — the same model the
//! spec prescribes for this lane. A stream `connect` is the exception: it runs
//! on a host thread of its own ([`connect`]) and never holds the mutex.
//!
//! Readiness: `select` and `WSAPoll` share one non-consuming probe
//! ([`probe_events`]). A queued TCP connection and a queued datagram cannot be
//! observed without consuming them, so the probe parks them in
//! [`Ws2State::pending_accepts`] / [`Ws2State::pending_datagrams`] and the next
//! `accept` / `recvfrom` serves them from there — the guest never loses a
//! connection or a packet to a poll.
//!
//! Non-blocking mode: `ioctlsocket`/`WSAIoctl` with `FIONBIO` and
//! `WSAEventSelect` record the switch ([`SocketMode`]), and `connect` is the
//! call that acts on it. MSDN's guarantee that a non-blocking `connect` never
//! returns 0 is load-bearing — Chromium's `TCPSocketWin::DoConnect` asserts it
//! with `NOTREACHED`, inside a `CHECK` that stops the process — so a
//! non-blocking `connect` answers `SOCKET_ERROR`/`WSAEWOULDBLOCK` and hands its
//! outcome to the `FD_CONNECT` event (read back with `WSAEnumNetworkEvents`)
//! and to `getsockopt(SO_ERROR)` once the attempt settles: the pair Windows
//! completes it with.
//!
//! Known limits (documented, never fake success):
//! * `connect` on an already-`bind`-ed TCP socket takes a new local port —
//!   `std::net` cannot connect a socket that was materialised as a listener.
//! * `send` and the overlapped receives keep their synchronous contract even on
//!   a non-blocking socket: they wait instead of answering `WSAEWOULDBLOCK`. A
//!   `send` to a full buffer waits with the WinAPI lock held.
//! * `exceptfds` in `select` reports only a failed `connect`, and `POLLPRI` in
//!   `WSAPoll` nothing: out-of-band data needs `sockatmark`, which is host FFI.
//! * `getaddrinfo` resolves through the host resolver with `ToSocketAddrs`;
//!   service *names* ("http") are not mapped (numeric ports only), and the
//!   result chain is one guest-heap block so `freeaddrinfo` frees one chunk.
//! * `getnameinfo`/`GetNameInfoW` are numeric-only: the reverse-DNS name is
//!   never looked up, so `NI_NAMEREQD` fails with `WSAHOST_NOT_FOUND`.
//! * the NLA namespace provider answers from one host probe instead of a
//!   location database: a single record naming a wired network, present only
//!   while the host has a default route, and `WSANSPIoctl`
//!   (`SIO_NSP_NOTIFY_CHANGE`) never completes on its own because WIE observes
//!   no provider change.
//! * `setsockopt` stores every option and applies the four `std` can express
//!   (`TCP_NODELAY`, `SO_RCVTIMEO`, `SO_SNDTIMEO`, broadcast); the rest are
//!   accepted and reported back verbatim because their effects are not
//!   observable on a single-process host socket.
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{
    IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, SocketAddrV4, SocketAddrV6, TcpListener,
    TcpStream, ToSocketAddrs, UdpSocket,
};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use foldhash::HashMapExt;

use crate::guest_memory::{
    read_i32, read_u16, read_u32, read_u64, write_u16, write_u32, write_u64,
};
use crate::kernel32::{low_u32, read_ansi_string_from_cpu, read_wide_string_from_cpu};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult, WinApiState};

pub(crate) mod afd;
mod connect;
mod duplicate;
pub(crate) mod overlapped;
mod wait;
mod watch;

use connect::ConnectAttempt;
use wait::{Before, Look, SocketWait};
use watch::{Announce, SocketWatch, WATCHED_EVENTS};

/// `AF_UNSPEC` (ws2def.h) — "any family" in `getaddrinfo` hints.
const AF_UNSPEC: u16 = 0;
/// `AF_INET` (ws2def.h).
const AF_INET: u16 = 2;
/// `AF_INET6` (ws2def.h).
const AF_INET6: u16 = 23;
/// `SOCK_STREAM` (winsock2.h).
const SOCK_STREAM: i32 = 1;
/// `SOCK_DGRAM` (winsock2.h).
const SOCK_DGRAM: i32 = 2;
/// `IPPROTO_TCP` (winsock2.h).
const IPPROTO_TCP: i32 = 6;
/// `IPPROTO_UDP` (winsock2.h).
const IPPROTO_UDP: i32 = 17;
/// `SOL_SOCKET` (winsock2.h).
const SOL_SOCKET: i32 = 0xffff;
/// `IPPROTO_IPV6` (ws2ipdef.h).
const IPPROTO_IPV6: i32 = 41;
/// `FD_SETSIZE` (winsock2.h).
const FD_SETSIZE: usize = 64;
/// `offsetof(fd_set, fd_array)`: a `SOCKET` is 8 bytes on x64 and aligned so.
const FD_ARRAY_OFFSET: u64 = 8;
/// `INVALID_SOCKET` — `(SOCKET)(~0)` (winsock2.h).
const INVALID_SOCKET: u64 = u64::MAX;
/// `SOCKET_ERROR` — `-1`, sign-extended to the register width.
const SOCKET_ERROR: u64 = u64::MAX;
/// Fake `SOCKET` handle base — clear of every other handle namespace.
const SOCKET_HANDLE_BASE: u64 = 0x5000_0000;
/// Fake namespace-lookup handle base — clear of the `SOCKET` range.
const LOOKUP_HANDLE_BASE: u64 = 0x5A00_0001;
/// Guest `sockaddr_in` size (16 bytes).
const SOCKADDR_IN_SIZE: u64 = 16;
/// Guest `sockaddr_in6` size (28 bytes).
const SOCKADDR_IN6_SIZE: u64 = 28;
/// `SOCKADDR_STORAGE` size (128 bytes) — how much a caller's buffer may hold.
const SOCKADDR_STORAGE_SIZE: u64 = 128;
/// Cap for one `send`/`recv` copy (real Winsock buffers are far smaller).
const MAX_IO_COPY: usize = 64 * 1024 * 1024;
/// Largest datagram the pre-fetch queue holds (the UDP maximum payload).
const MAX_DATAGRAM: usize = 65_507;
/// `FIONBIO` (winsock2.h), 32-bit `u_long` width.
const FIONBIO_32: u32 = 0x8004_667E;
/// `FIONBIO` (winsock2.h), 64-bit `u_long` width — what a Win64 guest passes.
const FIONBIO_64: u32 = 0x8008_667E;
/// `FIONREAD` (winsock2.h): how many bytes wait to be read.
const FIONREAD: u32 = 0x4004_667F;

// Socket options this module acts on (winsock2.h / ws2ipdef.h).
/// `TCP_NODELAY` at `IPPROTO_TCP` — applied with `TcpStream::set_nodelay`.
const TCP_NODELAY: i32 = 0x0001;
/// `SO_RCVTIMEO` — applied as the host read timeout.
const SO_RCVTIMEO: i32 = 0x1006;
/// `SO_SNDTIMEO` — applied as the host write timeout.
const SO_SNDTIMEO: i32 = 0x1005;
/// `SO_TYPE` — the socket type the guest asked for.
const SO_TYPE: i32 = 0x1008;
/// `SO_ERROR` at `SOL_SOCKET` — the pending socket error, cleared by the read.
const SO_ERROR: i32 = 0x1007;
/// `SO_BROADCAST` at `SOL_SOCKET` — applied with `UdpSocket::set_broadcast`.
const SO_BROADCAST: i32 = 0x0020;
/// `IPV6_V6ONLY` at `IPPROTO_IPV6` — stored only: the host default is what a
/// dual-stack guest expects, and `std` cannot change it.
const IPV6_V6ONLY: i32 = 27;

// `WSAPoll` event bits (winsock2.h).
/// `MSG_PEEK` (winsock2.h) — look at queued bytes without consuming them.
const MSG_PEEK: u32 = 0x2;
/// `POLLERR`.
const POLLERR: u16 = 0x0001;
/// `POLLHUP`.
const POLLHUP: u16 = 0x0002;
/// `POLLNVAL` — the descriptor is not a live socket.
const POLLNVAL: u16 = 0x0004;
/// `POLLWRNORM`.
const POLLWRNORM: u16 = 0x0010;
/// `POLLRDNORM`.
const POLLRDNORM: u16 = 0x0100;
/// `POLLRDBAND`.
const POLLRDBAND: u16 = 0x0200;
/// `POLLIN` = read normal + read band.
const POLLIN: u16 = POLLRDNORM | POLLRDBAND;

// `WSAEventSelect` / `WSAEnumNetworkEvents` (winsock2.h, ws2def.h).
/// `FD_*` indexes in `WSANETWORKEVENTS::iErrorCode`; each event's flag in
/// `lNetworkEvents` is `1 << bit`.
const FD_READ_BIT: usize = 0;
const FD_WRITE_BIT: usize = 1;
const FD_ACCEPT_BIT: usize = 3;
const FD_CLOSE_BIT: usize = 5;
/// `FD_CONNECT_BIT` — `FD_CONNECT`'s index in `WSANETWORKEVENTS::iErrorCode`,
/// and the bit `FD_CONNECT` (`0x10`) occupies in `lNetworkEvents`.
const FD_CONNECT_BIT: usize = 4;
/// `FD_MAX_EVENTS` — the width of `WSANETWORKEVENTS::iErrorCode`.
const FD_MAX_EVENTS: usize = 10;
/// `WSANETWORKEVENTS` size on x64: `long lNetworkEvents` + one `int` per event.
const WSANETWORKEVENTS_SIZE: u64 = 4 + 4 * 10;

// `getnameinfo` flags (ws2tcpip.h).
/// `NI_NUMERICHOST`.
const NI_NUMERICHOST: u32 = 0x1;
/// `NI_NAMEREQD`.
const NI_NAMEREQD: u32 = 0x4;
/// `EAI_NONAME`, which Winsock aliases to `WSAHOST_NOT_FOUND`.
const EAI_NONAME: u32 = 11001;

// Winsock error codes (winsock2.h). Only the ones this module produces.
const WSA_NOT_ENOUGH_MEMORY: u32 = 10008;
const WSAEINTR: u32 = 10004;
const WSAEACCES: u32 = 10013;
const WSAEFAULT: u32 = 10014;
const WSAEINVAL: u32 = 10022;
const WSAEWOULDBLOCK: u32 = 10035;
const WSAEALREADY: u32 = 10037;
const WSAEISCONN: u32 = 10056;
const WSAENOTSOCK: u32 = 10038;
const WSAEOPNOTSUPP: u32 = 10045;
const WSAEAFNOSUPPORT: u32 = 10047;
const WSAESOCKTNOSUPPORT: u32 = 10044;
const WSAEPROTONOSUPPORT: u32 = 10043;
const WSAEADDRINUSE: u32 = 10048;
const WSAEADDRNOTAVAIL: u32 = 10049;
const WSAENETUNREACH: u32 = 10051;
const WSAECONNABORTED: u32 = 10053;
const WSAECONNRESET: u32 = 10054;
const WSAENOTCONN: u32 = 10057;
const WSAETIMEDOUT: u32 = 10060;
const WSAECONNREFUSED: u32 = 10061;
const WSAEHOSTUNREACH: u32 = 10065;
const WSASYSCALLFAILURE: u32 = 10107;
const WSAHOST_NOT_FOUND: u32 = 11001;
const WSATYPE_NOT_FOUND: u32 = 10109;

/// Guest `SOCKET` → host socket state, owned by this module.
#[derive(Debug)]
pub struct Ws2State {
    /// Live guest sockets, keyed by the fake `SOCKET` handle.
    sockets: foldhash::HashMap<u64, HostSocket>,
    /// Connections already pulled out of a listener by the `select` probe,
    /// keyed by the listener handle; drained by the next `accept`.
    pending_accepts: foldhash::HashMap<u64, Vec<TcpStream>>,
    /// Datagrams already pulled off a `UdpSocket` by the `select` probe, keyed
    /// by the datagram socket handle; drained by the next `recv`/`recvfrom`.
    pending_datagrams: foldhash::HashMap<u64, VecDeque<(Vec<u8>, SocketAddr)>>,
    /// Per-socket `setsockopt` state, keyed by handle.
    options: foldhash::HashMap<u64, SocketOptions>,
    /// Per-socket mode this lane models — the non-blocking flag and the
    /// `connect` outcome waiting to be read back — keyed by handle.
    modes: foldhash::HashMap<u64, SocketMode>,
    /// Per-socket `WSAEventSelect` association, keyed by handle.
    event_selections: foldhash::HashMap<u64, EventSelection>,
    /// Stream connections in flight, keyed by handle. The socket itself stays
    /// [`HostSocket::Unbound`] until its attempt settles.
    connects: foldhash::HashMap<u64, Arc<ConnectAttempt>>,
    /// The overlapped calls whose end a completion port will hear of.
    pending_calls: Vec<overlapped::PendingCall>,
    /// The readiness polls on `\Device\Afd` that have nothing to report yet.
    polls: Vec<afd::PendingPoll>,
    /// Bytes the socket's last `WSASend*`/`WSARecv*` moved, keyed by handle.
    /// That is what `WSAGetOverlappedResult` reports: the operations here
    /// complete synchronously, so the count has to be kept for the query that
    /// follows them.
    transfers: foldhash::HashMap<u64, u32>,
    /// Monotonic fake-`SOCKET` allocator.
    next_handle: u64,
    /// Open `WSALookupServiceBegin` queries, keyed by their fake handle.
    lookups: foldhash::HashMap<u64, NlaLookup>,
    /// Monotonic fake lookup-handle allocator.
    next_lookup: u64,
    /// The `inet_ntoa` static buffer (16 bytes, allocated on first use).
    ntoa_buf: u64,
    /// The calls that are parked until one of their sockets is ready, by guest
    /// thread and stack pointer.
    waits: foldhash::HashMap<(u32, u64), SocketWait>,
}

/// One open `WSALookupServiceBegin` query against the NLA provider.
#[derive(Debug)]
struct NlaLookup {
    /// Whether `WSALookupServiceNext` already handed out the query's single
    /// record. The call after that reports `WSA_E_NO_MORE`, the same as the
    /// second `Next` on a Windows lookup with one network.
    delivered: bool,
    /// `WSANSPIoctl(SIO_NSP_NOTIFY_CHANGE)` requests still pending on this
    /// query, as the `OVERLAPPED` each one completes.
    notifications: Vec<u64>,
}

/// The per-socket mode this lane models: whether the guest switched the socket
/// to non-blocking, and the outcome of a `connect` nobody has read back yet.
#[derive(Debug, Default)]
struct SocketMode {
    /// Set by `ioctlsocket`/`WSAIoctl` with `FIONBIO` and, as on Windows, as a
    /// side effect of `WSAEventSelect`. `connect` and the plain receives act on
    /// it; `send` keeps its synchronous contract.
    nonblocking: bool,
    /// The Winsock code the last non-blocking `connect` left for
    /// `FD_CONNECT`/`getsockopt(SO_ERROR)` — `0` for a connection that
    /// completed — until the guest reads it back.
    connect_outcome: Option<u32>,
}

/// One socket's `WSAEventSelect` association: the event its selected network
/// events signal, the `FD_*` mask the guest asked for, and the events that have
/// occurred and not yet been reported by `WSAEnumNetworkEvents`.
#[derive(Debug)]
struct EventSelection {
    /// The guest's event object, 0 for a `WSAAsyncSelect`.
    event: u64,
    announce: Announce,
    /// The `FD_*` bits the guest selected.
    mask: u32,
    /// The `FD_*` bits that occurred since the last `WSAEnumNetworkEvents`.
    occurred: u32,
    /// `WSANETWORKEVENTS::iErrorCode`, indexed by `FD_*` bit.
    codes: [u32; FD_MAX_EVENTS],
    /// The host side of the selection, once the socket has a host object.
    watch: Option<SocketWatch>,
}

impl EventSelection {
    /// Associate `event` with the `mask` of network events.
    fn new(event: u64, announce: Announce, mask: u32) -> Self {
        Self {
            event,
            announce,
            mask,
            occurred: 0,
            codes: [0; FD_MAX_EVENTS],
            watch: None,
        }
    }

    /// Record that the event at `bit` occurred with `code`, reporting whether
    /// it did: Windows reports only the events the guest selected.
    fn record(&mut self, bit: usize, code: u32) -> bool {
        if bit >= FD_MAX_EVENTS {
            return false;
        }
        let flag = 1_u32 << bit;
        if self.mask & flag == 0 {
            return false;
        }
        self.occurred |= flag;
        if let Some(slot) = self.codes.get_mut(bit) {
            *slot = code;
        }
        true
    }
}

impl Default for Ws2State {
    fn default() -> Self {
        Self {
            sockets: foldhash::HashMap::new(),
            pending_accepts: foldhash::HashMap::new(),
            pending_datagrams: foldhash::HashMap::new(),
            options: foldhash::HashMap::new(),
            modes: foldhash::HashMap::new(),
            event_selections: foldhash::HashMap::new(),
            connects: foldhash::HashMap::new(),
            pending_calls: Vec::new(),
            polls: Vec::new(),
            transfers: foldhash::HashMap::new(),
            next_handle: SOCKET_HANDLE_BASE,
            lookups: foldhash::HashMap::new(),
            next_lookup: LOOKUP_HANDLE_BASE,
            ntoa_buf: 0,
            waits: foldhash::HashMap::new(),
        }
    }
}

impl Ws2State {
    /// Whether `handle` names an open socket in this session.
    #[must_use]
    pub(crate) fn has_socket(&self, handle: u64) -> bool {
        self.sockets.contains_key(&handle)
    }

    /// Allocate a fake `SOCKET` for `sock` and hand back the handle.
    fn insert_socket(&mut self, sock: HostSocket) -> u64 {
        let handle = self.next_handle;
        self.next_handle = handle.wrapping_add(1);
        self.sockets.insert(handle, sock);
        handle
    }

    /// Open a namespace lookup and hand back its fake handle.
    fn open_lookup(&mut self) -> u64 {
        let handle = self.next_lookup;
        self.next_lookup = handle.wrapping_add(1);
        self.lookups.insert(
            handle,
            NlaLookup {
                delivered: false,
                notifications: Vec::new(),
            },
        );
        handle
    }

    /// Whether `handle` names an open lookup.
    fn has_lookup(&self, handle: u64) -> bool {
        self.lookups.contains_key(&handle)
    }

    /// Whether `handle` already handed its record out.
    fn lookup_delivered(&self, handle: u64) -> bool {
        self.lookups
            .get(&handle)
            .is_some_and(|lookup| lookup.delivered)
    }

    /// Record that `handle` handed its one record out.
    fn mark_lookup_delivered(&mut self, handle: u64) {
        if let Some(lookup) = self.lookups.get_mut(&handle) {
            lookup.delivered = true;
        }
    }

    /// Park a `WSANSPIoctl` notification on `handle`, to complete when the
    /// provider's state changes (never, in this lane: no host change is
    /// observed, so `WSALookupServiceEnd` is what completes it).
    fn arm_lookup_notification(&mut self, handle: u64, overlapped: u64) {
        if let Some(lookup) = self.lookups.get_mut(&handle) {
            lookup.notifications.push(overlapped);
        }
    }

    /// Close `handle`, handing back the notifications still pending on it.
    fn close_lookup(&mut self, handle: u64) -> Option<Vec<u64>> {
        self.lookups
            .remove(&handle)
            .map(|lookup| lookup.notifications)
    }

    /// Record the byte count of the socket's last `WSASend*`/`WSARecv*`
    /// completion.
    fn record_transfer(&mut self, handle: u64, bytes: u32) {
        self.transfers.insert(handle, bytes);
    }

    /// Drop every trace of `handle`: the host object, a parked connection, a
    /// parked datagram, its option record, its mode and event association, its
    /// connection attempt, and its last transfer count.
    fn remove_socket(&mut self, handle: u64) -> bool {
        self.pending_accepts.remove(&handle);
        self.pending_datagrams.remove(&handle);
        self.options.remove(&handle);
        self.modes.remove(&handle);
        self.event_selections.remove(&handle);
        if let Some(attempt) = self.connects.remove(&handle) {
            attempt.set_announce(None);
        }
        self.transfers.remove(&handle);
        self.wake_waits(handle);
        self.sockets.remove(&handle).is_some()
    }

    /// The mode record for `handle`, created on first use.
    fn mode_mut(&mut self, handle: u64) -> &mut SocketMode {
        self.modes.entry(handle).or_default()
    }

    /// Whether the guest put `handle` in non-blocking mode.
    fn is_nonblocking(&self, handle: u64) -> bool {
        self.modes.get(&handle).is_some_and(|mode| mode.nonblocking)
    }

    /// Switch `handle` between blocking and non-blocking mode.
    fn set_nonblocking(&mut self, handle: u64, enable: bool) {
        self.mode_mut(handle).nonblocking = enable;
    }

    /// Associate `event` with `handle`'s selected network events. Windows also
    /// switches the socket to non-blocking mode here, so this does too.
    fn select_events(&mut self, handle: u64, event: u64, announce: Announce, mask: u32) {
        if let Some(attempt) = self.connects.get(&handle) {
            let told = mask & (1 << FD_CONNECT_BIT) != 0;
            attempt.set_announce(told.then(|| announce.clone()));
        }
        self.event_selections
            .insert(handle, EventSelection::new(event, announce, mask));
        self.set_nonblocking(handle, true);
    }

    /// Drop `handle`'s event association and return it to blocking mode — what
    /// `WSAEventSelect` with an empty mask does.
    fn clear_event_selection(&mut self, handle: u64) {
        self.event_selections.remove(&handle);
        if let Some(attempt) = self.connects.get(&handle) {
            attempt.set_announce(None);
        }
        self.set_nonblocking(handle, false);
    }

    /// Forget every association that signals `event`, so a recycled event
    /// handle cannot inherit the selection of one the guest closed.
    fn forget_event(&mut self, event: u64) {
        self.event_selections
            .retain(|_, selection| selection.event != event);
    }

    /// Record that `handle`'s connection attempt settled with `code`, handing
    /// back the event to signal when the guest selected `FD_CONNECT`.
    fn record_connect_outcome(&mut self, handle: u64, code: u32) -> Option<u64> {
        self.mode_mut(handle).connect_outcome = Some(code);
        let selection = self.event_selections.get_mut(&handle)?;
        selection
            .record(FD_CONNECT_BIT, code)
            .then_some(selection.event)
    }

    /// Give `handle` the stream its attempt produced, or leave it unbound for
    /// another try. Returns the Winsock code: 0 for a connection.
    fn install_connect(&mut self, handle: u64, outcome: std::io::Result<TcpStream>) -> u32 {
        match (outcome, self.sockets.get_mut(&handle)) {
            (Ok(stream), Some(slot @ HostSocket::Unbound { .. })) => {
                *slot = HostSocket::TcpStream(stream);
                self.wake_waits(handle);
                0
            }
            // A `bind` replaced the socket while the attempt ran.
            (Ok(_), Some(_)) => WSAEINVAL,
            (Ok(_), None) => WSAENOTSOCK,
            (Err(e), _) => wsa_error_from_io(&e),
        }
    }

    /// Take back the `bind` of the stream socket `handle`, which is about to
    /// connect. Callers bind to "any" because `ConnectEx` asks for it, or because
    /// their network library supports a local address.
    ///
    /// shortcut: the host picks the local address again; keep it when a program
    /// binds to one that matters.
    fn unbind_for_connect(&mut self, handle: u64, peer: SocketAddr) {
        if let Some(slot @ HostSocket::TcpListener(_)) = self.sockets.get_mut(&handle) {
            *slot = HostSocket::Unbound {
                family: if peer.is_ipv4() { AF_INET } else { AF_INET6 },
                kind: SocketKind::Stream,
            };
        }
    }

    /// Settle every non-blocking attempt whose host connect ended, handing back
    /// the `FD_CONNECT` events that still have to be signalled. A blocking one
    /// is left for the `connect` call that waits for it.
    fn settle_connects(&mut self) -> Vec<u64> {
        let settled: Vec<_> = self
            .connects
            .iter()
            .filter(|(_, attempt)| attempt.waiter.is_none())
            .filter_map(|(handle, attempt)| Some((*handle, attempt.take_settled()?)))
            .collect();
        let mut events = Vec::new();
        for (handle, attempt) in settled {
            self.connects.remove(&handle);
            let code = self.install_connect(handle, attempt.outcome);
            let Some(event) = self.record_connect_outcome(handle, code) else {
                continue;
            };
            if attempt.signaled {
                continue;
            }
            match self.event_selections.get(&handle) {
                Some(selection) if event == 0 => selection.announce.tell(FD_CONNECT_BIT, code),
                _ => events.push(event),
            }
        }
        events
    }

    /// Take the pending `connect` outcome: `getsockopt(SO_ERROR)` clears it by
    /// reading it, so the second read sees nothing pending. The same attempt is
    /// also reported once through `FD_CONNECT`; the two records are separate
    /// because Windows lets a guest collect the outcome either way.
    fn take_connect_outcome(&mut self, handle: u64) -> Option<u32> {
        self.modes.get_mut(&handle)?.connect_outcome.take()
    }

    /// Whether a non-blocking `connect` failed and the guest has not read why.
    fn connect_failed(&self, handle: u64) -> bool {
        self.modes
            .get(&handle)
            .and_then(|mode| mode.connect_outcome)
            .is_some_and(|code| code != 0)
    }

    /// Take the network events that occurred since the last
    /// `WSAEnumNetworkEvents`: the `FD_*` bits, their `iErrorCode` record, and
    /// the event object that carries them.
    fn take_network_events(&mut self, handle: u64) -> Option<(u32, [u32; FD_MAX_EVENTS], u64)> {
        let selection = self.event_selections.get_mut(&handle)?;
        let mut occurred = std::mem::take(&mut selection.occurred);
        let mut codes = selection.codes;
        if let Some(watch) = &selection.watch {
            let watched = watch.take();
            occurred |= watched.bits;
            if let Some(slot) = codes.get_mut(FD_CLOSE_BIT) {
                *slot = watched.close_code;
            }
        }
        Some((occurred, codes, selection.event))
    }

    /// Re-enable the event the guest's `recv`/`accept` on `handle` consumed.
    fn rearm_watch(&mut self, handle: u64) {
        let parked = self
            .pending_datagrams
            .get(&handle)
            .is_some_and(|queue| !queue.is_empty())
            || self
                .pending_accepts
                .get(&handle)
                .is_some_and(|queue| !queue.is_empty());
        if let Some(watch) = self
            .event_selections
            .get(&handle)
            .and_then(|selection| selection.watch.as_ref())
        {
            if parked {
                watch.report_readable();
            } else {
                watch.rearm();
            }
        }
    }
}

/// The `setsockopt` record for one socket.
///
/// Every option a caller sets is stored verbatim and reported back by
/// `getsockopt`, so an app that probes an option it just set sees it. The four
/// options `std::net` can actually express are additionally applied to the
/// host socket at set time; the rest are stored only, because their windows
/// effect (Nagle coalescing, buffer sizing, IPv6-only) is not observable
/// between two host sockets.
#[derive(Debug, Clone, Default)]
struct SocketOptions {
    /// Last value set per `(level, optname)`, in guest byte order.
    values: foldhash::HashMap<(i32, i32), Vec<u8>>,
}

impl SocketOptions {
    /// Record `value` as the current setting of `(level, optname)`.
    fn set(&mut self, level: i32, optname: i32, value: &[u8]) {
        self.values.insert((level, optname), value.to_vec());
    }

    /// The recorded value of `(level, optname)`, if the guest ever set it.
    fn get(&self, level: i32, optname: i32) -> Option<&[u8]> {
        self.values.get(&(level, optname)).map(Vec::as_slice)
    }
}

/// Host side of a guest `SOCKET`.
#[derive(Debug)]
enum HostSocket {
    /// `socket()`-created but not yet materialised. `bind`, `connect` and
    /// `sendto` turn this into one of the shapes below; the family and type a
    /// guest asked for decide which.
    Unbound {
        /// `AF_INET` or `AF_INET6`.
        family: u16,
        /// `SOCK_STREAM` or `SOCK_DGRAM`.
        kind: SocketKind,
    },
    /// Listening TCP endpoint (std::net binds and listens in one step).
    TcpListener(TcpListener),
    /// Connected TCP stream.
    TcpStream(TcpStream),
    /// UDP endpoint. Datagram sockets have no separate listen/connect host
    /// object, so a `bind`-ed one and a `connect`-ed one are the same shape.
    Udp(UdpSocket),
}

/// The `SOCK_*` half of a guest socket, kept on [`HostSocket::Unbound`] so the
/// datagram and stream paths can tell which host object to build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SocketKind {
    /// `SOCK_STREAM` — backed by `TcpStream`/`TcpListener`.
    Stream,
    /// `SOCK_DGRAM` — backed by `UdpSocket`.
    Dgram,
}

impl HostSocket {
    /// The socket kind, or `None` for an endpoint whose kind the guest never
    /// declared (never happens — every handle starts as `Unbound`).
    fn kind(&self) -> Option<SocketKind> {
        match self {
            Self::Unbound { kind, .. } => Some(*kind),
            Self::TcpListener(_) | Self::TcpStream(_) => Some(SocketKind::Stream),
            Self::Udp(_) => Some(SocketKind::Dgram),
        }
    }

    /// The address family, or `AF_UNSPEC` for a host object that cannot be
    /// asked (`std::net` hides the family behind the address it reports).
    fn family(&self) -> u16 {
        match self {
            Self::Unbound { family, .. } => *family,
            Self::TcpListener(_) | Self::TcpStream(_) | Self::Udp(_) => AF_UNSPEC,
        }
    }

    /// The wildcard address of `family` — what a datagram socket is bound to
    /// when the guest calls `sendto` without a `bind` (Winsock auto-binds).
    fn wildcard(family: u16) -> SocketAddr {
        if family == AF_INET6 {
            SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0))
        } else {
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))
        }
    }
}

/// Canonical handler tail (the `HandlerContext::finish` shape, unwrapped).
fn finish(engine: &mut dyn wie_cpu::CpuEngine, value: u64) -> Result<WinApiHandlerResult> {
    let return_address = engine
        .return_from_win64_api(value)
        .context("ws2_32 return")?;
    Ok(WinApiHandlerResult {
        return_address,
        return_value: value,
    })
}

/// Finish with a Winsock last-error recorded and `SOCKET_ERROR` returned.
fn finish_wsa_error(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    code: u32,
) -> Result<WinApiHandlerResult> {
    state.process.last_error = code;
    finish(engine, SOCKET_ERROR)
}

/// Map a host `io::Error` to the closest Winsock code.
fn wsa_error_from_io(io_error: &std::io::Error) -> u32 {
    match io_error.kind() {
        std::io::ErrorKind::ConnectionRefused => WSAECONNREFUSED,
        std::io::ErrorKind::ConnectionReset => WSAECONNRESET,
        std::io::ErrorKind::ConnectionAborted => WSAECONNABORTED,
        std::io::ErrorKind::NotConnected => WSAENOTCONN,
        std::io::ErrorKind::AddrInUse => WSAEADDRINUSE,
        std::io::ErrorKind::AddrNotAvailable => WSAEADDRNOTAVAIL,
        std::io::ErrorKind::TimedOut => WSAETIMEDOUT,
        std::io::ErrorKind::WouldBlock => WSAEWOULDBLOCK,
        std::io::ErrorKind::PermissionDenied => WSAEACCES,
        std::io::ErrorKind::Interrupted => WSAEINTR,
        std::io::ErrorKind::InvalidInput => WSAEINVAL,
        std::io::ErrorKind::Unsupported => WSAEOPNOTSUPP,
        std::io::ErrorKind::NetworkUnreachable => WSAENETUNREACH,
        std::io::ErrorKind::HostUnreachable => WSAEHOSTUNREACH,
        _ => WSASYSCALLFAILURE,
    }
}

/// A guest `sockaddr` in family-agnostic form.
///
/// `sockaddr_in` and `sockaddr_in6` share only the first four bytes (family,
/// network-order port), so every handler reads through this enum instead of
/// assuming IPv4 — that is what makes one code path serve both families.
#[derive(Debug, Clone, Copy)]
enum GuestSockAddr {
    /// A 16-byte `sockaddr_in`.
    V4(SocketAddrV4),
    /// A 28-byte `sockaddr_in6`.
    V6(SocketAddrV6),
}

impl GuestSockAddr {
    /// The `std::net` form, for `bind`/`connect`/`sendto`.
    fn to_socket_addr(self) -> SocketAddr {
        match self {
            Self::V4(addr) => SocketAddr::V4(addr),
            Self::V6(addr) => SocketAddr::V6(addr),
        }
    }

    /// Wrap a host address, discarding the flow/scope metadata `std` reports
    /// as zero for a connected endpoint.
    fn from_socket_addr(addr: SocketAddr) -> Self {
        match addr {
            SocketAddr::V4(addr) => Self::V4(addr),
            SocketAddr::V6(addr) => Self::V6(addr),
        }
    }

    /// The guest `sockaddr` byte length this address occupies.
    fn length(self) -> u64 {
        match self {
            Self::V4(_) => SOCKADDR_IN_SIZE,
            Self::V6(_) => SOCKADDR_IN6_SIZE,
        }
    }

    /// The address without its port, for `inet_ntop`-style formatting.
    fn ip(self) -> IpAddr {
        match self {
            Self::V4(addr) => IpAddr::V4(*addr.ip()),
            Self::V6(addr) => IpAddr::V6(*addr.ip()),
        }
    }

    /// The port in host byte order.
    fn port(self) -> u16 {
        match self {
            Self::V4(addr) => addr.port(),
            Self::V6(addr) => addr.port(),
        }
    }
}

/// Read a guest `sockaddr_in` or `sockaddr_in6`.
///
/// `None` for a NULL pointer, a buffer too short for the address its family
/// needs, or a family this module does not implement — the callers turn that
/// into `WSAEINVAL`, never into a silently wrong connection.
fn read_guest_sockaddr(
    engine: &mut dyn wie_cpu::CpuEngine,
    name_va: u64,
    namelen: u64,
) -> Result<Option<GuestSockAddr>> {
    if name_va == 0 {
        return Ok(None);
    }
    let family = read_u16(engine, name_va)?;
    let port = read_u16(engine, name_va.wrapping_add(2))?.swap_bytes();
    match family {
        AF_INET if namelen >= SOCKADDR_IN_SIZE => {
            let mut octets = [0_u8; 4];
            engine.mem_read(name_va.wrapping_add(4), &mut octets)?;
            Ok(Some(GuestSockAddr::V4(SocketAddrV4::new(
                Ipv4Addr::from(octets),
                port,
            ))))
        }
        AF_INET6 if namelen >= SOCKADDR_IN6_SIZE => {
            // sockaddr_in6: family(2) port(2) flowinfo(4) addr(16) scope_id(4).
            let flowinfo = read_u32(engine, name_va.wrapping_add(4))?;
            let mut octets = [0_u8; 16];
            engine.mem_read(name_va.wrapping_add(8), &mut octets)?;
            let scope_id = read_u32(engine, name_va.wrapping_add(24))?;
            Ok(Some(GuestSockAddr::V6(SocketAddrV6::new(
                Ipv6Addr::from(octets),
                port,
                flowinfo,
                scope_id,
            ))))
        }
        _ => Ok(None),
    }
}

/// `address` as a `sockaddr_in` or `sockaddr_in6`.
pub(crate) fn sockaddr_bytes(address: SocketAddr) -> Vec<u8> {
    let port = address.port().to_be_bytes();
    match address {
        SocketAddr::V4(address) => [
            &AF_INET.to_le_bytes()[..],
            &port,
            &address.ip().octets(),
            // sin_zero: Windows zeroes the 8 padding bytes.
            &[0; 8],
        ]
        .concat(),
        SocketAddr::V6(address) => [
            &AF_INET6.to_le_bytes()[..],
            &port,
            &address.flowinfo().to_le_bytes(),
            &address.ip().octets(),
            &address.scope_id().to_le_bytes(),
        ]
        .concat(),
    }
}

/// Write a host address into a guest `sockaddr_in`/`sockaddr_in6`, updating
/// `*namelen` to its full length.
///
/// A caller that supplied a too-small `*namelen` gets `WSAEFAULT` instead of a
/// truncated address: half an address is worse than a reported error, and it is
/// what Winsock does for both `getsockname` and `getpeername`.
fn write_guest_sockaddr(
    engine: &mut dyn wie_cpu::CpuEngine,
    name_va: u64,
    namelen_va: u64,
    addr: GuestSockAddr,
) -> Result<std::result::Result<(), u32>> {
    if name_va != 0 && namelen_va != 0 {
        let supplied = u64::from(read_u32(engine, namelen_va)?);
        if supplied != 0 && supplied < addr.length() {
            return Ok(Err(WSAEFAULT));
        }
    }
    if name_va != 0 {
        engine.mem_write(name_va, &sockaddr_bytes(addr.to_socket_addr()))?;
    }
    if namelen_va != 0 {
        write_u32(
            engine,
            namelen_va,
            u32::try_from(addr.length()).unwrap_or(0),
        )?;
    }
    Ok(Ok(()))
}

/// Read the socket handles of a guest `fd_set` (u32 count, then a u64 array at
/// [`FD_ARRAY_OFFSET`]).
/// A NULL pointer is an empty set (Windows accepts NULL `fd_set` pointers).
fn read_fd_set(engine: &mut dyn wie_cpu::CpuEngine, va: u64) -> Result<Vec<u64>> {
    if va == 0 {
        return Ok(Vec::new());
    }
    let count = usize::try_from(u64::from(read_u32(engine, va)?))
        .context("fd_set count does not fit usize")?
        .min(FD_SETSIZE);
    let mut socks = Vec::with_capacity(count);
    for i in 0..count {
        let entry_va = va
            .wrapping_add(FD_ARRAY_OFFSET)
            .wrapping_add(u64::try_from(i).unwrap_or(0).wrapping_mul(8));
        socks.push(read_u64(engine, entry_va)?);
    }
    Ok(socks)
}

/// `int __WSAFDIsSet(SOCKET s, fd_set *set)`, what `FD_ISSET` is.
fn handle_wsa_fd_is_set(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let socket = ctx.engine.read_rcx()?;
    let set_va = ctx.engine.read_rdx()?;
    let set = read_fd_set(ctx.engine, set_va)?;
    finish(ctx.engine, u64::from(set.contains(&socket)))
}

/// Write a socket list back into a guest `fd_set` (Windows updates the sets
/// in place to contain only the ready sockets).
fn write_fd_set(engine: &mut dyn wie_cpu::CpuEngine, va: u64, socks: &[u64]) -> Result<()> {
    if va == 0 {
        return Ok(());
    }
    write_u32(engine, va, u32::try_from(socks.len()).unwrap_or(0))?;
    for (i, s) in socks.iter().enumerate() {
        let entry_va = va
            .wrapping_add(FD_ARRAY_OFFSET)
            .wrapping_add(u64::try_from(i).unwrap_or(0).wrapping_mul(8));
        write_u64(engine, entry_va, *s)?;
    }
    Ok(())
}

/// Read the `struct timeval` timeout of `select` (two 32-bit `long`s on
/// Windows, even for Win64). NULL timeout = wait forever.
fn read_select_timeout(engine: &mut dyn wie_cpu::CpuEngine, va: u64) -> Result<Option<Duration>> {
    if va == 0 {
        return Ok(None);
    }
    let secs = u64::from(read_u32(engine, va)?);
    let micros =
        u32::try_from(u64::from(read_u32(engine, va.wrapping_add(4))?).saturating_mul(1000))
            .unwrap_or(u32::MAX);
    Ok(Some(Duration::new(secs, micros)))
}

/// Probe one socket for the requested `POLL*` readiness bits without
/// consuming anything the guest still has to read.
///
/// `POLLNVAL` for a handle this module does not own, which is what both
/// `select` (as "not ready") and `WSAPoll` (as `revents = POLLNVAL`) need.
///
/// TCP and datagram readiness cannot be observed without consuming what is
/// queued, so the probe parks the connection (in [`Ws2State::pending_accepts`])
/// or the datagram (in [`Ws2State::pending_datagrams`]) and the next `accept` /
/// `recv`/`recvfrom` serves it from there. The socket is removed from the table
/// for the duration of the probe so the borrow of it and the parked queue can
/// coexist; the probe is a cold path (a poll, not a data transfer).
///
/// `POLLOUT` reports "the send side is open" rather than "the send buffer has
/// room": a true answer needs host `poll(2)`, which this crate denies. A
/// listener and an unmaterialised socket are never writable, matching Winsock.
fn probe_events(winsock: &mut Ws2State, handle: u64, events: u16) -> u16 {
    let Some(mut socket) = winsock.sockets.remove(&handle) else {
        return POLLNVAL;
    };
    let mut ready = 0;
    if (events & POLLIN) != 0 {
        ready |= match &mut socket {
            HostSocket::TcpStream(stream) => stream_read_ready(stream),
            HostSocket::TcpListener(listener) => listener_read_ready(listener, winsock, handle),
            HostSocket::Udp(datagram) => datagram_read_ready(datagram, winsock, handle),
            HostSocket::Unbound { .. } => 0,
        };
    }
    if (events & POLLWRNORM) != 0 && socket_write_ready(&mut socket) {
        ready |= POLLWRNORM;
    }
    winsock.sockets.insert(handle, socket);
    ready & (events | POLLERR | POLLHUP | POLLNVAL)
}

/// Whether a socket is writable — the `select` `writefds` question.
fn socket_writable(winsock: &mut Ws2State, handle: u64) -> bool {
    (probe_events(winsock, handle, POLLWRNORM) & POLLWRNORM) != 0
}

/// Readiness of a connected TCP stream: `peek` leaves the bytes queued, and
/// `Ok(0)` is the peer's EOF — readable, and hung up.
fn stream_read_ready(stream: &mut TcpStream) -> u16 {
    if stream.set_nonblocking(true).is_err() {
        return 0;
    }
    let mut probe = [0_u8; 1];
    let bits = match stream.peek(&mut probe) {
        Ok(0) => POLLIN | POLLHUP,
        Ok(_) => POLLIN,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => 0,
        Err(_) => POLLERR,
    };
    drop(stream.set_nonblocking(false));
    bits
}

/// Read or peek from a connected TCP stream, honouring the `recv` flags.
///
/// `MSG_PEEK` must not consume: Chromium's `IsConnected()` probes the stream
/// with a one-byte peek, and a consuming peek shifts the byte stream under a
/// TLS record boundary — every later record parses wrong. On a socket the
/// guest switched to non-blocking the peek also must not park (Winsock answers
/// `WSAEWOULDBLOCK` there, which is how `IsConnectedAndIdle()` tells "idle"
/// from "closed").
fn stream_recv(
    stream: &mut TcpStream,
    buf: &mut [u8],
    flags: u32,
    nonblocking: bool,
) -> std::io::Result<usize> {
    // The readiness probes leave the host socket blocking whatever the guest
    // chose, so the guest's mode is applied per read: a non-blocking read on a
    // socket a probe had reset parked forever instead of `WSAEWOULDBLOCK`.
    if stream.set_nonblocking(nonblocking).is_err() {
        return Err(std::io::Error::from(std::io::ErrorKind::Unsupported));
    }
    if flags & MSG_PEEK == 0 {
        stream.read(buf)
    } else {
        stream.peek(buf)
    }
}

/// Read or peek a connected datagram socket, honouring the `recv` flags.
///
/// `MSG_PEEK` must not consume the datagram — Winsock leaves it queued for
/// the read that follows. On a socket the guest switched to non-blocking the
/// peek also must not park (`WSAEWOULDBLOCK` instead) — the same shape
/// [`stream_recv`] uses.
fn datagram_recv(
    datagram: &mut UdpSocket,
    buf: &mut [u8],
    flags: u32,
    nonblocking: bool,
) -> std::io::Result<usize> {
    // The readiness probes leave the host socket blocking whatever the guest
    // chose, so the guest's mode is applied per read: a non-blocking read on a
    // socket a probe had reset parked forever instead of `WSAEWOULDBLOCK`.
    if datagram.set_nonblocking(nonblocking).is_err() {
        return Err(std::io::Error::from(std::io::ErrorKind::Unsupported));
    }
    if flags & MSG_PEEK == 0 {
        datagram.recv(buf)
    } else {
        datagram.peek(buf)
    }
}

/// The `recvfrom` twin of [`datagram_recv`]: same flags, with the sender's
/// address reported alongside the payload.
fn datagram_recv_from(
    datagram: &mut UdpSocket,
    buf: &mut [u8],
    flags: u32,
    nonblocking: bool,
) -> std::io::Result<(usize, SocketAddr)> {
    // The readiness probes leave the host socket blocking whatever the guest
    // chose, so the guest's mode is applied per read: a non-blocking read on a
    // socket a probe had reset parked forever instead of `WSAEWOULDBLOCK`.
    if datagram.set_nonblocking(nonblocking).is_err() {
        return Err(std::io::Error::from(std::io::ErrorKind::Unsupported));
    }
    if flags & MSG_PEEK == 0 {
        datagram.recv_from(buf)
    } else {
        datagram.peek_from(buf)
    }
}

/// Readiness of a listener: a non-blocking `accept` that parks the connection,
/// or one that is parked already.
fn listener_read_ready(listener: &mut TcpListener, winsock: &mut Ws2State, handle: u64) -> u16 {
    if winsock
        .pending_accepts
        .get(&handle)
        .is_some_and(|queue| !queue.is_empty())
    {
        return POLLIN;
    }
    if listener.set_nonblocking(true).is_err() {
        return 0;
    }
    let bits = match listener.accept() {
        Ok((stream, _peer)) => {
            winsock
                .pending_accepts
                .entry(handle)
                .or_default()
                .push(stream);
            POLLIN
        }
        Err(_) => 0,
    };
    drop(listener.set_nonblocking(false));
    bits
}

/// Readiness of a datagram socket: a non-blocking `recv_from` whose datagram is
/// parked, or a queue that already holds one.
fn datagram_read_ready(datagram: &mut UdpSocket, winsock: &mut Ws2State, handle: u64) -> u16 {
    if winsock
        .pending_datagrams
        .get(&handle)
        .is_some_and(|queue| !queue.is_empty())
    {
        return POLLIN;
    }
    if datagram.set_nonblocking(true).is_err() {
        return 0;
    }
    let mut buffer = vec![0_u8; MAX_DATAGRAM];
    let bits = match datagram.recv_from(&mut buffer) {
        Err(_) => 0,
        Ok((len, peer)) => {
            buffer.truncate(len);
            winsock
                .pending_datagrams
                .entry(handle)
                .or_default()
                .push_back((buffer, peer));
            POLLIN
        }
    };
    drop(datagram.set_nonblocking(false));
    bits
}

/// Whether the send side of a socket is open: a zero-length write succeeds
/// exactly while it is, so a shutdown/closed stream reports not-ready.
fn socket_write_ready(socket: &mut HostSocket) -> bool {
    match socket {
        HostSocket::TcpStream(stream) => {
            if stream.set_nonblocking(true).is_err() {
                return false;
            }
            let writable = stream.write(&[]).is_ok();
            drop(stream.set_nonblocking(false));
            writable
        }
        // A datagram socket has no send buffer to fill and no peer to fail.
        HostSocket::Udp(_) => true,
        // Nothing is queued behind an unbound socket, and a listener has no
        // send side at all.
        HostSocket::TcpListener(_) | HostSocket::Unbound { .. } => false,
    }
}

/// Take a datagram the readiness probe parked, if any.
fn take_pending_datagram(winsock: &mut Ws2State, handle: u64) -> Option<(Vec<u8>, SocketAddr)> {
    winsock
        .pending_datagrams
        .get_mut(&handle)
        .and_then(VecDeque::pop_front)
}

/// Take — or, for `MSG_PEEK`, look at — a datagram the readiness probe
/// parked. The peek must leave it queued for the consuming read that follows.
fn pending_datagram(
    winsock: &mut Ws2State,
    handle: u64,
    peek: bool,
) -> Option<(Vec<u8>, SocketAddr)> {
    if !peek {
        return take_pending_datagram(winsock, handle);
    }
    winsock
        .pending_datagrams
        .get(&handle)
        .and_then(VecDeque::front)
        .cloned()
}

/// Winsock 1.1 entry points `ws2_32.dll` also exports at fixed ordinals.
///
/// MSVC's `ws2_32.lib` (and mingw's, for the names below) binds these by
/// **ordinal**, so a guest's IAT slot carries `ORDINAL n` rather than a name —
/// `uv_ip4_addr` calling `ORDINAL 9` is `htons`, the port byte swap. WIE's
/// dispatch is name-keyed, so a hosted DLL that publishes ordinals has to map
/// them back; the numbers are Microsoft's, reproduced by Wine's
/// `ws2_32.spec` (1 `accept` … 23 `socket`, 57 `gethostname`, 111/112/115 the
/// `WSA` last-error pair and `WSAStartup`).
///
/// Only ordinals WIE actually serves are listed: an unmapped ordinal keeps its
/// `ORDINAL n` name and fails resolution loudly instead of silently binding to
/// the wrong function.
pub(crate) const ORDINALS: &[(u16, &str)] = &[
    (1, "accept"),
    (2, "bind"),
    (3, "closesocket"),
    (4, "connect"),
    (5, "getpeername"),
    (6, "getsockname"),
    (7, "getsockopt"),
    (8, "htonl"),
    (9, "htons"),
    (10, "ioctlsocket"),
    (11, "inet_addr"),
    (12, "inet_ntoa"),
    (13, "listen"),
    (14, "ntohl"),
    (15, "ntohs"),
    (16, "recv"),
    (17, "recvfrom"),
    (18, "select"),
    (19, "send"),
    (20, "sendto"),
    (21, "setsockopt"),
    (22, "shutdown"),
    (23, "socket"),
    (51, "gethostbyaddr"),
    (52, "gethostbyname"),
    (53, "getprotobyname"),
    (54, "getprotobynumber"),
    (55, "getservbyname"),
    (56, "getservbyport"),
    (57, "gethostname"),
    (101, "wsaasyncselect"),
    (111, "wsagetlasterror"),
    (112, "wsasetlasterror"),
    (115, "wsastartup"),
    (116, "wsacleanup"),
    (151, "__wsafdisset"),
];

/// Export name this DLL serves at `ordinal`, when it serves one.
#[must_use]
pub(crate) fn ordinal_export(ordinal: u16) -> Option<&'static str> {
    ORDINALS
        .iter()
        .find(|(published, _)| *published == ordinal)
        .map(|(_, name)| *name)
}

/// Write a `struct protoent { char *p_name; char **p_aliases; short p_proto; }`
/// into the process heap and return its guest VA, or 0 on allocation failure.
fn write_protoent(
    ctx: &mut HandlerContext<'_>,
    name: &str,
    proto: i16,
) -> Result<WinApiHandlerResult> {
    const WSAENOBUFS: u32 = 10055;
    // Layout: [protoent (24 bytes)] [NULL alias ptr (8 bytes)] [name + NUL].
    let total = u64::try_from(32 + name.len() + 1).unwrap_or(64);
    let base = crate::kernel32::allocate_fake_heap_block(ctx.engine, &ctx.heap, total);
    if base == 0 {
        return finish_wsa_error(ctx.engine, ctx.state, WSAENOBUFS);
    }
    let aliases_va = base.saturating_add(24);
    let name_va = base.saturating_add(32);
    write_u64(ctx.engine, base, name_va)?;
    write_u64(ctx.engine, base.saturating_add(8), aliases_va)?;
    write_u16(ctx.engine, base.saturating_add(16), proto.cast_unsigned())?;
    write_u64(ctx.engine, aliases_va, 0)?;
    let mut bytes = name.as_bytes().to_vec();
    bytes.push(0);
    ctx.engine.mem_write(name_va, &bytes)?;
    ctx.state.process.last_error = 0;
    finish(ctx.engine, base)
}

/// `struct protoent *getprotobyname(const char *name)`.
fn handle_getprotobyname(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const WSANO_DATA: u32 = 11004;
    let name_va = ctx.engine.read_rcx()?;
    if name_va == 0 {
        ctx.state.process.last_error = WSANO_DATA;
        return finish(ctx.engine, 0);
    }
    let name = read_ansi_string_from_cpu(ctx.engine, name_va, 64)?;
    let found = match name.to_ascii_lowercase().as_str() {
        "ip" => Some(("ip", 0_i16)),
        "icmp" => Some(("icmp", 1)),
        "igmp" => Some(("igmp", 2)),
        "tcp" => Some(("tcp", 6)),
        "udp" => Some(("udp", 17)),
        "ipv6" => Some(("ipv6", 41)),
        "icmpv6" | "ipv6-icmp" => Some(("ipv6-icmp", 58)),
        _ => None,
    };
    let Some((canon, proto)) = found else {
        ctx.state.process.last_error = WSANO_DATA;
        return finish(ctx.engine, 0);
    };
    write_protoent(ctx, canon, proto)
}

/// `struct protoent *getprotobynumber(int number)`.
fn handle_getprotobynumber(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const WSANO_DATA: u32 = 11004;
    let number = low_u32(ctx.engine.read_rcx()?, "getprotobynumber")?.cast_signed();
    let found = match number {
        0 => Some(("ip", 0_i16)),
        1 => Some(("icmp", 1)),
        2 => Some(("igmp", 2)),
        6 => Some(("tcp", 6)),
        17 => Some(("udp", 17)),
        41 => Some(("ipv6", 41)),
        58 => Some(("ipv6-icmp", 58)),
        _ => None,
    };
    let Some((canon, proto)) = found else {
        ctx.state.process.last_error = WSANO_DATA;
        return finish(ctx.engine, 0);
    };
    write_protoent(ctx, canon, proto)
}

/// `int gethostname(char *name, int namelen)`.
///
/// The host's DNS name, NUL-terminated and truncated to `namelen - 1`; a buffer
/// that cannot hold the whole name answers `SOCKET_ERROR`/`WSAEFAULT` with the
/// truncated copy left in place, which is the documented contract.
fn handle_gethostname(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let name_va = engine.read_rcx()?;
    let cap = low_u32(engine.read_rdx()?, "gethostname namelen")?;
    if name_va == 0 || cap == 0 {
        return finish_wsa_error(engine, state, WSAEFAULT);
    }
    let host = crate::kernel32::dns_hostname();
    let room = usize::try_from(cap).unwrap_or(0).saturating_sub(1);
    let copied = room.min(host.len());
    let mut bytes = host.as_bytes().get(..copied).unwrap_or_default().to_vec();
    bytes.push(0);
    engine.mem_write(name_va, &bytes)?;
    if copied < host.len() {
        return finish_wsa_error(engine, state, WSAEFAULT);
    }
    state.process.last_error = 0;
    finish(engine, 0)
}

/// `int GetHostNameW(PWSTR name, int namelen)`: [`handle_gethostname`] in
/// UTF-16, `namelen` counted in characters.
///
/// libuv resolves it at startup for `uv_os_gethostname` (node's
/// `os.hostname()`) and answers `ENOSYS` when the lookup comes back empty.
fn handle_gethostname_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let name_va = engine.read_rcx()?;
    let cap = low_u32(engine.read_rdx()?, "GetHostNameW namelen")?;
    let units: Vec<u16> = crate::kernel32::dns_hostname().encode_utf16().collect();
    // The whole name and its NUL must fit; Windows writes nothing otherwise.
    if name_va == 0 || usize::try_from(cap).unwrap_or(0) <= units.len() {
        return finish_wsa_error(engine, state, WSAEFAULT);
    }
    let mut bytes = Vec::with_capacity((units.len() + 1) * 2);
    for unit in units {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes.extend_from_slice(&0_u16.to_le_bytes());
    engine.mem_write(name_va, &bytes)?;
    state.process.last_error = 0;
    finish(engine, 0)
}

crate::soft_dispatch::soft_exports! {
    ("__wsafdisset", handle_wsa_fd_is_set),
    ("accept", handle_accept),
    ("acceptex", overlapped::handle_accept_ex),
    ("bind", handle_bind),
    ("closesocket", handle_closesocket),
    ("connect", handle_connect),
    ("connectex", overlapped::handle_connect_ex),
    ("disconnectex", overlapped::handle_disconnect_ex),
    ("freeaddrinfo", handle_freeaddrinfo),
    ("freeaddrinfow", handle_freeaddrinfo),
    ("getacceptexsockaddrs", overlapped::handle_get_accept_ex_sockaddrs),
    ("getaddrinfo", handle_getaddrinfo),
    ("getaddrinfow", handle_getaddrinfow),
    ("gethostbyaddr", handle_gethostbyaddr),
    ("gethostbyname", handle_gethostbyname),
    ("gethostname", handle_gethostname),
    ("gethostnamew", handle_gethostname_w),
    ("getnameinfo", handle_getnameinfo),
    ("getnameinfow", handle_getnameinfo_w),
    ("getpeername", handle_getpeername),
    ("getprotobyname", handle_getprotobyname),
    ("getprotobynumber", handle_getprotobynumber),
    ("getservbyname", handle_getservbyname),
    ("getservbyport", handle_getservbyport),
    ("getsockname", handle_getsockname),
    ("getsockopt", handle_getsockopt),
    ("htonl", handle_htonl),
    ("htons", handle_htons),
    ("inet_addr", handle_inet_addr),
    ("inet_ntoa", handle_inet_ntoa),
    ("inet_ntop", handle_inet_ntop),
    ("inet_pton", handle_inet_pton),
    ("inetntopw", handle_inet_ntop_w),
    ("inetptonw", handle_inet_pton_w),
    ("ioctlsocket", handle_ioctlsocket),
    ("listen", handle_listen),
    ("ntohl", handle_htonl),
    ("ntohs", handle_ntohs),
    ("recv", handle_recv),
    ("recvfrom", handle_recvfrom),
    ("select", handle_select),
    ("send", handle_send),
    ("sendto", handle_sendto),
    ("setsockopt", handle_setsockopt),
    ("shutdown", handle_shutdown),
    ("socket", handle_socket),
    // shortcut: the condition function is not asked, every connection is taken;
    // ask it when a program turns some down.
    ("wsaaccept", handle_accept),
    ("wsaaddresstostringa", handle_wsa_address_to_string_a),
    ("wsaaddresstostringw", handle_wsa_address_to_string_w),
    ("wsaasyncselect", handle_wsa_async_select),
    ("wsacleanup", handle_wsacleanup),
    ("wsacloseevent", handle_wsa_close_event),
    ("wsacreateevent", handle_wsa_create_event),
    ("wsaenumnetworkevents", handle_wsa_enum_network_events),
    ("wsaeventselect", handle_wsa_event_select),
    ("wsagetlasterror", handle_wsagetlasterror),
    ("wsagetoverlappedresult", handle_wsa_get_overlapped_result),
    ("wsahtonl", handle_wsa_htonl),
    ("wsahtons", handle_wsa_htons),
    ("wsaioctl", handle_wsa_ioctl),
    ("wsalookupservicebeginw", handle_wsa_lookup_service_begin),
    ("wsalookupservicebegina", handle_wsa_lookup_service_begin),
    ("wsalookupservicenextw", handle_wsa_lookup_service_next_w),
    ("wsalookupservicenexta", handle_wsa_lookup_service_next_a),
    ("wsalookupserviceend", handle_wsa_lookup_service_end),
    ("wsanspioctl", handle_wsa_nsp_ioctl),
    ("wsantohl", handle_wsa_htonl),
    ("wsantohs", handle_wsa_htons),
    ("wsapoll", handle_wsa_poll),
    ("wsarecv", handle_wsa_recv),
    ("wsarecvfrom", handle_wsa_recv_from),
    ("wsaresetevent", handle_wsa_reset_event),
    // The first three arguments are those of `connect`; the rest is call data.
    ("wsaconnect", handle_connect),
    ("wsasend", handle_wsa_send),
    ("wsasendmsg", handle_wsa_send_msg),
    ("wsasendto", handle_wsa_send_to),
    ("wsasetevent", handle_wsa_set_event),
    ("wsasetlasterror", handle_wsasetlasterror),
    ("wsasocketa", handle_socket),
    ("wsasocketw", duplicate::handle_wsa_socket_w),
    ("wsastartup", handle_wsastartup),
    ("wsastringtoaddressa", handle_wsa_string_to_address_a),
    ("wsastringtoaddressw", handle_wsa_string_to_address_w),
    ("wsawaitformultipleevents", handle_wsa_wait_for_multiple_events),
    ("freeaddrinfoexw", handle_wsa_nothing),
    ("getaddrinfoexcancel", handle_wsa_nothing),
    ("getaddrinfoexw", handle_get_addr_info_ex_w),
    ("wsaduplicatesocketw", duplicate::handle_wsa_duplicate_socket_w),
    ("wsaenumnamespaceprovidersw", handle_wsa_nothing),
    ("wsaenumprotocolsw", handle_wsa_nothing),
    ("wsasetservicew", handle_wsa_not_supported),
    ("wscenumprotocols", handle_wsa_nothing),
    ("wscgetproviderinfo", handle_wsa_not_supported),
    ("wscgetproviderpath", handle_wsa_not_supported),
}

/// Dispatch a `WS2_32.dll` export by name (case-insensitive).
pub fn dispatch_ws2(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    settle_connects(ctx.engine, ctx.state);
    let socket = ctx.engine.read_rcx()?;
    if let Some(result) = overlapped::receive(ctx, name, socket)? {
        return Ok(Some(result));
    }
    let receives = RECEIVING_CALLS
        .iter()
        .any(|call| name.eq_ignore_ascii_case(call));
    if receives && matches!(wait::before_receive(ctx, name, socket)?, Before::TimedOut) {
        return finish_wsa_error(ctx.engine, ctx.state, WSAETIMEDOUT).map(Some);
    }
    let result = crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name);
    if ctx.state.ws2().event_selections.contains_key(&socket) {
        // The call may have been the one that gave the socket its host object.
        start_watch(ctx.state, socket);
        if receives {
            ctx.state.ws2().rearm_watch(socket);
        }
    }
    result
}

/// The calls that take what arrived at a socket. After one of them Winsock
/// reports `FD_READ` / `FD_ACCEPT` again.
const RECEIVING_CALLS: [&str; 6] = [
    "recv",
    "recvfrom",
    "wsarecv",
    "wsarecvfrom",
    "accept",
    "wsaaccept",
];

/// Start the host watch behind `socket`'s `WSAEventSelect`, once the socket has
/// a host object to watch.
fn start_watch(state: &mut WinApiState, socket: u64) {
    let winsock = state.ws2();
    let Some((announce, mask)) = winsock
        .event_selections
        .get(&socket)
        .filter(|selection| selection.watch.is_none() && selection.mask & WATCHED_EVENTS != 0)
        .map(|selection| (selection.announce.clone(), selection.mask))
    else {
        return;
    };
    let Some(host) = winsock.sockets.get(&socket) else {
        return;
    };
    let Some(descriptor) = host.duplicate() else {
        return;
    };
    let listener = matches!(host, HostSocket::TcpListener(_));
    let started = descriptor.and_then(|fd| SocketWatch::start(fd, listener, mask, announce));
    match started {
        Ok(watch) => {
            if let Some(selection) = state.ws2().event_selections.get_mut(&socket) {
                selection.watch = Some(watch);
            }
        }
        Err(error) => tracing::warn!(socket, %error, "socket events cannot be watched"),
    }
}

/// Publish the connection attempts that ended since the last Winsock call.
fn settle_connects(engine: &mut dyn wie_cpu::CpuEngine, state: &mut WinApiState) {
    if state.ws2().connects.is_empty() {
        return;
    }
    for event in state.ws2().settle_connects() {
        state.kernel.sync.signal_event(event);
        // FD_CONNECT is the signal `base::win::ObjectWatcher` registers its
        // callback on, so the callback has to be queued by this signal —
        // not by whichever guest thread next happens to poll.
        crate::kernel32::os_floor::poll_threadpool_for_signal(engine, state, event);
    }
    let selected: Vec<u64> = state.ws2().event_selections.keys().copied().collect();
    for socket in selected {
        start_watch(state, socket);
    }
}

/// The kernel event object behind `handle`.
fn event_object(state: &WinApiState, handle: u64) -> Option<Arc<crate::sync_obj::EventObject>> {
    match state.kernel.sync.object(handle) {
        Some(crate::sync_obj::KernelObject::Event(event)) => Some(Arc::clone(event)),
        _ => None,
    }
}

/// `int WSAStartup(WORD wVersionRequested, LPWSADATA lpWSAData)`
///
/// Always succeeds (a real Winsock stack is available via `std::net`). The
/// `WSADATA` version fields echo the request; `wHighVersion` is 2.2.
fn handle_wsastartup(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let version_requested = low_u32(engine.read_rcx()?, "WSAStartup wVersionRequested")?;
    let wsadata_va = engine.read_rdx()?;
    if wsadata_va != 0 {
        // WSADATA layout (winsock2.h): wVersion, wHighVersion, iMaxSockets,
        // iMaxUdpDg, lpVendorInfo, then the two fixed ANSI strings.
        write_u16(
            engine,
            wsadata_va,
            u16::try_from(version_requested & 0xffff).unwrap_or(0),
        )?;
        write_u16(engine, wsadata_va.wrapping_add(2), 0x0202)?; // wHighVersion
        write_u16(engine, wsadata_va.wrapping_add(4), 0)?; // iMaxSockets
        write_u16(engine, wsadata_va.wrapping_add(6), 0)?; // iMaxUdpDg
        write_u64(engine, wsadata_va.wrapping_add(8), 0)?; // lpVendorInfo
        // szDescription is at offset 16 (257 chars), szSystemStatus at 273.
        crate::guest_string::write_fixed_ansi(
            engine,
            wsadata_va.wrapping_add(16),
            257,
            b"WIE Winsock",
        )?;
        crate::guest_string::write_fixed_ansi(
            engine,
            wsadata_va.wrapping_add(273),
            129,
            b"Running",
        )?;
    }
    finish(engine, 0)
}

/// `int WSACleanup(void)` — no per-process bookkeeping to tear down.
fn handle_wsacleanup(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    finish(engine, 0)
}

/// `int WSAGetLastError(void)` — routes through the process last-error slot,
/// mirroring how the `KERNEL32` `GetLastError` handler works.
fn handle_wsagetlasterror(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let value = u64::from(ctx.last_error().last_error());
    finish(ctx.engine, value)
}

/// `int WSASetLastError(int iError)`
fn handle_wsasetlasterror(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let error_raw = ctx.engine.read_rcx()?;
    let error = u32::try_from(error_raw & 0xffff_ffff).context("WSASetLastError value")?;
    // The alias, exactly like `SetLastError`: the dispatch boundary publishes
    // it to the guest's TEB (ADR-0005 stage 3).
    ctx.last_error().set_process_last_error(error);
    finish(&mut *ctx.engine, 0)
}

/// `SOCKET socket(int af, int type, int protocol)`
///
/// Accepts `AF_INET`/`AF_INET6` crossed with `SOCK_STREAM`/`SOCK_DGRAM`. The
/// handle starts as [`HostSocket::Unbound`] carrying that pair; `bind`,
/// `connect` and `sendto` materialise the host object the pair implies.
fn handle_socket(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let address_family = low_u32(engine.read_rcx()?, "socket af")?;
    let socket_type = low_u32(engine.read_rdx()?, "socket type")?;
    let proto = low_u32(engine.read_r8()?, "socket protocol")?;
    let family = match address_family {
        2 => AF_INET,
        23 => AF_INET6,
        _ => return finish_wsa_error(engine, state, WSAEAFNOSUPPORT),
    };
    let kind = if socket_type == u32::try_from(SOCK_STREAM).unwrap_or(u32::MAX) {
        SocketKind::Stream
    } else if socket_type == u32::try_from(SOCK_DGRAM).unwrap_or(u32::MAX) {
        SocketKind::Dgram
    } else {
        return finish_wsa_error(engine, state, WSAESOCKTNOSUPPORT);
    };
    // A non-zero protocol must be the one the socket type implies.
    let implied = match kind {
        SocketKind::Stream => IPPROTO_TCP,
        SocketKind::Dgram => IPPROTO_UDP,
    };
    if proto != 0 && proto != u32::try_from(implied).unwrap_or(u32::MAX) {
        return finish_wsa_error(engine, state, WSAEPROTONOSUPPORT);
    }
    let handle = {
        let winsock = state.ws2();
        winsock.insert_socket(HostSocket::Unbound { family, kind })
    };
    finish(engine, handle)
}

/// `int closesocket(SOCKET s)` — dropping the host object closes it.
fn handle_closesocket(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let socket = engine.read_rcx()?;
    // First, as a watch keeps the host socket open.
    overlapped::cancel(engine, state, socket, None);
    let (value, err) = {
        let winsock = state.ws2();
        if winsock.remove_socket(socket) {
            (0, 0)
        } else {
            (SOCKET_ERROR, WSAENOTSOCK)
        }
    };
    if err != 0 {
        return finish_wsa_error(engine, state, err);
    }
    finish(engine, value)
}

/// `int bind(SOCKET s, const struct sockaddr *name, int namelen)`
///
/// Materialises the host endpoint on the guest address: a `TcpListener` for a
/// stream socket, a `UdpSocket` for a datagram one. `std::net` binds and
/// listens a TCP socket in one step, so `listen` below is then a no-op.
fn handle_bind(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let socket = engine.read_rcx()?;
    let name_va = engine.read_rdx()?;
    let namelen = engine.read_r8()?;
    let Some(addr) = read_guest_sockaddr(engine, name_va, namelen)? else {
        return finish_wsa_error(engine, state, WSAEINVAL);
    };
    let guest_addr = addr.to_socket_addr();
    let (value, err) = {
        let winsock = state.ws2();
        match winsock.sockets.get_mut(&socket) {
            Some(slot) => match slot {
                HostSocket::Unbound { kind, .. } => {
                    let bound = match kind {
                        SocketKind::Stream => TcpListener::bind(guest_addr)
                            .map(HostSocket::TcpListener)
                            .map_err(|e| wsa_error_from_io(&e)),
                        SocketKind::Dgram => UdpSocket::bind(guest_addr)
                            .map(HostSocket::Udp)
                            .map_err(|e| wsa_error_from_io(&e)),
                    };
                    match bound {
                        Ok(host) => {
                            *slot = host;
                            winsock.wake_waits(socket);
                            (0, 0)
                        }
                        Err(code) => (SOCKET_ERROR, code),
                    }
                }
                _ => (SOCKET_ERROR, WSAEINVAL),
            },
            None => (SOCKET_ERROR, WSAENOTSOCK),
        }
    };
    if err != 0 {
        return finish_wsa_error(engine, state, err);
    }
    finish(engine, value)
}

/// `int listen(SOCKET s, int backlog)` — a no-op on a bound TCP socket
/// (std::net already listens); `WSAEOPNOTSUPP` on a datagram socket, which
/// Winsock rejects the same way.
fn handle_listen(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let socket = engine.read_rcx()?;
    let _backlog = engine.read_rdx()?;
    let (value, err) = {
        let winsock = state.ws2();
        match winsock.sockets.get_mut(&socket) {
            Some(slot) => match slot {
                HostSocket::TcpListener(_) => (0, 0),
                HostSocket::Udp(_) => (SOCKET_ERROR, WSAEOPNOTSUPP),
                HostSocket::Unbound { .. } | HostSocket::TcpStream(_) => (SOCKET_ERROR, WSAEINVAL),
            },
            None => (SOCKET_ERROR, WSAENOTSOCK),
        }
    };
    if err != 0 {
        return finish_wsa_error(engine, state, err);
    }
    finish(engine, value)
}

/// `SOCKET accept(SOCKET s, struct sockaddr *addr, int *addrlen)`
///
/// Drains a connection already pulled from the listener by the `select`
/// probe; otherwise blocks on the host listener.
fn handle_accept(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let socket = engine.read_rcx()?;
    let addr_va = engine.read_rdx()?;
    let addrlen_va = engine.read_r8()?;
    let (value, err) = {
        let winsock = state.ws2();
        let nonblocking = winsock.is_nonblocking(socket);
        match winsock.sockets.get_mut(&socket) {
            Some(HostSocket::TcpListener(listener)) => {
                let pending = winsock
                    .pending_accepts
                    .get_mut(&socket)
                    .and_then(|queue| queue.pop());
                match pending {
                    Some(stream) => {
                        let peer = stream.peer_addr().ok();
                        let handle = winsock.insert_socket(HostSocket::TcpStream(stream));
                        if let Some(peer) = peer {
                            write_guest_sockaddr(
                                engine,
                                addr_va,
                                addrlen_va,
                                GuestSockAddr::from_socket_addr(peer),
                            )?
                            .map_err(|_| anyhow::anyhow!("accept peer address too long"))?;
                        }
                        (handle, 0)
                    }
                    // The mode is applied per call, as in [`stream_recv`]. A
                    // blocking `accept` finds its connection above:
                    // [`wait::before_receive`] waited for it.
                    None => match listener
                        .set_nonblocking(nonblocking)
                        .and_then(|()| listener.accept())
                    {
                        Ok((stream, peer)) => {
                            let handle = winsock.insert_socket(HostSocket::TcpStream(stream));
                            write_guest_sockaddr(
                                engine,
                                addr_va,
                                addrlen_va,
                                GuestSockAddr::from_socket_addr(peer),
                            )?
                            .map_err(|_| anyhow::anyhow!("accept peer address too long"))?;
                            (handle, 0)
                        }
                        Err(e) => (INVALID_SOCKET, wsa_error_from_io(&e)),
                    },
                }
            }
            // A datagram socket has no connection to accept.
            Some(HostSocket::Udp(_)) => (INVALID_SOCKET, WSAEOPNOTSUPP),
            Some(HostSocket::Unbound { .. } | HostSocket::TcpStream(_)) | None => {
                (INVALID_SOCKET, WSAENOTSOCK)
            }
        }
    };
    if err != 0 {
        return finish_wsa_error(engine, state, err);
    }
    // The new socket has the properties of the listening one, this mode included.
    let winsock = state.ws2();
    let nonblocking = winsock.is_nonblocking(socket);
    winsock.set_nonblocking(value, nonblocking);
    finish(engine, value)
}

/// `int connect(SOCKET s, const struct sockaddr *name, int namelen)`
///
/// Starts the host connection of a stream socket ([`connect_stream`]), or — for
/// a datagram socket — records the default peer that a later `send`/`recv`
/// addresses.
fn handle_connect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let socket = engine.read_rcx()?;
    let name_va = engine.read_rdx()?;
    let namelen = engine.read_r8()?;
    let Some(addr) = read_guest_sockaddr(engine, name_va, namelen)? else {
        return finish_wsa_error(engine, state, WSAEINVAL);
    };
    let guest_addr = addr.to_socket_addr();
    let (value, err) = {
        let winsock = state.ws2();
        winsock.unbind_for_connect(socket, guest_addr);
        match winsock.sockets.get_mut(&socket) {
            Some(slot) => match slot {
                HostSocket::Unbound { kind, family } => match kind {
                    SocketKind::Stream => {
                        let code = connect_stream(state, socket, guest_addr)?;
                        (if code == 0 { 0 } else { SOCKET_ERROR }, code)
                    }
                    SocketKind::Dgram => {
                        let create = UdpSocket::bind(HostSocket::wildcard(*family))
                            .map_err(|e| wsa_error_from_io(&e));
                        match create {
                            Ok(datagram) => match datagram.connect(guest_addr) {
                                Ok(()) => {
                                    *slot = HostSocket::Udp(datagram);
                                    (0, 0)
                                }
                                Err(e) => (SOCKET_ERROR, wsa_error_from_io(&e)),
                            },
                            Err(code) => (SOCKET_ERROR, code),
                        }
                    }
                },
                // Re-connecting a datagram socket just moves the default peer.
                // A datagram `connect` has no handshake to wait for, so it
                // reports success even on a non-blocking socket.
                HostSocket::Udp(datagram) => match datagram.connect(guest_addr) {
                    Ok(()) => (0, 0),
                    Err(e) => (SOCKET_ERROR, wsa_error_from_io(&e)),
                },
                HostSocket::TcpStream(_) => (SOCKET_ERROR, WSAEISCONN),
                HostSocket::TcpListener(_) => (SOCKET_ERROR, WSAEINVAL),
            },
            None => (SOCKET_ERROR, WSAENOTSOCK),
        }
    };
    if err != 0 {
        return finish_wsa_error(engine, state, err);
    }
    finish(engine, value)
}

/// Connect the unbound stream `socket` to `peer`, returning the Winsock code.
///
/// A blocking call parks its thread until the attempt settles and comes back
/// here for the outcome; a refused loopback connect surfaces as
/// `WSAECONNREFUSED`. A non-blocking one answers `WSAEWOULDBLOCK` at once: MSDN
/// is explicit that `connect` cannot report 0 there, and [`settle_connects`]
/// publishes the outcome.
fn connect_stream(state: &mut WinApiState, socket: u64, peer: SocketAddr) -> Result<u32> {
    let tid = state.current_tid();
    let attempt = match state.ws2().connects.get(&socket).map(Arc::clone) {
        Some(attempt) if attempt.waiter == Some(tid) => attempt,
        Some(_) => return Ok(WSAEALREADY),
        None => {
            let nonblocking = state.ws2().is_nonblocking(socket);
            let selected = state
                .ws2()
                .event_selections
                .get(&socket)
                .filter(|selection| selection.mask & (1 << FD_CONNECT_BIT) != 0)
                .map(|selection| selection.announce.clone());
            let waiter = (!nonblocking).then_some(tid);
            let started =
                ConnectAttempt::start(waiter, peer, selected, move || connect::connect(peer));
            let attempt = match started {
                Ok(attempt) => attempt,
                Err(e) => return Ok(wsa_error_from_io(&e)),
            };
            state.ws2().connects.insert(socket, Arc::clone(&attempt));
            if nonblocking {
                return Ok(WSAEWOULDBLOCK);
            }
            attempt
        }
    };
    // Sampled before the outcome is looked at, so a wake in between is seen.
    let observed = attempt.wake.observe();
    if let Some(settled) = attempt.take_settled() {
        state.ws2().connects.remove(&socket);
        return Ok(state.ws2().install_connect(socket, settled.outcome));
    }
    state.pthread().parks.insert(
        tid,
        crate::pthread::PtPark {
            queue: Arc::clone(&attempt.wake),
            observed,
            deadline: None,
        },
    );
    Err(crate::WinApiControlSignal::HostPark {
        reason: crate::HostParkReason::PthreadWait,
    }
    .into())
}

/// Read the guest buffer of a `send`-family call.
///
/// `Ok(None)` when the request exceeds [`MAX_IO_COPY`] — the caller reports
/// `WSAEINVAL` rather than allocating whatever the guest asked for.
fn read_io_buffer(
    engine: &mut dyn wie_cpu::CpuEngine,
    buf_va: u64,
    len: u32,
) -> Result<Option<Vec<u8>>> {
    let len_usize = usize::try_from(len).context("I/O length does not fit usize")?;
    if len_usize > MAX_IO_COPY {
        return Ok(None);
    }
    let mut bytes = vec![0_u8; len_usize];
    if len_usize != 0 {
        engine.mem_read(buf_va, &mut bytes)?;
    }
    Ok(Some(bytes))
}

/// The host datagram socket for `handle`, materialising a wildcard-bound one
/// when the guest used `sendto`/`recvfrom` on a socket it never bound.
///
/// Winsock implicitly binds there too; without it the guest would have no
/// ephemeral port to send from or receive on.
fn ensure_datagram(winsock: &mut Ws2State, handle: u64) -> Option<&mut UdpSocket> {
    let mut socket = winsock.sockets.remove(&handle)?;
    if matches!(
        socket,
        HostSocket::Unbound {
            kind: SocketKind::Dgram,
            ..
        }
    ) {
        let family = socket.family();
        match UdpSocket::bind(HostSocket::wildcard(family)) {
            Ok(datagram) => socket = HostSocket::Udp(datagram),
            Err(_) => {
                winsock.sockets.insert(handle, socket);
                return None;
            }
        }
    }
    winsock.sockets.insert(handle, socket);
    match winsock.sockets.get_mut(&handle)? {
        HostSocket::Udp(datagram) => Some(datagram),
        _ => None,
    }
}

/// `int send(SOCKET s, const char *buf, int len, int flags)`
///
/// Blocks until the host accepts the bytes (the guest thread blocks, like a
/// park). On a connected datagram socket this sends one datagram to the peer.
/// Flags are ignored — `MSG_DONTROUTE` has no loopback effect.
fn handle_send(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let socket = engine.read_rcx()?;
    let buf_va = engine.read_rdx()?;
    let len = low_u32(engine.read_r8()?, "send len")?;
    let _flags = engine.read_r9()?;
    let Some(bytes) = read_io_buffer(engine, buf_va, len)? else {
        return finish_wsa_error(engine, state, WSAEINVAL);
    };
    let (value, err) = {
        let winsock = state.ws2();
        match winsock.sockets.get_mut(&socket) {
            Some(HostSocket::TcpStream(stream)) => match stream.write(&bytes) {
                Ok(transferred) => (u64::try_from(transferred).unwrap_or(0), 0),
                Err(e) => (SOCKET_ERROR, wsa_error_from_io(&e)),
            },
            Some(HostSocket::Udp(datagram)) => match datagram.send(&bytes) {
                Ok(transferred) => (u64::try_from(transferred).unwrap_or(0), 0),
                Err(e) => (SOCKET_ERROR, wsa_error_from_io(&e)),
            },
            Some(HostSocket::Unbound { .. } | HostSocket::TcpListener(_)) => {
                (SOCKET_ERROR, WSAENOTCONN)
            }
            None => (SOCKET_ERROR, WSAENOTSOCK),
        }
    };
    if err != 0 {
        return finish_wsa_error(engine, state, err);
    }
    finish(engine, value)
}

/// `int sendto(SOCKET s, const char *buf, int len, int flags,
///             const struct sockaddr *to, int tolen)`
///
/// One datagram to `to`. On a stream socket the address is ignored and the
/// bytes go down the existing connection — what Winsock documents.
fn handle_sendto(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let socket = engine.read_rcx()?;
    let buf_va = engine.read_rdx()?;
    let len = low_u32(engine.read_r8()?, "sendto len")?;
    let _flags = engine.read_r9()?;
    let to_va = arg(engine, 4)?;
    let tolen = arg(engine, 5)?;
    let Some(bytes) = read_io_buffer(engine, buf_va, len)? else {
        return finish_wsa_error(engine, state, WSAEINVAL);
    };
    let Some(destination) = read_guest_sockaddr(engine, to_va, tolen)? else {
        return finish_wsa_error(engine, state, WSAEINVAL);
    };
    let target = destination.to_socket_addr();
    let (value, err) = {
        let winsock = state.ws2();
        let is_stream = matches!(winsock.sockets.get(&socket), Some(HostSocket::TcpStream(_)));
        if is_stream {
            match winsock.sockets.get_mut(&socket) {
                Some(HostSocket::TcpStream(stream)) => match stream.write(&bytes) {
                    Ok(transferred) => (u64::try_from(transferred).unwrap_or(0), 0),
                    Err(e) => (SOCKET_ERROR, wsa_error_from_io(&e)),
                },
                _ => (SOCKET_ERROR, WSAENOTSOCK),
            }
        } else {
            match ensure_datagram(winsock, socket) {
                Some(datagram) => match datagram.send_to(&bytes, target) {
                    Ok(transferred) => (u64::try_from(transferred).unwrap_or(0), 0),
                    Err(e) => (SOCKET_ERROR, wsa_error_from_io(&e)),
                },
                None => match winsock.sockets.contains_key(&socket) {
                    true => (SOCKET_ERROR, WSAENOTCONN),
                    false => (SOCKET_ERROR, WSAENOTSOCK),
                },
            }
        }
    };
    if err != 0 {
        return finish_wsa_error(engine, state, err);
    }
    finish(engine, value)
}

/// `int recv(SOCKET s, char *buf, int len, int flags)`
fn handle_recv(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let socket = engine.read_rcx()?;
    let buf_va = engine.read_rdx()?;
    let len = low_u32(engine.read_r8()?, "recv len")?;
    let flags = low_u32(engine.read_r9()?, "recv flags")?;
    let cap = usize::try_from(len).context("recv len does not fit usize")?;
    if cap > MAX_IO_COPY {
        return finish_wsa_error(engine, state, WSAEINVAL);
    }
    let mut bytes = vec![0_u8; cap];
    let (value, err) = {
        let winsock = state.ws2();
        if let Some((parked, _peer)) = pending_datagram(winsock, socket, flags & MSG_PEEK != 0) {
            let copied = parked.len().min(cap);
            let slice = parked
                .get(..copied)
                .context("datagram slice out of range")?;
            engine.mem_write(buf_va, slice)?;
            (u64::try_from(copied).unwrap_or(0), 0)
        } else {
            let nonblocking = winsock.is_nonblocking(socket);
            match winsock.sockets.get_mut(&socket) {
                Some(HostSocket::TcpStream(stream)) => {
                    match stream_recv(stream, &mut bytes, flags, nonblocking) {
                        Ok(0) => (0, 0), // graceful peer close → recv returns 0
                        Ok(transferred) => {
                            let written = bytes
                                .get(..transferred)
                                .context("recv slice out of range")?;
                            engine.mem_write(buf_va, written)?;
                            (u64::try_from(transferred).unwrap_or(0), 0)
                        }
                        Err(e) => (SOCKET_ERROR, wsa_error_from_io(&e)),
                    }
                }
                Some(HostSocket::Udp(datagram)) => {
                    match datagram_recv(datagram, &mut bytes, flags, nonblocking) {
                        Ok(transferred) => {
                            let written = bytes
                                .get(..transferred)
                                .context("recv slice out of range")?;
                            engine.mem_write(buf_va, written)?;
                            (u64::try_from(transferred).unwrap_or(0), 0)
                        }
                        Err(e) => (SOCKET_ERROR, wsa_error_from_io(&e)),
                    }
                }
                Some(HostSocket::Unbound { .. } | HostSocket::TcpListener(_)) => {
                    (SOCKET_ERROR, WSAENOTCONN)
                }
                None => (SOCKET_ERROR, WSAENOTSOCK),
            }
        }
    };
    if err != 0 {
        return finish_wsa_error(engine, state, err);
    }
    finish(engine, value)
}

/// `int recvfrom(SOCKET s, char *buf, int len, int flags,
///               struct sockaddr *from, int *fromlen)`
///
/// One datagram from any sender, with the source address written back. On a
/// stream socket it behaves as `recv` and reports the connected peer.
fn handle_recvfrom(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let socket = engine.read_rcx()?;
    let buf_va = engine.read_rdx()?;
    let len = low_u32(engine.read_r8()?, "recvfrom len")?;
    let flags = low_u32(engine.read_r9()?, "recvfrom flags")?;
    let from_va = arg(engine, 4)?;
    let fromlen_va = arg(engine, 5)?;
    let cap = usize::try_from(len).context("recvfrom len does not fit usize")?;
    if cap > MAX_IO_COPY {
        return finish_wsa_error(engine, state, WSAEINVAL);
    }
    let mut bytes = vec![0_u8; cap];
    let (value, err, source) = {
        let winsock = state.ws2();
        if let Some((parked, peer)) = pending_datagram(winsock, socket, flags & MSG_PEEK != 0) {
            let copied = parked.len().min(cap);
            let slice = parked
                .get(..copied)
                .context("datagram slice out of range")?;
            engine.mem_write(buf_va, slice)?;
            (u64::try_from(copied).unwrap_or(0), 0, Some(peer))
        } else if matches!(winsock.sockets.get(&socket), Some(HostSocket::TcpStream(_))) {
            let nonblocking = winsock.is_nonblocking(socket);
            match winsock.sockets.get_mut(&socket) {
                Some(HostSocket::TcpStream(stream)) => {
                    match stream_recv(stream, &mut bytes, flags, nonblocking) {
                        Ok(transferred) => {
                            let written = bytes
                                .get(..transferred)
                                .context("recvfrom slice out of range")?;
                            engine.mem_write(buf_va, written)?;
                            let peer = stream.peer_addr().ok();
                            (u64::try_from(transferred).unwrap_or(0), 0, peer)
                        }
                        Err(e) => (SOCKET_ERROR, wsa_error_from_io(&e), None),
                    }
                }
                _ => (SOCKET_ERROR, WSAENOTSOCK, None),
            }
        } else if matches!(
            winsock.sockets.get(&socket),
            Some(HostSocket::TcpListener(_))
        ) {
            (SOCKET_ERROR, WSAENOTCONN, None)
        } else if !winsock.sockets.contains_key(&socket) {
            (SOCKET_ERROR, WSAENOTSOCK, None)
        } else {
            let nonblocking = winsock.is_nonblocking(socket);
            match ensure_datagram(winsock, socket) {
                Some(datagram) => {
                    match datagram_recv_from(datagram, &mut bytes, flags, nonblocking) {
                        Ok((transferred, peer)) => {
                            let written = bytes
                                .get(..transferred)
                                .context("recvfrom slice out of range")?;
                            engine.mem_write(buf_va, written)?;
                            (u64::try_from(transferred).unwrap_or(0), 0, Some(peer))
                        }
                        Err(e) => (SOCKET_ERROR, wsa_error_from_io(&e), None),
                    }
                }
                // The socket exists but is not a datagram socket: a stream
                // handle that was never connected has no peer to read from.
                None => (SOCKET_ERROR, WSAENOTCONN, None),
            }
        }
    };
    if err != 0 {
        return finish_wsa_error(engine, state, err);
    }
    if let Some(source) = source
        && let Err(code) = write_guest_sockaddr(
            engine,
            from_va,
            fromlen_va,
            GuestSockAddr::from_socket_addr(source),
        )?
    {
        return finish_wsa_error(engine, state, code);
    }
    finish(engine, value)
}

/// `int getsockname(SOCKET s, struct sockaddr *name, int *namelen)`
fn handle_getsockname(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let socket = engine.read_rcx()?;
    let name_va = engine.read_rdx()?;
    let namelen_va = engine.read_r8()?;
    let (local, err) = {
        let winsock = state.ws2();
        match winsock.sockets.get_mut(&socket) {
            Some(slot) => {
                let reported = match slot {
                    HostSocket::TcpListener(listener) => listener.local_addr().ok(),
                    HostSocket::TcpStream(stream) => stream.local_addr().ok(),
                    HostSocket::Udp(datagram) => datagram.local_addr().ok(),
                    HostSocket::Unbound { family, .. } => Some(HostSocket::wildcard(*family)),
                };
                match reported {
                    Some(addr) => (Some(addr), 0),
                    None => (None, WSASYSCALLFAILURE),
                }
            }
            None => (None, WSAENOTSOCK),
        }
    };
    if err != 0 {
        return finish_wsa_error(engine, state, err);
    }
    if let Some(local) = local
        && let Err(code) = write_guest_sockaddr(
            engine,
            name_va,
            namelen_va,
            GuestSockAddr::from_socket_addr(local),
        )?
    {
        return finish_wsa_error(engine, state, code);
    }
    finish(engine, 0)
}

/// `int getpeername(SOCKET s, struct sockaddr *name, int *namelen)`
fn handle_getpeername(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let socket = engine.read_rcx()?;
    let name_va = engine.read_rdx()?;
    let namelen_va = engine.read_r8()?;
    let (peer, err) = {
        let winsock = state.ws2();
        match winsock.sockets.get_mut(&socket) {
            Some(HostSocket::TcpStream(stream)) => match stream.peer_addr() {
                Ok(addr) => (Some(addr), 0),
                Err(e) => (None, wsa_error_from_io(&e)),
            },
            Some(HostSocket::Udp(datagram)) => match datagram.peer_addr() {
                Ok(addr) => (Some(addr), 0),
                // An unconnected datagram socket has no peer.
                Err(_) => (None, WSAENOTCONN),
            },
            // Unbound / listening sockets are not connected.
            Some(HostSocket::Unbound { .. } | HostSocket::TcpListener(_)) => (None, WSAENOTCONN),
            None => (None, WSAENOTSOCK),
        }
    };
    if err != 0 {
        return finish_wsa_error(engine, state, err);
    }
    if let Some(peer) = peer
        && let Err(code) = write_guest_sockaddr(
            engine,
            name_va,
            namelen_va,
            GuestSockAddr::from_socket_addr(peer),
        )?
    {
        return finish_wsa_error(engine, state, code);
    }
    finish(engine, 0)
}

/// `int shutdown(SOCKET s, int how)` — SD_RECEIVE=0, SD_SEND=1, SD_BOTH=2.
fn handle_shutdown(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let socket = engine.read_rcx()?;
    let shutdown_how = low_u32(engine.read_rdx()?, "shutdown how")?;
    let shutdown_how = match shutdown_how {
        0 => Shutdown::Read,
        1 => Shutdown::Write,
        2 => Shutdown::Both,
        _ => return finish_wsa_error(engine, state, WSAEINVAL),
    };
    let (value, err) = {
        let winsock = state.ws2();
        match winsock.sockets.get_mut(&socket) {
            Some(HostSocket::TcpStream(stream)) => match stream.shutdown(shutdown_how) {
                Ok(()) => (0, 0),
                Err(e) => (SOCKET_ERROR, wsa_error_from_io(&e)),
            },
            Some(HostSocket::Udp(_)) => (0, 0),
            Some(HostSocket::Unbound { .. } | HostSocket::TcpListener(_)) => {
                (SOCKET_ERROR, WSAENOTCONN)
            }
            None => (SOCKET_ERROR, WSAENOTSOCK),
        }
    };
    if err != 0 {
        return finish_wsa_error(engine, state, err);
    }
    finish(engine, value)
}

/// Decode a 4-byte little-endian option value (`BOOL`/`int` options).
fn option_u32(value: &[u8]) -> Option<u32> {
    let bytes: [u8; 4] = value.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

/// Apply one option to the host object, for the options `std::net` can express.
///
/// Everything else is only recorded (see [`SocketOptions`]). A host-level
/// failure is returned as a Winsock code so `setsockopt` can report it, as
/// Windows does — it never fails silently.
fn apply_option(socket: &mut HostSocket, level: i32, optname: i32, value: &[u8]) -> Option<u32> {
    let as_bool = option_u32(value).is_some_and(|raw| raw != 0);
    match (level, optname) {
        (IPPROTO_TCP, TCP_NODELAY) => match socket {
            HostSocket::TcpStream(stream) => stream
                .set_nodelay(as_bool)
                .err()
                .map(|e| wsa_error_from_io(&e)),
            _ => None,
        },
        (SOL_SOCKET, SO_RCVTIMEO) => {
            let timeout = option_u32(value)
                .map(|millis| Duration::from_millis(u64::from(millis)))
                .filter(|_| as_bool);
            match socket {
                HostSocket::TcpStream(stream) => stream
                    .set_read_timeout(timeout)
                    .err()
                    .map(|e| wsa_error_from_io(&e)),
                HostSocket::Udp(datagram) => datagram
                    .set_read_timeout(timeout)
                    .err()
                    .map(|e| wsa_error_from_io(&e)),
                _ => None,
            }
        }
        (SOL_SOCKET, SO_SNDTIMEO) => {
            let timeout = option_u32(value)
                .map(|millis| Duration::from_millis(u64::from(millis)))
                .filter(|_| as_bool);
            match socket {
                HostSocket::TcpStream(stream) => stream
                    .set_write_timeout(timeout)
                    .err()
                    .map(|e| wsa_error_from_io(&e)),
                _ => None,
            }
        }
        // Stored only: `std::net` cannot change the host default, and the host
        // default is what a dual-stack guest expects.
        (IPPROTO_IPV6, IPV6_V6ONLY) => None,
        (SOL_SOCKET, SO_BROADCAST) => match socket {
            HostSocket::Udp(datagram) => datagram
                .set_broadcast(as_bool)
                .err()
                .map(|e| wsa_error_from_io(&e)),
            _ => None,
        },
        _ => None,
    }
}

/// `int setsockopt(SOCKET s, int level, int optname, const char *optval,
///                 int optlen)`
///
/// Records every option so `getsockopt` reports what the guest set, and applies
/// the ones the host can honour: `TCP_NODELAY`, `SO_RCVTIMEO`, `SO_SNDTIMEO`
/// and `SO_BROADCAST`. The rest (`SO_REUSEADDR`, `IPV6_V6ONLY`, buffer sizes,
/// keep-alive, …) are accepted and stored: between two host sockets in one
/// process their effects are not observable, and rejecting them would break
/// every app that tunes them out of habit.
fn handle_setsockopt(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let socket = engine.read_rcx()?;
    let level = i32::try_from(low_u32(engine.read_rdx()?, "setsockopt level")?)
        .context("setsockopt level")?;
    // Signed: `SO_EXCLUSIVEADDRUSE` is -5.
    let optname = low_u32(engine.read_r8()?, "setsockopt optname")?.cast_signed();
    let optval_va = engine.read_r9()?;
    let optlen = low_u32(arg(engine, 4)?, "setsockopt optlen")?;
    let optlen_usize = usize::try_from(optlen).context("optlen does not fit usize")?;
    if optlen_usize > MAX_IO_COPY {
        return finish_wsa_error(engine, state, WSAEINVAL);
    }
    let mut value = vec![0_u8; optlen_usize];
    if optval_va != 0 && optlen_usize != 0 {
        engine.mem_read(optval_va, &mut value)?;
    }
    let (value_out, err) = {
        let winsock = state.ws2();
        match winsock.sockets.get_mut(&socket) {
            Some(slot) => {
                let applied = apply_option(slot, level, optname, &value);
                winsock
                    .options
                    .entry(socket)
                    .or_default()
                    .set(level, optname, &value);
                match applied {
                    Some(code) => (SOCKET_ERROR, code),
                    None => (0, 0),
                }
            }
            None => (SOCKET_ERROR, WSAENOTSOCK),
        }
    };
    if err != 0 {
        return finish_wsa_error(engine, state, err);
    }
    finish(engine, value_out)
}

/// `int getsockopt(SOCKET s, int level, int optname, char *optval,
///                 int *optlen)`
///
/// Reports what the guest last set; for an option it never set, the value
/// Windows would report on a fresh socket — a zero `int` and length 4, which is
/// exactly right for `TCP_NODELAY` (off). `SO_TYPE` reports the socket type the
/// guest asked for, and `SO_ERROR` reports the deferred `connect` outcome
/// (nothing pending reads as 0, so the fallback is right there too).
fn handle_getsockopt(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let socket = engine.read_rcx()?;
    let level = i32::try_from(low_u32(engine.read_rdx()?, "getsockopt level")?)
        .context("getsockopt level")?;
    let optname = low_u32(engine.read_r8()?, "getsockopt optname")?.cast_signed();
    let optval_va = engine.read_r9()?;
    let optlen_va = arg(engine, 4)?;
    if optlen_va == 0 {
        return finish_wsa_error(engine, state, WSAEFAULT);
    }
    let supplied = usize::try_from(read_u32(engine, optlen_va)?).unwrap_or(0);
    let (recorded, stored_type, err) = {
        let winsock = state.ws2();
        match winsock.sockets.get(&socket) {
            Some(slot) => {
                let stored = winsock
                    .options
                    .get(&socket)
                    .and_then(|options| options.get(level, optname))
                    .map(<[u8]>::to_vec);
                (stored, slot.kind(), 0)
            }
            None => (None, None, WSAENOTSOCK),
        }
    };
    if err != 0 {
        return finish_wsa_error(engine, state, err);
    }
    // `SO_ERROR` reports the connection attempt a non-blocking `connect`
    // deferred, and the read clears it — the documented way to collect one.
    let deferred = match (level, optname) {
        (SOL_SOCKET, SO_ERROR) => state.ws2().take_connect_outcome(socket),
        _ => None,
    };
    if let Some(code) = deferred {
        if optval_va != 0 && supplied < 4 {
            write_u32(engine, optlen_va, 4)?;
            return finish_wsa_error(engine, state, WSAEFAULT);
        }
        if optval_va != 0 {
            engine.mem_write(optval_va, &code.to_le_bytes())?;
        }
        write_u32(engine, optlen_va, 4)?;
        return finish(engine, 0);
    }
    let value = recorded.unwrap_or_else(|| {
        if level == SOL_SOCKET && optname == SO_TYPE {
            let raw = match stored_type {
                Some(SocketKind::Dgram) => u32::try_from(SOCK_DGRAM).unwrap_or(2),
                _ => u32::try_from(SOCK_STREAM).unwrap_or(1),
            };
            return raw.to_le_bytes().to_vec();
        }
        0_u32.to_le_bytes().to_vec()
    });
    if optval_va != 0 && supplied < value.len() {
        // Windows reports the required length and fails.
        write_u32(
            engine,
            optlen_va,
            u32::try_from(value.len()).unwrap_or(u32::MAX),
        )?;
        return finish_wsa_error(engine, state, WSAEFAULT);
    }
    if optval_va != 0 {
        engine.mem_write(optval_va, &value)?;
    }
    write_u32(
        engine,
        optlen_va,
        u32::try_from(value.len()).unwrap_or(u32::MAX),
    )?;
    finish(engine, 0)
}

/// What one `recv` on `handle` would return now, or the Winsock error.
// shortcut: counts at most 64 KiB of a stream, use the host's own `FIONREAD` when
// a guest sizes one buffer from it
fn available_bytes(winsock: &mut Ws2State, handle: u64) -> Result<u32, u32> {
    let readable = winsock.is_readable(handle);
    let count = match winsock.sockets.get_mut(&handle) {
        None => return Err(WSAENOTSOCK),
        Some(HostSocket::TcpStream(stream)) if readable => {
            let mut buffer = vec![0_u8; 1 << 16];
            // The probe above left the host socket blocking, and saw data, the
            // end of the stream or an error: none of them waits.
            stream
                .peek(&mut buffer)
                .map_err(|error| wsa_error_from_io(&error))?
        }
        Some(HostSocket::Udp(_)) => {
            pending_datagram(winsock, handle, true).map_or(0, |(bytes, _peer)| bytes.len())
        }
        Some(_) => 0,
    };
    Ok(u32::try_from(count).unwrap_or(u32::MAX))
}

/// `int ioctlsocket(SOCKET s, long cmd, u_long *argp)`
///
/// `FIONBIO` flips non-blocking mode (1 = non-blocking, 0 = blocking): it is
/// recorded in the socket table, where `connect` reads it, and applied to the
/// host socket the same way `WSAIoctl`'s `FIONBIO` does. `FIONREAD` answers with
/// [`available_bytes`]; everything else fails with `WSAEINVAL`.
fn handle_ioctlsocket(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let socket = engine.read_rcx()?;
    let ioctl_command = low_u32(engine.read_rdx()?, "ioctlsocket cmd")?;
    let argp_va = engine.read_r8()?;
    if ioctl_command == FIONREAD && argp_va != 0 {
        return match available_bytes(state.ws2(), socket) {
            Ok(count) => {
                write_u32(engine, argp_va, count)?;
                finish(engine, 0)
            }
            Err(error) => finish_wsa_error(engine, state, error),
        };
    }
    if (ioctl_command != FIONBIO_32 && ioctl_command != FIONBIO_64) || argp_va == 0 {
        return finish_wsa_error(engine, state, WSAEINVAL);
    }
    let enable = read_u32(engine, argp_va)? != 0;
    let (value, err) = {
        let winsock = state.ws2();
        match winsock.sockets.get_mut(&socket) {
            Some(slot) => {
                let applied = match slot {
                    HostSocket::TcpStream(stream) => Some(stream.set_nonblocking(enable)),
                    HostSocket::TcpListener(listener) => Some(listener.set_nonblocking(enable)),
                    HostSocket::Udp(datagram) => Some(datagram.set_nonblocking(enable)),
                    HostSocket::Unbound { .. } => None,
                };
                match applied {
                    Some(Ok(())) => {
                        winsock.set_nonblocking(socket, enable);
                        (0, 0)
                    }
                    Some(Err(e)) => (SOCKET_ERROR, wsa_error_from_io(&e)),
                    // Nothing to switch on the host yet: the mode takes effect
                    // when `bind`/`connect` materialises the host object, and
                    // `connect` reads it from the socket table either way.
                    None => {
                        winsock.set_nonblocking(socket, enable);
                        (0, 0)
                    }
                }
            }
            None => (SOCKET_ERROR, WSAENOTSOCK),
        }
    };
    if err != 0 {
        return finish_wsa_error(engine, state, err);
    }
    finish(engine, value)
}

/// `int select(int nfds, fd_set *readfds, fd_set *writefds, fd_set *exceptfds,
///             const struct timeval *timeout)`
///
/// One non-consuming probe ([`probe_events`]) per candidate socket. If none is
/// ready the thread parks until the watcher thread has news of one, and the
/// call looks again; a NULL `timeout` waits forever, as Winsock specifies. The
/// result `fd_set`s are rewritten in place with the ready handles and the ready
/// count returned.
///
/// `exceptfds` reports a non-blocking `connect` that failed, and nothing else:
/// out-of-band data needs `sockatmark`, which this crate cannot call. The
/// guest's own `recv(MSG_OOB)` surfaces the truth.
fn handle_select(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _nfds = ctx.engine.read_rcx()?;
    let readfds_va = ctx.engine.read_rdx()?;
    let writefds_va = ctx.engine.read_r8()?;
    let exceptfds_va = ctx.engine.read_r9()?;
    let timeout_va = arg(ctx.engine, 4)?;

    let read_candidates = read_fd_set(ctx.engine, readfds_va)?;
    let write_candidates = read_fd_set(ctx.engine, writefds_va)?;
    let except_candidates = read_fd_set(ctx.engine, exceptfds_va)?;
    let timeout = read_select_timeout(ctx.engine, timeout_va)?;
    let look = Look::begin(ctx)?;
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let winsock = state.ws2();
    let ready_reads: Vec<u64> = read_candidates
        .iter()
        .copied()
        .filter(|socket| winsock.is_readable(*socket))
        .collect();
    let ready_writes: Vec<u64> = write_candidates
        .iter()
        .copied()
        .filter(|socket| socket_writable(winsock, *socket))
        .collect();
    let failed: Vec<u64> = except_candidates
        .iter()
        .copied()
        .filter(|socket| winsock.connect_failed(*socket))
        .collect();
    if ready_reads.is_empty() && ready_writes.is_empty() && failed.is_empty() {
        let sockets = [read_candidates, write_candidates, except_candidates].concat();
        // Closed while the call waited for it, or never one.
        if sockets
            .iter()
            .any(|socket| !winsock.sockets.contains_key(socket))
        {
            return finish_wsa_error(engine, state, WSAENOTSOCK);
        }
        if let Some(park) = look.park(state, sockets, timeout) {
            return Err(park);
        }
    }

    write_fd_set(engine, readfds_va, &ready_reads)?;
    write_fd_set(engine, writefds_va, &ready_writes)?;
    write_fd_set(engine, exceptfds_va, &failed)?;
    // A socket ready in several sets counts once (Windows semantics).
    let ready: foldhash::HashSet<u64> = [ready_reads, ready_writes, failed]
        .into_iter()
        .flatten()
        .collect();
    let count = u64::try_from(ready.len()).unwrap_or(0);
    finish(engine, count)
}

/// One row of a guest `WSAPOLLFD` array, resolved.
#[derive(Debug, Clone, Copy)]
struct PollEntry {
    /// Byte offset of the row in the guest array.
    va: u64,
    /// The guest `SOCKET`.
    fd: u64,
    /// The requested `POLL*` bits.
    events: u16,
}

/// `int WSAPoll(LPWSAPOLLFD fdArray, ULONG fds, INT timeout)`
///
/// The same probe as `select`, over `WSAPOLLFD` rows instead of `fd_set`s:
/// each row's `revents` is cleared and then set to the readiness bits the probe
/// observed. `timeout` is milliseconds (`-1` waits forever, `0` polls once).
/// A handle this module does not own reports `POLLNVAL`, exactly like Winsock,
/// and counts towards the return value.
fn handle_wsa_poll(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let arr_va = engine.read_rcx()?;
    let count = usize::try_from(low_u32(engine.read_rdx()?, "WSAPoll fds")?).unwrap_or(0);
    let timeout_ms =
        i32::try_from(low_u32(engine.read_r8()?, "WSAPoll timeout")?).context("WSAPoll timeout")?;
    if arr_va == 0 {
        return finish_wsa_error(engine, ctx.state, WSAEINVAL);
    }
    let mut entries = Vec::with_capacity(count.min(FD_SETSIZE));
    for i in 0..count.min(FD_SETSIZE) {
        // WSAPOLLFD on x64: fd (8), events (2), revents (2), pad (4).
        let va = arr_va.wrapping_add(u64::try_from(i).unwrap_or(0).wrapping_mul(16));
        entries.push(PollEntry {
            va,
            fd: read_u64(engine, va)?,
            events: read_u16(engine, va.wrapping_add(8))?,
        });
    }

    let timeout = u64::try_from(timeout_ms).ok().map(Duration::from_millis);
    let look = Look::begin(ctx)?;
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let winsock = state.ws2();
    let revents: Vec<u16> = entries
        .iter()
        .map(|entry| probe_events(winsock, entry.fd, entry.events))
        .collect();
    if revents.iter().all(|bits| *bits == 0) {
        let sockets = entries.iter().map(|entry| entry.fd).collect();
        if let Some(park) = look.park(state, sockets, timeout) {
            return Err(park);
        }
    }

    let mut ready_count = 0_u64;
    for (entry, bits) in entries.iter().zip(revents.iter()) {
        write_u16(engine, entry.va.wrapping_add(10), *bits)?;
        if *bits != 0 {
            ready_count = ready_count.saturating_add(1);
        }
    }
    finish(engine, ready_count)
}

/// Which character encoding a `…A`/`…W` export pair uses for its strings.
#[derive(Debug, Clone, Copy)]
enum NameEncoding {
    /// The ANSI code page (`…A` exports).
    Ansi,
    /// UTF-16LE (`…W` exports).
    Wide,
}

impl NameEncoding {
    /// Read a NUL-terminated guest string of this encoding, capped at `max`
    /// units. A NULL pointer reads as the empty string — `getaddrinfo` treats
    /// that as "wildcard", and the other callers reject it explicitly.
    fn read(self, engine: &mut dyn wie_cpu::CpuEngine, va: u64, max: usize) -> Result<String> {
        if va == 0 {
            return Ok(String::new());
        }
        match self {
            Self::Ansi => read_ansi_string_from_cpu(engine, va, max),
            Self::Wide => read_wide_string_from_cpu(engine, va, max),
        }
    }

    /// Encode `text` plus a NUL terminator in this encoding's wire form.
    fn encode(self, text: &str) -> Vec<u8> {
        match self {
            Self::Ansi => {
                let mut bytes = crate::guest_string::encode_cp1252(text);
                bytes.push(0);
                bytes
            }
            Self::Wide => {
                let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
                crate::guest_string::utf16_units_to_le(&units)
            }
        }
    }
}

/// `sizeof(struct addrinfo)` on Win64 — `ai_addrlen` is a `size_t`, so the
/// layout is 48 bytes for both the A and W forms.
const ADDRINFO_SIZE: u64 = 48;

/// Resolve `node` at `port` into the address list `getaddrinfo` reports.
///
/// `family` filters the result: `AF_UNSPEC` keeps both families (dual stack),
/// `AF_INET`/`AF_INET6` keep one. An empty `node` resolves to that family's
/// wildcard address — what a server binding every interface asks for. `None`
/// means nothing usable came back, which the caller reports as
/// `WSAHOST_NOT_FOUND` rather than as an empty chain.
fn resolve_node(node: &str, port: u16, family: u16) -> Option<Vec<SocketAddr>> {
    let wanted = |addr: &SocketAddr| match family {
        AF_INET => addr.is_ipv4(),
        AF_INET6 => addr.is_ipv6(),
        _ => true,
    };
    if node.is_empty() {
        let mut wildcards = Vec::new();
        if family != AF_INET6 {
            wildcards.push(SocketAddr::V4(SocketAddrV4::new(
                Ipv4Addr::UNSPECIFIED,
                port,
            )));
        }
        if family != AF_INET {
            wildcards.push(SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::UNSPECIFIED,
                port,
                0,
                0,
            )));
        }
        return Some(wildcards);
    }
    // `ToSocketAddrs` covers IP literals of both families and hostname
    // resolution through the host resolver; duplicates are dropped so a
    // dual-stack host does not report `::1` three times.
    let resolved = (node, port).to_socket_addrs().ok()?;
    let mut addrs: Vec<SocketAddr> = Vec::new();
    for addr in resolved {
        if wanted(&addr) && !addrs.contains(&addr) {
            addrs.push(addr);
        }
    }
    if addrs.is_empty() { None } else { Some(addrs) }
}

/// Write the `addrinfo` chain for `addrs` into one guest-heap block and store
/// its address at `result_va`.
///
/// Layout: `N` × 48-byte `addrinfo`, then `N` sockaddrs, then the
/// NUL-terminated canonical name. One allocation, so `freeaddrinfo` frees
/// exactly one chunk. `ai_canonname` is set on the first result only, which is
/// what Windows does.
fn write_addrinfo_chain(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    addrs: &[SocketAddr],
    socktype: i32,
    protocol: i32,
    canon: &str,
    result_va: u64,
) -> Result<std::result::Result<(), u32>> {
    let entries = u64::try_from(addrs.len()).unwrap_or(0);
    let sockaddr_bytes: u64 = addrs
        .iter()
        .map(|addr| match addr {
            SocketAddr::V4(_) => SOCKADDR_IN_SIZE,
            SocketAddr::V6(_) => SOCKADDR_IN6_SIZE,
        })
        .sum();
    let name_len = u64::try_from(canon.len().saturating_add(1)).unwrap_or(0);
    let total = ADDRINFO_SIZE
        .saturating_mul(entries)
        .saturating_add(sockaddr_bytes)
        .saturating_add(name_len);
    let base = state
        .heap_state
        .heap
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .alloc_coherent(engine, total);
    if base == 0 {
        return Ok(Err(WSA_NOT_ENOUGH_MEMORY));
    }
    let mut sockaddr_va = base.wrapping_add(ADDRINFO_SIZE.saturating_mul(entries));
    let canon_va = sockaddr_va.wrapping_add(sockaddr_bytes);
    for (index, addr) in addrs.iter().enumerate() {
        let index = u64::try_from(index).unwrap_or(0);
        let entry = base.wrapping_add(ADDRINFO_SIZE.saturating_mul(index));
        let guest_addr = GuestSockAddr::from_socket_addr(*addr);
        write_u32(engine, entry, 0)?; // ai_flags
        write_u32(
            engine,
            entry.wrapping_add(4),
            u32::from(match addr {
                SocketAddr::V4(_) => AF_INET,
                SocketAddr::V6(_) => AF_INET6,
            }),
        )?; // ai_family
        write_u32(
            engine,
            entry.wrapping_add(8),
            u32::try_from(socktype).unwrap_or(0),
        )?; // ai_socktype
        write_u32(
            engine,
            entry.wrapping_add(12),
            u32::try_from(protocol).unwrap_or(0),
        )?; // ai_protocol
        write_u64(engine, entry.wrapping_add(16), guest_addr.length())?; // ai_addrlen
        let next = if index == 0 { canon_va } else { 0 };
        write_u64(engine, entry.wrapping_add(24), next)?; // ai_canonname
        write_u64(engine, entry.wrapping_add(32), sockaddr_va)?; // ai_addr
        let next_entry = if index.saturating_add(1) < entries {
            entry.wrapping_add(ADDRINFO_SIZE)
        } else {
            0
        };
        write_u64(engine, entry.wrapping_add(40), next_entry)?; // ai_next
        if let Err(code) = write_guest_sockaddr(engine, sockaddr_va, 0, guest_addr)? {
            return Ok(Err(code));
        }
        sockaddr_va = sockaddr_va.wrapping_add(guest_addr.length());
    }
    let mut name_bytes = Vec::with_capacity(canon.len().saturating_add(1));
    name_bytes.extend_from_slice(canon.as_bytes());
    name_bytes.push(0);
    engine.mem_write(canon_va, &name_bytes)?;
    write_u64(engine, result_va, base)?;
    Ok(Ok(()))
}

/// The port of a service such as `http`, from the host's table.
fn service_port(name: &str, socktype: i32) -> Option<u16> {
    let protocol = if socktype == SOCK_DGRAM { "udp" } else { "tcp" };
    let table = std::fs::read_to_string("/etc/services").ok()?;
    table.lines().find_map(|line| {
        let line = line.split('#').next()?;
        let mut fields = line.split_whitespace();
        let official = fields.next()?;
        let (port, over) = fields.next()?.split_once('/')?;
        let known = official.eq_ignore_ascii_case(name)
            || fields.any(|alias| alias.eq_ignore_ascii_case(name));
        (known && over == protocol).then(|| port.parse().ok())?
    })
}

/// Shared body of `getaddrinfo` / `GetAddrInfoW`.
///
/// Hints are honoured for `ai_family`, `ai_socktype` and `ai_protocol`;
/// `ai_flags` is ignored (no `AI_CANONNAME` re-resolution, no `AI_PASSIVE`
/// difference — an empty node already yields the wildcard address).
fn getaddrinfo_common(
    ctx: &mut HandlerContext<'_>,
    node_va: u64,
    service_va: u64,
    hints_va: u64,
    result_va: u64,
    encoding: NameEncoding,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    // Clear *result up front — callers rely on it on failure.
    if result_va == 0 {
        return finish(engine, u64::from(WSAEFAULT));
    }
    write_u64(engine, result_va, 0)?;

    let node = encoding.read(engine, node_va, 1024)?;
    let service = encoding.read(engine, service_va, 1024)?;

    // addrinfo layout: ai_flags +0, ai_family +4, ai_socktype +8,
    // ai_protocol +12. ai_flags and ai_canonname pointers are not consulted.
    let (hint_family, hint_socktype, hint_protocol) = if hints_va != 0 {
        (
            read_i32(engine, hints_va.wrapping_add(4))?,
            read_i32(engine, hints_va.wrapping_add(8))?,
            read_i32(engine, hints_va.wrapping_add(12))?,
        )
    } else {
        (0, 0, 0)
    };
    let family = match u16::try_from(hint_family).unwrap_or(AF_UNSPEC) {
        AF_INET => AF_INET,
        AF_INET6 => AF_INET6,
        AF_UNSPEC => AF_UNSPEC,
        _ => return finish(engine, u64::from(WSAEAFNOSUPPORT)),
    };
    let port = if service.is_empty() {
        0_u16
    } else {
        match service.parse::<u16>() {
            Ok(port) => port,
            Err(_) => match service_port(&service, hint_socktype) {
                Some(port) => port,
                None => return finish(engine, u64::from(WSATYPE_NOT_FOUND)),
            },
        }
    };
    let socktype = if hint_socktype == 0 {
        SOCK_STREAM
    } else {
        hint_socktype
    };
    let protocol = if hint_protocol == 0 {
        if socktype == SOCK_DGRAM {
            IPPROTO_UDP
        } else {
            IPPROTO_TCP
        }
    } else {
        hint_protocol
    };
    // The resolver can ask the network, so no other thread waits for it.
    ctx.unlocked(
        move |_| (resolve_node(&node, port, family), node),
        move |ctx, (addrs, node)| {
            let engine = &mut *ctx.engine;
            let state = &mut *ctx.state;
            let Some(addrs) = addrs else {
                // Rust's standard library asks `WSAGetLastError` instead.
                ctx.state.set_last_error(WSAHOST_NOT_FOUND);
                return finish(engine, u64::from(WSAHOST_NOT_FOUND));
            };
            let canon = if node.is_empty() {
                "localhost".to_owned()
            } else {
                node
            };
            match write_addrinfo_chain(
                engine, state, &addrs, socktype, protocol, &canon, result_va,
            )? {
                Ok(()) => finish(engine, 0),
                Err(code) => finish(engine, u64::from(code)),
            }
        },
    )
}

/// `int getaddrinfo(const char *node, const char *service,
///                  const struct addrinfo *hints, struct addrinfo **result)`
///
/// Dual-stack: `AF_UNSPEC` yields both families, `AF_INET`/`AF_INET6` one. The
/// chain is a single guest-heap block so `freeaddrinfo` frees one chunk.
fn handle_getaddrinfo(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let node_va = ctx.engine.read_rcx()?;
    let service_va = ctx.engine.read_rdx()?;
    let hints_va = ctx.engine.read_r8()?;
    let result_va = ctx.engine.read_r9()?;
    getaddrinfo_common(
        ctx,
        node_va,
        service_va,
        hints_va,
        result_va,
        NameEncoding::Ansi,
    )
}

/// `void freeaddrinfo(struct addrinfo *ai)` — frees the single guest-heap
/// block `getaddrinfo` allocated.
fn handle_freeaddrinfo(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let ai = engine.read_rcx()?;
    if ai != 0 {
        let _ = state
            .heap_state
            .heap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .free_coherent(engine, ai);
    }
    finish(engine, 0)
}

/// `struct hostent *gethostbyaddr(const char *addr, int len, int type)`
fn handle_gethostbyaddr(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.set_last_error(WSAHOST_NOT_FOUND);
    ctx.finish(0)
}

/// `struct servent *getservbyname(const char *name, const char *proto)`
fn handle_getservbyname(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const WSANO_DATA: u32 = 11004;
    ctx.state.set_last_error(WSANO_DATA);
    ctx.finish(0)
}

/// `struct servent *getservbyport(int port, const char *proto)`
fn handle_getservbyport(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const WSANO_DATA: u32 = 11004;
    ctx.state.set_last_error(WSANO_DATA);
    ctx.finish(0)
}

/// `struct hostent *gethostbyname(const char *name)`
///
/// Minimal: "localhost" resolves to 127.0.0.1; an IP literal resolves to
/// itself; anything else fails with `WSAHOST_NOT_FOUND`. The `hostent` (one
/// guest-heap block) mirrors the Windows layout: h_name, a single NULL
/// alias, `AF_INET`/length 4, and a NULL-terminated `h_addr_list` of one
/// address.
fn handle_gethostbyname(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let name_va = engine.read_rcx()?;
    let name = if name_va == 0 {
        String::new()
    } else {
        read_ansi_string_from_cpu(engine, name_va, 1024)?
    };
    let ip = if name.eq_ignore_ascii_case("localhost") {
        Ipv4Addr::new(127, 0, 0, 1)
    } else {
        match name.parse::<Ipv4Addr>() {
            Ok(ip) => ip,
            Err(_) => return finish_wsa_error(engine, state, WSAHOST_NOT_FOUND),
        }
    };
    // Layout: hostent(32) | aliases(8) | addr_list(16) | addr(4) | name.
    let name_len = u64::try_from(name.len().saturating_add(1)).unwrap_or(0);
    let total = 32_u64
        .saturating_add(8)
        .saturating_add(16)
        .saturating_add(4)
        .saturating_add(name_len);
    let base = state
        .heap_state
        .heap
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .alloc_coherent(engine, total);
    if base == 0 {
        return finish_wsa_error(engine, state, WSA_NOT_ENOUGH_MEMORY);
    }
    let aliases_va = base.wrapping_add(32);
    let addr_list_va = base.wrapping_add(40);
    let addr_va = base.wrapping_add(56);
    let host_name_va = base.wrapping_add(60);
    write_u64(engine, base, host_name_va)?; // h_name
    write_u64(engine, base.wrapping_add(8), aliases_va)?; // h_aliases
    write_u16(engine, base.wrapping_add(16), AF_INET)?; // h_addrtype
    write_u16(engine, base.wrapping_add(18), 4)?; // h_length
    write_u64(engine, base.wrapping_add(24), addr_list_va)?; // h_addr_list
    write_u64(engine, aliases_va, 0)?; // one NULL alias
    write_u64(engine, addr_list_va, addr_va)?;
    write_u64(engine, addr_list_va.wrapping_add(8), 0)?;
    engine.mem_write(addr_va, &ip.octets())?;
    let mut name_bytes = Vec::with_capacity(name.len().saturating_add(1));
    name_bytes.extend_from_slice(name.as_bytes());
    name_bytes.push(0);
    engine.mem_write(host_name_va, &name_bytes)?;
    finish(engine, base)
}

/// `unsigned long inet_addr(const char *cp)` — dotted quad → `in_addr` value.
///
/// The returned u32, stored into `in_addr::S_addr`, must reproduce the quad
/// bytes in guest memory — on the little-endian guest that is
/// `a | b<<8 | c<<16 | d<<24`. Malformed input returns `INADDR_NONE`
/// (0xFFFFFFFF), the documented failure value.
fn handle_inet_addr(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let cp_va = engine.read_rcx()?;
    let quad_text = read_ansi_string_from_cpu(engine, cp_va, 64)?;
    let mut parts = quad_text.split('.');
    let first_octet = parts.next().and_then(|s| s.parse::<u32>().ok());
    let second_octet = parts.next().and_then(|s| s.parse::<u32>().ok());
    let third_octet = parts.next().and_then(|s| s.parse::<u32>().ok());
    let fourth_octet = parts.next().and_then(|s| s.parse::<u32>().ok());
    let trailing = parts.next();
    let (Some(first_octet), Some(second_octet), Some(third_octet), Some(fourth_octet), None) = (
        first_octet,
        second_octet,
        third_octet,
        fourth_octet,
        trailing,
    ) else {
        return finish(engine, u64::MAX);
    };
    if first_octet > 255 || second_octet > 255 || third_octet > 255 || fourth_octet > 255 {
        return finish(engine, u64::MAX);
    }
    let value = first_octet | (second_octet << 8) | (third_octet << 16) | (fourth_octet << 24);
    finish(engine, u64::from(value))
}

/// `char *inet_ntoa(struct in_addr in)` — address (passed by value in RCX)
/// → dotted quad in a static guest buffer, reused on the next call like the
/// real per-thread buffer.
fn handle_inet_ntoa(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    // The 4-byte struct travels in the low 32 bits of RCX; on the LE guest
    // its byte order equals the address octets in order.
    let in_addr_raw = low_u32(engine.read_rcx()?, "inet_ntoa in")?;
    let text = Ipv4Addr::from(in_addr_raw.to_le_bytes()).to_string();
    let mut buffer = {
        let winsock = state.ws2();
        winsock.ntoa_buf
    };
    if buffer == 0 {
        buffer = state
            .heap_state
            .heap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .alloc_coherent(engine, 16);
        let winsock = state.ws2();
        winsock.ntoa_buf = buffer;
    }
    if buffer == 0 {
        return finish(engine, 0); // NULL — no heap for the static buffer
    }
    let mut bytes = Vec::with_capacity(text.len().saturating_add(1));
    bytes.extend_from_slice(text.as_bytes());
    bytes.push(0);
    engine.mem_write(buffer, &bytes)?;
    finish(engine, buffer)
}

/// `u_short htons(u_short hostshort)` — host → network byte order.
fn handle_htons(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let host_short = low_u32(engine.read_rcx()?, "htons hostshort")?;
    let swapped = u16::try_from(host_short & 0xffff).unwrap_or(0).swap_bytes();
    finish(engine, u64::from(swapped))
}

/// `u_short ntohs(u_short netshort)` — network → host byte order. The same
/// byte swap on the little-endian guest.
fn handle_ntohs(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_htons(ctx)
}

/// `u_long htonl(u_long hostlong)` / `ntohl`.
fn handle_htonl(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let host_long = low_u32(engine.read_rcx()?, "htonl hostlong")?;
    finish(engine, u64::from(host_long.swap_bytes()))
}

/// `int WSAHtonl(SOCKET s, u_long hostlong, u_long *lpnetlong)` / `WSANtohl`.
fn handle_wsa_htonl(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let value = low_u32(ctx.engine.read_rdx()?, "WSAHtonl hostlong")?;
    wsa_swapped(ctx, &value.to_be_bytes())
}

/// `int WSAHtons(SOCKET s, u_short hostshort, u_short *lpnetshort)` / `WSANtohs`.
fn handle_wsa_htons(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let value = low_u32(ctx.engine.read_rdx()? & 0xffff, "WSAHtons hostshort")?;
    let value = u16::try_from(value).unwrap_or(0);
    wsa_swapped(ctx, &value.to_be_bytes())
}

fn wsa_swapped(ctx: &mut HandlerContext<'_>, swapped: &[u8]) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let socket = engine.read_rcx()?;
    let out = engine.read_r8()?;
    if !ctx.state.ws2().sockets.contains_key(&socket) {
        return finish_wsa_error(engine, ctx.state, WSAENOTSOCK);
    }
    if out == 0 {
        return finish_wsa_error(engine, ctx.state, WSAEFAULT);
    }
    engine.mem_write(out, swapped)?;
    finish(engine, 0)
}

/// `INT inet_pton(INT Family, PCSTR pszAddrString, PVOID pAddrBuf)`.
fn handle_inet_pton(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let family = low_u32(engine.read_rcx()?, "inet_pton family")?;
    let str_va = engine.read_rdx()?;
    let out_va = engine.read_r8()?;
    if str_va == 0 || out_va == 0 {
        ctx.state.set_last_error(WSAEFAULT);
        return finish(engine, SOCKET_ERROR);
    }
    let text = read_ansi_string_from_cpu(engine, str_va, 128)?;
    match u16::try_from(family).unwrap_or(AF_UNSPEC) {
        AF_INET => {
            if let Ok(v4) = text.parse::<Ipv4Addr>() {
                engine.mem_write(out_va, &v4.octets())?;
                finish(engine, 1)
            } else {
                finish(engine, 0)
            }
        }
        AF_INET6 => {
            if let Ok(v6) = text.parse::<std::net::Ipv6Addr>() {
                engine.mem_write(out_va, &v6.octets())?;
                finish(engine, 1)
            } else {
                finish(engine, 0)
            }
        }
        _ => {
            ctx.state.set_last_error(WSAEAFNOSUPPORT);
            finish(engine, SOCKET_ERROR)
        }
    }
}

/// `INT InetPtonW(INT Family, PCWSTR pszAddrString, PVOID pAddrBuf)`.
fn handle_inet_pton_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let family = low_u32(engine.read_rcx()?, "InetPtonW family")?;
    let str_va = engine.read_rdx()?;
    let out_va = engine.read_r8()?;
    if str_va == 0 || out_va == 0 {
        ctx.state.set_last_error(WSAEFAULT);
        return finish(engine, SOCKET_ERROR);
    }
    let text = crate::kernel32::read_wide_string_from_cpu(engine, str_va, 128)?;
    match u16::try_from(family).unwrap_or(AF_UNSPEC) {
        AF_INET => {
            if let Ok(v4) = text.parse::<Ipv4Addr>() {
                engine.mem_write(out_va, &v4.octets())?;
                finish(engine, 1)
            } else {
                finish(engine, 0)
            }
        }
        AF_INET6 => {
            if let Ok(v6) = text.parse::<std::net::Ipv6Addr>() {
                engine.mem_write(out_va, &v6.octets())?;
                finish(engine, 1)
            } else {
                finish(engine, 0)
            }
        }
        _ => {
            ctx.state.set_last_error(WSAEAFNOSUPPORT);
            finish(engine, SOCKET_ERROR)
        }
    }
}

/// `PCSTR inet_ntop(INT Family, const VOID *pAddr, PSTR pStringBuf, size_t StringBufSize)`.
fn handle_inet_ntop(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let family = low_u32(engine.read_rcx()?, "inet_ntop family")?;
    let addr_va = engine.read_rdx()?;
    let buf_va = engine.read_r8()?;
    let buf_len = usize::try_from(engine.read_r9()?).unwrap_or(0);
    if addr_va == 0 || buf_va == 0 {
        ctx.state.set_last_error(WSAEFAULT);
        return finish(engine, 0);
    }
    let formatted = match u16::try_from(family).unwrap_or(AF_UNSPEC) {
        AF_INET => {
            let mut b = [0u8; 4];
            engine.mem_read(addr_va, &mut b)?;
            Ipv4Addr::from(b).to_string()
        }
        AF_INET6 => {
            let mut b = [0u8; 16];
            engine.mem_read(addr_va, &mut b)?;
            std::net::Ipv6Addr::from(b).to_string()
        }
        _ => {
            ctx.state.set_last_error(WSAEAFNOSUPPORT);
            return finish(engine, 0);
        }
    };
    if buf_len <= formatted.len() {
        ctx.state.set_last_error(WSAEINVAL);
        return finish(engine, 0);
    }
    let mut bytes = formatted.into_bytes();
    bytes.push(0);
    engine.mem_write(buf_va, &bytes)?;
    finish(engine, buf_va)
}

/// `PCWSTR InetNtopW(INT Family, const VOID *pAddr, PWSTR pStringBuf, size_t StringBufSize)`.
fn handle_inet_ntop_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let family = low_u32(engine.read_rcx()?, "InetNtopW family")?;
    let addr_va = engine.read_rdx()?;
    let buf_va = engine.read_r8()?;
    let buf_len = usize::try_from(engine.read_r9()?).unwrap_or(0);
    if addr_va == 0 || buf_va == 0 {
        ctx.state.set_last_error(WSAEFAULT);
        return finish(engine, 0);
    }
    let formatted = match u16::try_from(family).unwrap_or(AF_UNSPEC) {
        AF_INET => {
            let mut b = [0u8; 4];
            engine.mem_read(addr_va, &mut b)?;
            Ipv4Addr::from(b).to_string()
        }
        AF_INET6 => {
            let mut b = [0u8; 16];
            engine.mem_read(addr_va, &mut b)?;
            std::net::Ipv6Addr::from(b).to_string()
        }
        _ => {
            ctx.state.set_last_error(WSAEAFNOSUPPORT);
            return finish(engine, 0);
        }
    };
    let units: Vec<u16> = formatted.encode_utf16().collect();
    if buf_len <= units.len() {
        ctx.state.set_last_error(WSAEINVAL);
        return finish(engine, 0);
    }
    let mut bytes = Vec::with_capacity((units.len() + 1) * 2);
    for u in units {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    bytes.extend_from_slice(&0u16.to_le_bytes());
    engine.mem_write(buf_va, &bytes)?;
    finish(engine, buf_va)
}

/// `INT GetAddrInfoW(PCWSTR pNodeName, PCWSTR pServiceName, const ADDRINFOW *pHints, PADDRINFOW *ppResult)`.
///
/// The wide form of [`handle_getaddrinfo`] — same dual-stack resolution,
/// `ADDRINFOW` has the identical Win64 layout.
fn handle_getaddrinfow(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let node_va = ctx.engine.read_rcx()?;
    let service_va = ctx.engine.read_rdx()?;
    let hints_va = ctx.engine.read_r8()?;
    let result_va = ctx.engine.read_r9()?;
    getaddrinfo_common(
        ctx,
        node_va,
        service_va,
        hints_va,
        result_va,
        NameEncoding::Wide,
    )
}

/// Shared body of `getnameinfo` / `GetNameInfoW`.
///
/// Numeric host and service only: this lane has no reverse-DNS resolver, so a
/// caller that insists on a name (`NI_NAMEREQD`) gets `WSAHOST_NOT_FOUND`
/// rather than a numeric string dressed up as a name.
fn getnameinfo_common(
    ctx: &mut HandlerContext<'_>,
    encoding: NameEncoding,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let sockaddr_va = engine.read_rcx()?;
    let sockaddr_len = engine.read_rdx()?;
    let host_va = engine.read_r8()?;
    let host_capacity =
        usize::try_from(low_u32(engine.read_r9()?, "getnameinfo host len")?).unwrap_or(0);
    let service_va = arg(engine, 4)?;
    let service_capacity =
        usize::try_from(low_u32(arg(engine, 5)?, "getnameinfo service len")?).unwrap_or(0);
    let flags = low_u32(arg(engine, 6)?, "getnameinfo flags")?;
    let Some(addr) = read_guest_sockaddr(engine, sockaddr_va, sockaddr_len)? else {
        return finish(engine, u64::from(WSAEAFNOSUPPORT));
    };
    if (flags & NI_NAMEREQD) != 0 && (flags & NI_NUMERICHOST) == 0 {
        return finish(engine, u64::from(EAI_NONAME));
    }
    // `NI_NOFQDN`, `NI_NUMERICSERV` and `NI_DGRAM` describe a name this lane
    // never produces, so they need no handling: the answer is numeric either
    // way, and a numeric service is what a numeric host pairs with.
    if host_va != 0 && host_capacity != 0 {
        let bytes = encoding.encode(&addr.ip().to_string());
        if bytes.len() > host_capacity {
            return finish_wsa_error(engine, state, WSAEFAULT);
        }
        engine.mem_write(host_va, &bytes)?;
    }
    if service_va != 0 && service_capacity != 0 {
        let bytes = encoding.encode(&addr.port().to_string());
        if bytes.len() > service_capacity {
            return finish_wsa_error(engine, state, WSAEFAULT);
        }
        engine.mem_write(service_va, &bytes)?;
    }
    finish(engine, 0)
}

/// `int getnameinfo(const struct sockaddr *pSockaddr, socklen_t SockaddrLength,
///                  PCHAR pNodeBuffer, DWORD NodeBufferSize,
///                  PCHAR pServiceBuffer, DWORD ServiceBufferSize, INT Flags)`
fn handle_getnameinfo(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    getnameinfo_common(ctx, NameEncoding::Ansi)
}

/// `int GetNameInfoW(...)` — the wide form of [`handle_getnameinfo`]. Buffer
/// sizes are in `WCHAR`s rather than bytes.
fn handle_getnameinfo_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    getnameinfo_common(ctx, NameEncoding::Wide)
}

/// `int WSAIoctl(...)` — handles `FIONBIO` and `SIO_ADDRESS_LIST_SORT`; rejects unknown extension ioctls cleanly.
fn handle_wsa_ioctl(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let sock = ctx.engine.read_rcx()?;
    let code = low_u32(ctx.engine.read_rdx()?, "WSAIoctl code")?;
    let in_buf = ctx.engine.read_r8()?;
    let out_bytes_ptr = arg(&mut *ctx.engine, 6)?;
    if code == FIONBIO_32 || code == FIONBIO_64 {
        if in_buf == 0 {
            ctx.state.set_last_error(WSAEFAULT);
            return finish(&mut *ctx.engine, SOCKET_ERROR);
        }
        let mode = read_u32(&mut *ctx.engine, in_buf)?;
        if let Some(s) = ctx.state.ws2().sockets.get_mut(&sock) {
            let applied = match s {
                HostSocket::TcpStream(stream) => Some(stream.set_nonblocking(mode != 0)),
                HostSocket::TcpListener(listener) => Some(listener.set_nonblocking(mode != 0)),
                HostSocket::Udp(datagram) => Some(datagram.set_nonblocking(mode != 0)),
                // Nothing to switch until `bind`/`connect` materialises it.
                HostSocket::Unbound { .. } => None,
            };
            if let Some(Err(e)) = applied {
                ctx.state.set_last_error(wsa_error_from_io(&e));
                return finish(&mut *ctx.engine, SOCKET_ERROR);
            }
            // The guest-visible mode lives in the socket table, so `connect`
            // honours it whatever the host object's shape is.
            let enable = mode != 0;
            ctx.state.ws2().set_nonblocking(sock, enable);
            if out_bytes_ptr != 0 {
                write_u32(&mut *ctx.engine, out_bytes_ptr, 0)?;
            }
            return finish(&mut *ctx.engine, 0);
        }
        ctx.state.set_last_error(WSAENOTSOCK);
        return finish(&mut *ctx.engine, SOCKET_ERROR);
    }
    if code == FIONREAD {
        let out_buf = arg(&mut *ctx.engine, 4)?;
        let answer = if out_buf == 0 {
            Err(WSAEFAULT)
        } else {
            available_bytes(ctx.state.ws2(), sock)
        };
        return match answer {
            Ok(count) => {
                write_u32(&mut *ctx.engine, out_buf, count)?;
                if out_bytes_ptr != 0 {
                    write_u32(&mut *ctx.engine, out_bytes_ptr, 4)?;
                }
                finish(&mut *ctx.engine, 0)
            }
            Err(error) => finish_wsa_error(&mut *ctx.engine, ctx.state, error),
        };
    }
    if code == SIO_BASE_HANDLE {
        // No layered providers here: every socket is its own base.
        let out_buf = arg(&mut *ctx.engine, 4)?;
        if out_buf == 0 {
            return finish_wsa_error(&mut *ctx.engine, ctx.state, WSAEFAULT);
        }
        if !ctx.state.ws2().sockets.contains_key(&sock) {
            return finish_wsa_error(&mut *ctx.engine, ctx.state, WSAENOTSOCK);
        }
        write_u64(&mut *ctx.engine, out_buf, sock)?;
        if out_bytes_ptr != 0 {
            write_u32(&mut *ctx.engine, out_bytes_ptr, 8)?;
        }
        return finish(&mut *ctx.engine, 0);
    }
    if code == SIO_ADDRESS_LIST_SORT {
        return address_list_sort(ctx, in_buf, out_bytes_ptr);
    }
    if code == SIO_GET_EXTENSION_FUNCTION_POINTER {
        let out_buf = arg(&mut *ctx.engine, 4)?;
        if in_buf == 0 || out_buf == 0 {
            return finish_wsa_error(&mut *ctx.engine, ctx.state, WSAEFAULT);
        }
        if let Some(address) = overlapped::extension_function(ctx, in_buf)? {
            write_u64(&mut *ctx.engine, out_buf, address)?;
            if out_bytes_ptr != 0 {
                write_u32(&mut *ctx.engine, out_bytes_ptr, 8)?;
            }
            return finish(&mut *ctx.engine, 0);
        }
    }
    ctx.state.set_last_error(WSAEOPNOTSUPP);
    finish(&mut *ctx.engine, SOCKET_ERROR)
}

/// `SIO_GET_EXTENSION_FUNCTION_POINTER` (`mswsock.h`, `_WSAIORW(IOC_WS2, 6)`).
const SIO_GET_EXTENSION_FUNCTION_POINTER: u32 = 0xC800_0006;

/// `SIO_BASE_HANDLE` (`mswsock.h`, `_WSAIOR(IOC_WS2, 34)`).
const SIO_BASE_HANDLE: u32 = 0x4800_0022;

/// `SIO_ADDRESS_LIST_SORT` (`ws2ipdef.h`, `_WSAIORW(IOC_WS2, 25)`).
const SIO_ADDRESS_LIST_SORT: u32 = 0xC800_0019;
/// `SOCKET_ADDRESS_LIST` header: `INT iAddressCount`, padded to the 8-byte
/// alignment of the `SOCKET_ADDRESS` array that follows.
const SOCKET_ADDRESS_LIST_HEADER: u64 = 8;
/// `SOCKET_ADDRESS` (x64): `LPSOCKADDR` + `INT` + padding.
const SOCKET_ADDRESS_SIZE: u64 = 16;

/// Answers `SIO_ADDRESS_LIST_SORT` by keeping the caller's order: WIE has no
/// routing table to rank destinations by (RFC 6724), and the given order is
/// the resolver's, which is a valid answer. Chromium's DNS sorter fails every
/// lookup's sort without it.
fn address_list_sort(
    ctx: &mut HandlerContext<'_>,
    in_buf: u64,
    out_bytes_ptr: u64,
) -> Result<WinApiHandlerResult> {
    let in_len = ctx.engine.read_r9()? & u64::from(u32::MAX);
    let out_buf = arg(&mut *ctx.engine, 4)?;
    let out_len = arg(&mut *ctx.engine, 5)? & u64::from(u32::MAX);
    if in_buf == 0 || out_buf == 0 || in_len < SOCKET_ADDRESS_LIST_HEADER {
        ctx.state.set_last_error(WSAEFAULT);
        return finish(&mut *ctx.engine, SOCKET_ERROR);
    }
    let count = u64::from(read_u32(&mut *ctx.engine, in_buf)?);
    let needed = count
        .checked_mul(SOCKET_ADDRESS_SIZE)
        .and_then(|bytes| bytes.checked_add(SOCKET_ADDRESS_LIST_HEADER))
        .context("SOCKET_ADDRESS_LIST size overflow")?;
    if in_len < needed || out_len < needed {
        ctx.state.set_last_error(WSAEFAULT);
        return finish(&mut *ctx.engine, SOCKET_ERROR);
    }
    if out_buf != in_buf {
        let mut list = vec![0_u8; usize::try_from(needed)?];
        ctx.engine.mem_read(in_buf, &mut list)?;
        ctx.engine.mem_write(out_buf, &list)?;
    }
    if out_bytes_ptr != 0 {
        write_u32(&mut *ctx.engine, out_bytes_ptr, u32::try_from(needed)?)?;
    }
    finish(&mut *ctx.engine, 0)
}

/// `int WSASend(SOCKET s, LPWSABUF lpBuffers, DWORD dwBufferCount, LPDWORD lpNumberOfBytesSent, ...)`
///
/// Gathers the `WSABUF` array into one byte run and writes it through the
/// socket. `lpOverlapped` and `lpCompletionRoutine` (arguments 6 and 7) are
/// ignored: every handler in this lane completes synchronously, so an
/// overlapped caller sees the documented synchronous completion.
fn handle_wsa_send(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let socket = ctx.engine.read_rcx()?;
    let bufs_va = ctx.engine.read_rdx()?;
    let count = usize::try_from(low_u32(ctx.engine.read_r8()?, "WSASend count")?).unwrap_or(0);
    let sent_out = ctx.engine.read_r9()?;
    let overlapped_va = arg(&mut *ctx.engine, 5)?;
    let gathered = read_wsabufs(&mut *ctx.engine, bufs_va, count)?;
    send_gathered(ctx, socket, &gathered, None, sent_out, overlapped_va)
}

/// `int WSASendTo(SOCKET s, LPWSABUF lpBuffers, DWORD dwBufferCount,
///                LPDWORD lpNumberOfBytesSent, DWORD dwFlags,
///                const struct sockaddr *lpTo, int iToLen,
///                LPWSAOVERLAPPED lpOverlapped, LPWSAOVERLAPPED_COMPLETION_ROUTINE)`
///
/// The scatter/gather form of `sendto`. On a stream socket the address is
/// ignored, exactly as Winsock documents.
fn handle_wsa_send_to(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let socket = ctx.engine.read_rcx()?;
    let bufs_va = ctx.engine.read_rdx()?;
    let count = usize::try_from(low_u32(ctx.engine.read_r8()?, "WSASendTo count")?).unwrap_or(0);
    let sent_out = ctx.engine.read_r9()?;
    // Argument 5 is dwFlags; the destination starts at argument 6.
    let _flags = arg(&mut *ctx.engine, 4)?;
    let to_va = arg(&mut *ctx.engine, 5)?;
    let tolen = arg(&mut *ctx.engine, 6)?;
    let overlapped_va = arg(&mut *ctx.engine, 7)?;
    let Some(destination) = read_guest_sockaddr(&mut *ctx.engine, to_va, tolen)? else {
        return finish_wsa_error(&mut *ctx.engine, &mut *ctx.state, WSAEINVAL);
    };
    let target = Some(destination.to_socket_addr());
    let gathered = read_wsabufs(&mut *ctx.engine, bufs_va, count)?;
    send_gathered(ctx, socket, &gathered, target, sent_out, overlapped_va)
}

/// `int WSASendMsg(SOCKET, LPWSAMSG, DWORD dwFlags, LPDWORD, LPWSAOVERLAPPED, …)`.
///
/// `WSAMSG` on x64: `name` @0, `INT namelen` @8, `lpBuffers` @16, `DWORD
/// dwBufferCount` @24, `Control` @32. The control data asks for a source address
/// or a packet option, which the host socket picks itself.
fn handle_wsa_send_msg(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let socket = ctx.engine.read_rcx()?;
    let msg_va = ctx.engine.read_rdx()?;
    let sent_out = ctx.engine.read_r9()?;
    let overlapped_va = arg(&mut *ctx.engine, 4)?;
    let name_va = read_u64(&mut *ctx.engine, msg_va)?;
    let name_len = u64::from(read_u32(&mut *ctx.engine, msg_va.wrapping_add(8))?);
    let bufs_va = read_u64(&mut *ctx.engine, msg_va.wrapping_add(16))?;
    let count = usize::try_from(read_u32(&mut *ctx.engine, msg_va.wrapping_add(24))?)?;
    let target = read_guest_sockaddr(&mut *ctx.engine, name_va, name_len)?;
    if name_va != 0 && target.is_none() {
        return finish_wsa_error(&mut *ctx.engine, &mut *ctx.state, WSAEINVAL);
    }
    let target = target.map(|name| name.to_socket_addr());
    let gathered = read_wsabufs(&mut *ctx.engine, bufs_va, count)?;
    send_gathered(ctx, socket, &gathered, target, sent_out, overlapped_va)
}

/// The end of every `WSASend*`: sends `bytes`, to `target` or to the peer the
/// socket is connected to, and reports what was sent.
fn send_gathered(
    ctx: &mut HandlerContext<'_>,
    socket: u64,
    bytes: &[u8],
    target: Option<SocketAddr>,
    sent_out: u64,
    overlapped_va: u64,
) -> Result<WinApiHandlerResult> {
    let winsock = ctx.state.ws2();
    let stream = matches!(winsock.sockets.get(&socket), Some(HostSocket::TcpStream(_)));
    let sent = match target.filter(|_| !stream) {
        Some(target) => match ensure_datagram(winsock, socket) {
            Some(datagram) => datagram
                .send_to(bytes, target)
                .map_err(|e| wsa_error_from_io(&e)),
            None => match winsock.sockets.contains_key(&socket) {
                true => Err(WSAENOTCONN),
                false => Err(WSAENOTSOCK),
            },
        },
        None => match winsock.sockets.get_mut(&socket) {
            Some(HostSocket::TcpStream(stream)) => {
                stream.write(bytes).map_err(|e| wsa_error_from_io(&e))
            }
            Some(HostSocket::Udp(datagram)) => {
                datagram.send(bytes).map_err(|e| wsa_error_from_io(&e))
            }
            Some(HostSocket::Unbound { .. } | HostSocket::TcpListener(_)) => Err(WSAENOTCONN),
            None => Err(WSAENOTSOCK),
        },
    };
    let transferred = match sent {
        Ok(sent) => u32::try_from(sent).unwrap_or(0),
        Err(code) => return finish_wsa_error(&mut *ctx.engine, &mut *ctx.state, code),
    };
    if sent_out != 0 {
        write_u32(&mut *ctx.engine, sent_out, transferred)?;
    }
    ctx.state.ws2().record_transfer(socket, transferred);
    crate::kernel32::os_floor::finish_file_overlapped(
        &mut *ctx.engine,
        &mut *ctx.state,
        socket,
        overlapped_va,
        transferred,
    );
    finish(&mut *ctx.engine, 0)
}

/// Read one `WSABUF` array (`{ ULONG len; CHAR *buf; }`, 16 bytes on x64) into
/// a single contiguous byte run, for the `WSASend*` gather form.
fn read_wsabufs(
    engine: &mut dyn wie_cpu::CpuEngine,
    bufs_va: u64,
    count: usize,
) -> Result<Vec<u8>> {
    let mut gathered = Vec::new();
    if bufs_va == 0 {
        return Ok(gathered);
    }
    for i in 0..count.min(FD_SETSIZE) {
        let entry = bufs_va.wrapping_add(u64::try_from(i).unwrap_or(0).wrapping_mul(16));
        let len = usize::try_from(read_u32(engine, entry)?).unwrap_or(0);
        let ptr = read_u64(engine, entry.wrapping_add(8))?;
        if len == 0 {
            continue;
        }
        if len > MAX_IO_COPY || gathered.len().saturating_add(len) > MAX_IO_COPY {
            anyhow::bail!("WSASend* buffer count exceeds {MAX_IO_COPY} bytes");
        }
        let mut chunk = vec![0_u8; len];
        engine.mem_read(ptr, &mut chunk)?;
        gathered.extend_from_slice(&chunk);
    }
    Ok(gathered)
}

/// `int WSARecv(SOCKET s, LPWSABUF lpBuffers, DWORD dwBufferCount, LPDWORD lpNumberOfBytesRecvd, LPDWORD lpFlags, LPWSAOVERLAPPED, ...)`
///
/// Fills the first `WSABUF` only: a scatter/gather read that filled several
/// buffers would have to stop mid-buffer, which no caller can describe, so this
/// lane reports the one contiguous run it read into `lpBuffers[0]`.
fn handle_wsa_recv(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let socket = ctx.engine.read_rcx()?;
    let bufs_va = ctx.engine.read_rdx()?;
    let count = usize::try_from(low_u32(ctx.engine.read_r8()?, "WSARecv count")?).unwrap_or(0);
    let recvd_out = ctx.engine.read_r9()?;
    if bufs_va == 0 || count == 0 {
        return finish_wsa_error(&mut *ctx.engine, &mut *ctx.state, WSAEFAULT);
    }
    let len = usize::try_from(read_u32(&mut *ctx.engine, bufs_va)?).unwrap_or(0);
    let ptr = read_u64(&mut *ctx.engine, bufs_va.wrapping_add(8))?;
    let cap = len.min(MAX_IO_COPY);
    let flags_va = arg(&mut *ctx.engine, 4)?;
    let flags = read_wsa_recv_flags(&mut *ctx.engine, flags_va)?;
    let mut buf = vec![0_u8; cap];
    let overlapped = arg(&mut *ctx.engine, 5)? != 0;
    let (n, peer, err) =
        read_datagram_or_stream(&mut *ctx.state, socket, &mut buf, flags, overlapped);
    if let Some(code) = err {
        return finish_wsa_error(&mut *ctx.engine, &mut *ctx.state, code);
    }
    if n > 0 && ptr != 0 {
        let filled = buf.get(..n).context("WSARecv slice out of range")?;
        ctx.engine.mem_write(ptr, filled)?;
    }
    let _ = peer;
    let transferred = u32::try_from(n).unwrap_or(0);
    if recvd_out != 0 {
        write_u32(&mut *ctx.engine, recvd_out, transferred)?;
    }
    ctx.state.ws2().record_transfer(socket, transferred);
    let overlapped_va = arg(&mut *ctx.engine, 5)?;
    crate::kernel32::os_floor::finish_file_overlapped(
        &mut *ctx.engine,
        &mut *ctx.state,
        socket,
        overlapped_va,
        transferred,
    );
    finish(&mut *ctx.engine, 0)
}

/// `int WSARecvFrom(SOCKET s, LPWSABUF lpBuffers, DWORD dwBufferCount,
///                  LPDWORD lpNumberOfBytesRecvd, LPDWORD lpFlags,
///                  struct sockaddr *lpFrom, LPINT lpFromlen,
///                  LPWSAOVERLAPPED lpOverlapped, ...)`
fn handle_wsa_recv_from(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let socket = ctx.engine.read_rcx()?;
    let bufs_va = ctx.engine.read_rdx()?;
    let count = usize::try_from(low_u32(ctx.engine.read_r8()?, "WSARecvFrom count")?).unwrap_or(0);
    let recvd_out = ctx.engine.read_r9()?;
    // Argument 5 is lpFlags, 6 is lpFrom, 7 is lpFromlen.
    let flags_va = arg(&mut *ctx.engine, 4)?;
    let from_va = arg(&mut *ctx.engine, 5)?;
    let fromlen_va = arg(&mut *ctx.engine, 6)?;
    if bufs_va == 0 || count == 0 {
        return finish_wsa_error(&mut *ctx.engine, &mut *ctx.state, WSAEFAULT);
    }
    let len = usize::try_from(read_u32(&mut *ctx.engine, bufs_va)?).unwrap_or(0);
    let ptr = read_u64(&mut *ctx.engine, bufs_va.wrapping_add(8))?;
    let cap = len.min(MAX_IO_COPY);
    let flags = read_wsa_recv_flags(&mut *ctx.engine, flags_va)?;
    let mut buf = vec![0_u8; cap];
    let overlapped = arg(&mut *ctx.engine, 7)? != 0;
    let (n, peer, err) =
        read_datagram_or_stream(&mut *ctx.state, socket, &mut buf, flags, overlapped);
    if let Some(code) = err {
        return finish_wsa_error(&mut *ctx.engine, &mut *ctx.state, code);
    }
    if n > 0 && ptr != 0 {
        let filled = buf.get(..n).context("WSARecvFrom slice out of range")?;
        ctx.engine.mem_write(ptr, filled)?;
    }
    if let Some(peer) = peer
        && let Err(code) = write_guest_sockaddr(
            &mut *ctx.engine,
            from_va,
            fromlen_va,
            GuestSockAddr::from_socket_addr(peer),
        )?
    {
        return finish_wsa_error(&mut *ctx.engine, &mut *ctx.state, code);
    }
    let transferred = u32::try_from(n).unwrap_or(0);
    if recvd_out != 0 {
        write_u32(&mut *ctx.engine, recvd_out, transferred)?;
    }
    ctx.state.ws2().record_transfer(socket, transferred);
    let overlapped_va = arg(&mut *ctx.engine, 7)?;
    crate::kernel32::os_floor::finish_file_overlapped(
        &mut *ctx.engine,
        &mut *ctx.state,
        socket,
        overlapped_va,
        transferred,
    );
    finish(&mut *ctx.engine, 0)
}

/// `*lpFlags` of a `WSARecv*` call (0 when the pointer is null). Only
/// `MSG_PEEK` changes what the read does here.
fn read_wsa_recv_flags(engine: &mut dyn wie_cpu::CpuEngine, flags_va: u64) -> Result<u32> {
    if flags_va == 0 {
        return Ok(0);
    }
    read_u32(engine, flags_va)
}

/// Read into `buf` from a stream or a datagram socket, reporting the peer when
/// the socket has one. The single read path behind `WSARecv`/`WSARecvFrom`, so
/// the parked-datagram queue and the error mapping live in one place.
fn read_datagram_or_stream(
    state: &mut WinApiState,
    socket: u64,
    buf: &mut [u8],
    flags: u32,
    overlapped: bool,
) -> (usize, Option<SocketAddr>, Option<u32>) {
    let winsock = state.ws2();
    if let Some((parked, peer)) = pending_datagram(winsock, socket, flags & MSG_PEEK != 0) {
        let copied = parked.len().min(buf.len());
        if let Some(slice) = buf.get_mut(..copied)
            && let Some(source) = parked.get(..copied)
        {
            slice.copy_from_slice(source);
        }
        return (copied, Some(peer), None);
    }
    // An overlapped read never answers `WSAEWOULDBLOCK`: Windows pends it, and
    // this lane completes it synchronously, so it reads in blocking mode.
    let nonblocking = !overlapped && winsock.is_nonblocking(socket);
    if matches!(winsock.sockets.get(&socket), Some(HostSocket::TcpStream(_))) {
        return match winsock.sockets.get_mut(&socket) {
            Some(HostSocket::TcpStream(stream)) => {
                match stream_recv(stream, buf, flags, nonblocking) {
                    Ok(n) => (n, stream.peer_addr().ok(), None),
                    Err(e) => (0, None, Some(wsa_error_from_io(&e))),
                }
            }
            _ => (0, None, Some(WSAENOTSOCK)),
        };
    }
    if !winsock.sockets.contains_key(&socket) {
        return (0, None, Some(WSAENOTSOCK));
    }
    match ensure_datagram(winsock, socket) {
        Some(datagram) => match datagram_recv_from(datagram, buf, flags, nonblocking) {
            Ok((n, peer)) => (n, Some(peer), None),
            Err(e) => (0, None, Some(wsa_error_from_io(&e))),
        },
        None => (0, None, Some(WSAENOTCONN)),
    }
}

/// `BOOL WSAGetOverlappedResult(SOCKET s, LPWSAOVERLAPPED lpOverlapped,
///                              LPDWORD lpcbTransfer, BOOL fWait,
///                              LPDWORD lpdwFlags)`
///
/// An operation that is in flight or failed says so in its `OVERLAPPED`. For
/// the others the answer is the count the socket's last `WSASend*`/`WSARecv*` moved: written to
/// `lpcbTransfer`, and into `lpOverlapped->InternalHigh` exactly as a real
/// completion leaves it for callers that read the structure instead. `fWait`
/// has nothing to wait for, and no partial receive is reported, so `lpdwFlags`
/// comes back zero.
fn handle_wsa_get_overlapped_result(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let socket = ctx.engine.read_rcx()?;
    let overlapped_va = ctx.engine.read_rdx()?;
    let transferred_out = ctx.engine.read_r8()?;
    let _wait = ctx.engine.read_r9()?;
    let flags_out = arg(&mut *ctx.engine, 4)?;
    if transferred_out == 0 {
        ctx.state.set_last_error(WSAEFAULT);
        return finish(&mut *ctx.engine, 0);
    }
    if !ctx.state.ws2().sockets.contains_key(&socket) {
        ctx.state.set_last_error(WSAENOTSOCK);
        return finish(&mut *ctx.engine, 0);
    }
    if overlapped_va != 0 {
        let status = read_u64(&mut *ctx.engine, overlapped_va)?;
        let code = match status {
            STATUS_PENDING => Some(WSA_IO_INCOMPLETE),
            status => overlapped::code_of(status),
        };
        if let Some(code) = code {
            ctx.state.set_last_error(code);
            return finish(&mut *ctx.engine, 0);
        }
    }
    let transferred = ctx.state.ws2().transfers.get(&socket).copied().unwrap_or(0);
    write_u32(&mut *ctx.engine, transferred_out, transferred)?;
    if flags_out != 0 {
        write_u32(&mut *ctx.engine, flags_out, 0)?;
    }
    if overlapped_va != 0 {
        // OVERLAPPED::Internal (NTSTATUS) then InternalHigh (byte count).
        write_u64(&mut *ctx.engine, overlapped_va, 0)?;
        write_u64(
            &mut *ctx.engine,
            overlapped_va.wrapping_add(8),
            u64::from(transferred),
        )?;
    }
    finish(&mut *ctx.engine, 1)
}

fn handle_wsa_create_event(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let (handle, _) = ctx.state.kernel.sync.register_event(true, false);
    finish(&mut *ctx.engine, handle)
}

// ── Namespace providers (NLA) ───────────────────────────────────────────────

/// `WSASERVICE_NOT_FOUND` — no namespace provider answers the query.
const WSASERVICE_NOT_FOUND: u32 = 10108;
/// `WSA_E_NO_MORE` — the lookup has no further results.
const WSA_E_NO_MORE: u32 = 10110;
/// `WSA_INVALID_HANDLE` — the lookup handle names no open query
/// (`winsock2.h`; the same number as `ERROR_INVALID_HANDLE`).
const WSA_INVALID_HANDLE: u32 = 6;
/// `WSA_IO_PENDING` — `WSANSPIoctl` queued the notification on the guest's
/// `OVERLAPPED` instead of answering in the call.
const WSA_IO_PENDING: u32 = 997;
/// `WSA_IO_INCOMPLETE`: the overlapped call is still in flight.
const WSA_IO_INCOMPLETE: u32 = 996;

/// `STATUS_PENDING` / `STATUS_CANCELLED` — the `OVERLAPPED.Internal` a queued
/// namespace notification carries while in flight, and after its lookup closes.
const STATUS_PENDING: u64 = 0x0000_0103;
const STATUS_CANCELLED: u64 = 0xC000_0120;

/// `WSAQUERYSETW`/`WSAQUERYSETA` size on x64 (`ws2def.h`). Every member but the
/// two strings is a fixed-width value or a pointer, so the ANSI and wide forms
/// share every offset.
const WSAQUERYSET_SIZE: u64 = 120;
const WSAQUERYSET_DW_SIZE: u64 = 0;
const WSAQUERYSET_SERVICE_INSTANCE_NAME: u64 = 8;
const WSAQUERYSET_NAME_SPACE: u64 = 40;
const WSAQUERYSET_BLOB: u64 = 112;

/// `NS_NLA` (`ws2def.h`) — the Network Location Awareness provider, which is
/// how a Windows app asks "is this machine on a network, and is it the
/// internet?" without touching an adapter table.
const NS_NLA: u32 = 15;
/// `LUP_RETURN_NAME` (`ws2def.h`): the caller wants
/// `lpszServiceInstanceName`.
const LUP_RETURN_NAME: u32 = 0x0010;
/// `LUP_RETURN_BLOB`: the caller wants the provider data — the `NLA_BLOB`
/// chain a connected network reports.
const LUP_RETURN_BLOB: u32 = 0x0200;

/// `NLA_BLOB` (`nlaapi.h`): `{type, dwSize, nextOffset}` is a 12-byte header,
/// then the type-specific data. `nextOffset` is measured from the start of the
/// blob that carries it, and 0 ends the chain.
const NLA_BLOB_HEADER: u64 = 12;
const NLA_BLOB_TYPE: u64 = 0;
const NLA_BLOB_DW_SIZE: u64 = 4;
const NLA_BLOB_NEXT_OFFSET: u64 = 8;
/// `NLA_BLOB_DATA_TYPE` values WIE reports.
const NLA_INTERFACE: u32 = 1;
const NLA_CONNECTIVITY: u32 = 3;
/// Offset of the blob's `union` — the type-specific data — from the start of
/// the blob.
const NLA_BLOB_DATA: u64 = NLA_BLOB_HEADER;
/// `NLA_INTERFACE` data: `{dwType, dwSpeed, adapterName[128]}`, the name being
/// `MAX_ADAPTER_NAME` UTF-16 characters.
const NLA_INTERFACE_TYPE: u64 = 0;
const NLA_INTERFACE_SPEED: u64 = 4;
const NLA_INTERFACE_ADAPTER_NAME: u64 = 8;
const NLA_INTERFACE_DATA: u64 = NLA_INTERFACE_ADAPTER_NAME + 128 * 2;
/// `IF_TYPE_ETHERNET_CSMACD` (`ipifcons.h`) — the interface kind reported.
const NLA_INTERFACE_ETHERNET: u32 = 6;
/// `NLA_CONNECTIVITY` data: `{type, internet}`.
const NLA_CONNECTIVITY_DATA: u64 = 8;
/// `NLA_CONNECTIVITY_TYPE.NLA_NETWORK_MANAGED` — a network with a default
/// route, which is the only kind WIE can vouch for.
const NLA_NETWORK_MANAGED: u32 = 1;
/// `NLA_INTERNET.NLA_INTERNET_YES` — the only connectivity WIE can vouch for.
const NLA_INTERNET_YES: u32 = 2;
/// Service instance name of the record: the friendly name of the routed
/// adapter `GetAdaptersAddresses` reports.
const NLA_NETWORK_NAME: &str = "Ethernet";
/// Link speed reported for the interface, in bits per second (1 Gb/s — what a
/// wired adapter of the kind [`NLA_NETWORK_NAME`] names reports).
const NLA_INTERFACE_BITS_PER_SECOND: u32 = 1_000_000_000;

/// `SIO_NSP_NOTIFY_CHANGE` (`nspapi.h`) — "tell me when this provider's state
/// changes", completed through the `WSACOMPLETION` the caller passes.
const SIO_NSP_NOTIFY_CHANGE: u32 = 0x4800_0019;
/// `WSACOMPLETION` (`ws2def.h`): the completion type at +0, the union at +8,
/// whose first member is always the `OVERLAPPED` that completes.
const WSACOMPLETION_TYPE: u64 = 0;
const WSACOMPLETION_OVERLAPPED: u64 = 8;
/// `WSACOMPLETIONTYPE`: 0 answers in the call, 1-3 all carry an `OVERLAPPED`.
const NSP_NOTIFY_IMMEDIATELY: u32 = 0;
const NSP_NOTIFY_EVENT: u32 = 1;
const NSP_NOTIFY_PORT: u32 = 2;
const NSP_NOTIFY_APC: u32 = 3;

/// Bytes the `NLA_BLOB` chain needs, given whether a default route exists.
///
/// An interface blob then a connectivity blob. Each blob carries its own offset
/// to the next, so a consumer walks the chain rather than relying on the order.
fn nla_blob_chain_bytes(connected: bool) -> u64 {
    if !connected {
        return 0;
    }
    (NLA_BLOB_HEADER + NLA_INTERFACE_DATA) + (NLA_BLOB_HEADER + NLA_CONNECTIVITY_DATA)
}

/// Write the `NLA_BLOB` chain at `base`: an interface blob, then the
/// connectivity blob its offset names.
fn write_nla_blob_chain(engine: &mut dyn wie_cpu::CpuEngine, base: u64, connected: bool) {
    let interface_size = NLA_BLOB_HEADER + NLA_INTERFACE_DATA;
    let total = usize::try_from(nla_blob_chain_bytes(connected)).unwrap_or(0);
    if total == 0 {
        return;
    }
    let zeros = vec![0_u8; total];
    if let Err(error) = engine.mem_write(base, &zeros) {
        tracing::warn!(%error, "NLA blob write failed");
        return;
    }
    let data = base + NLA_BLOB_DATA;
    let connectivity = base + interface_size;
    // NLA_INTERFACE: which adapter, how fast, and what it is called.
    drop(write_u32(engine, base + NLA_BLOB_TYPE, NLA_INTERFACE));
    drop(write_u32(
        engine,
        base + NLA_BLOB_DW_SIZE,
        u32::try_from(interface_size).unwrap_or(0),
    ));
    drop(write_u32(
        engine,
        base + NLA_BLOB_NEXT_OFFSET,
        u32::try_from(interface_size).unwrap_or(0),
    ));
    drop(write_u32(
        engine,
        data + NLA_INTERFACE_TYPE,
        NLA_INTERFACE_ETHERNET,
    ));
    drop(write_u32(
        engine,
        data + NLA_INTERFACE_SPEED,
        NLA_INTERFACE_BITS_PER_SECOND,
    ));
    let name = NameEncoding::Wide.encode(NLA_NETWORK_NAME);
    drop(engine.mem_write(data + NLA_INTERFACE_ADAPTER_NAME, &name));
    // NLA_CONNECTIVITY: a managed network, with internet connectivity.
    drop(write_u32(
        engine,
        connectivity + NLA_BLOB_TYPE,
        NLA_CONNECTIVITY,
    ));
    drop(write_u32(
        engine,
        connectivity + NLA_BLOB_DW_SIZE,
        u32::try_from(NLA_BLOB_HEADER + NLA_CONNECTIVITY_DATA).unwrap_or(0),
    ));
    drop(write_u32(engine, connectivity + NLA_BLOB_NEXT_OFFSET, 0));
    drop(write_u32(
        engine,
        connectivity + NLA_BLOB_DATA,
        NLA_NETWORK_MANAGED,
    ));
    drop(write_u32(
        engine,
        connectivity + NLA_BLOB_DATA + 4,
        NLA_INTERNET_YES,
    ));
}

/// `INT WSALookupServiceBeginA/W(LPWSAQUERYSET lpqsRestrictions,
///                               DWORD dwControlFlags, LPHANDLE lphLookup)`
///
/// WIE runs no namespace providers except NLA, so a query in another namespace
/// still reports `WSASERVICE_NOT_FOUND` — the honest "nothing answers that" a
/// guest gets on a Windows box with the provider unregistered. The restrictions
/// record carries only strings, so the ANSI and wide forms take the same path.
fn handle_wsa_lookup_service_begin(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let restrictions = engine.read_rcx()?;
    let _flags = engine.read_rdx()?;
    let lookup_out = engine.read_r8()?;
    if restrictions == 0 || lookup_out == 0 {
        return finish_wsa_error(engine, state, WSAEINVAL);
    }
    let name_space = read_u32(engine, restrictions + WSAQUERYSET_NAME_SPACE)?;
    if name_space != NS_NLA {
        return finish_wsa_error(engine, state, WSASERVICE_NOT_FOUND);
    }
    let lookup = state.ws2().open_lookup();
    write_u64(engine, lookup_out, lookup)?;
    finish(engine, 0)
}

/// Shared body of `WSALookupServiceNextA`/`W`.
///
/// One record, then `WSA_E_NO_MORE`: this host has one connected network at
/// most, and a host with no default route has none — the answer a Windows NLA
/// provider gives on a disconnected machine, which Chromium reads as
/// `CONNECTION_NONE`. The record lands inside the caller's own buffer (the
/// `WSAQUERYSET` first, then the name, then the `NLA_BLOB` chain), which is
/// where Windows puts it; a buffer too small for it reports the size needed and
/// `WSAEFAULT` with nothing consumed.
fn lookup_service_next_common(
    ctx: &mut HandlerContext<'_>,
    encoding: NameEncoding,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let lookup = engine.read_rcx()?;
    let flags = low_u32(engine.read_rdx()?, "WSALookupServiceNext flags")?;
    let length_out = engine.read_r8()?;
    let result_va = engine.read_r9()?;
    if length_out == 0 || result_va == 0 {
        return finish_wsa_error(engine, state, WSAEFAULT);
    }
    if !state.ws2().has_lookup(lookup) {
        return finish_wsa_error(engine, state, WSA_INVALID_HANDLE);
    }
    let connected = crate::iphlpapi::host_has_routed_interface();
    if !connected || state.ws2().lookup_delivered(lookup) {
        return finish_wsa_error(engine, state, WSA_E_NO_MORE);
    }
    let supplied = u64::from(read_u32(engine, length_out)?);
    match write_nla_record(engine, result_va, supplied, flags, encoding, connected)? {
        NlaRecord::Written(used) => {
            write_u32(engine, length_out, u32::try_from(used).unwrap_or(u32::MAX))?;
            state.ws2().mark_lookup_delivered(lookup);
            finish(engine, 0)
        }
        NlaRecord::TooSmall(needed) => {
            write_u32(
                engine,
                length_out,
                u32::try_from(needed).unwrap_or(u32::MAX),
            )?;
            finish_wsa_error(engine, state, WSAEFAULT)
        }
    }
}

/// What [`write_nla_record`] did with the caller's buffer.
enum NlaRecord {
    /// The number of bytes the record occupies — what `*lpdwBufferLength`
    /// reports back.
    Written(u64),
    /// The buffer could not hold the record; the value is the size it needs.
    TooSmall(u64),
}

/// Write the record a `WSALookupServiceNext` on NLA returns into the caller's
/// buffer at `result_va`: the `WSAQUERYSET`, then the name when the caller
/// asked for it, then the `NLA_BLOB` chain when it asked for the provider data.
///
/// Windows writes the whole record into that one buffer and reports how much of
/// it is used, which is why a caller that sizes it for the `WSAQUERYSET` alone
/// gets `WSAEFAULT` with the size it needs — Chromium's network-change notifier
/// reads exactly that, so the record is never silently truncated.
fn write_nla_record(
    engine: &mut dyn wie_cpu::CpuEngine,
    result_va: u64,
    supplied: u64,
    flags: u32,
    encoding: NameEncoding,
    connected: bool,
) -> Result<NlaRecord> {
    let name = if flags & LUP_RETURN_NAME != 0 {
        encoding.encode(NLA_NETWORK_NAME)
    } else {
        Vec::new()
    };
    let blob_bytes = if flags & LUP_RETURN_BLOB != 0 {
        nla_blob_chain_bytes(connected)
    } else {
        0
    };
    let name_bytes = u64::try_from(name.len()).unwrap_or(0);
    let needed = WSAQUERYSET_SIZE
        .saturating_add(name_bytes)
        .saturating_add(blob_bytes);
    let guest_dw_size = u64::from(read_u32(engine, result_va + WSAQUERYSET_DW_SIZE)?);
    if supplied < needed || guest_dw_size < WSAQUERYSET_SIZE {
        return Ok(NlaRecord::TooSmall(needed));
    }
    // Zero the span the record occupies, so a member the caller did not ask for
    // reads NULL rather than whatever its buffer held.
    let zeros = vec![0_u8; usize::try_from(needed).unwrap_or(0)];
    engine.mem_write(result_va, &zeros)?;
    write_u32(
        engine,
        result_va + WSAQUERYSET_DW_SIZE,
        u32::try_from(WSAQUERYSET_SIZE).unwrap_or(0),
    )?;
    write_u32(engine, result_va + WSAQUERYSET_NAME_SPACE, NS_NLA)?;
    let name_va = result_va + WSAQUERYSET_SIZE;
    if !name.is_empty() {
        engine.mem_write(name_va, &name)?;
        write_u64(
            engine,
            result_va + WSAQUERYSET_SERVICE_INSTANCE_NAME,
            name_va,
        )?;
    }
    if blob_bytes != 0 {
        let blob_va = name_va + name_bytes;
        write_nla_blob_chain(engine, blob_va, connected);
        write_u64(engine, result_va + WSAQUERYSET_BLOB, blob_va)?;
    }
    Ok(NlaRecord::Written(needed))
}

/// `INT WSALookupServiceNextW(HANDLE hLookup, DWORD dwControlFlags,
///                            LPDWORD lpdwBufferLength,
///                            LPWSAQUERYSETW lpqsResults)`
fn handle_wsa_lookup_service_next_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    lookup_service_next_common(ctx, NameEncoding::Wide)
}

/// `INT WSALookupServiceNextA(...)` — the ANSI form.
fn handle_wsa_lookup_service_next_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    lookup_service_next_common(ctx, NameEncoding::Ansi)
}

/// `INT WSALookupServiceEnd(HANDLE hLookup)`
///
/// Closing also completes the notifications the query left pending with
/// `STATUS_CANCELLED`, which is what wakes a thread parked on one instead of
/// leaving it waiting for a change that will never be reported.
fn handle_wsa_lookup_service_end(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let lookup = engine.read_rcx()?;
    let Some(notifications) = state.ws2().close_lookup(lookup) else {
        return finish_wsa_error(engine, state, WSA_INVALID_HANDLE);
    };
    for overlapped in notifications {
        crate::kernel32::os_floor::write_overlapped(engine, overlapped, STATUS_CANCELLED, 0);
        crate::kernel32::os_floor::signal_overlapped_event(engine, state, overlapped);
    }
    finish(engine, 0)
}

/// `INT WSANSPIoctl(HANDLE hLookup, DWORD dwControlCode, LPVOID lpvInBuffer,
///                  DWORD cbInBuffer, LPVOID lpvOutBuffer, DWORD cbOutBuffer,
///                  LPDWORD lpcbBytesReturned, LPWSACOMPLETION lpCompletion)`
///
/// Only `SIO_NSP_NOTIFY_CHANGE` is answered, and the way Windows answers it:
/// with `NSP_NOTIFY_IMMEDIATELY` the call reports "no change pending"; with an
/// `OVERLAPPED` completion it returns `SOCKET_ERROR` and `WSA_IO_PENDING` and
/// stays pending until the notification fires. WIE observes no provider state
/// change, so it stays pending until `WSALookupServiceEnd` cancels it — the
/// same "nothing has changed, so keep waiting" a machine on a stable network
/// produces.
fn handle_wsa_nsp_ioctl(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let lookup = engine.read_rcx()?;
    let control_code = low_u32(engine.read_rdx()?, "WSANSPIoctl control code")?;
    let _in_buffer = engine.read_r8()?;
    let _in_size = engine.read_r9()?;
    let _out_buffer = arg(engine, 4)?;
    let _out_size = arg(engine, 5)?;
    let returned_out = arg(engine, 6)?;
    let completion = arg(engine, 7)?;
    if !state.ws2().has_lookup(lookup) {
        return finish_wsa_error(engine, state, WSA_INVALID_HANDLE);
    }
    if control_code != SIO_NSP_NOTIFY_CHANGE {
        return finish_wsa_error(engine, state, WSAEINVAL);
    }
    if returned_out != 0 {
        write_u32(engine, returned_out, 0)?;
    }
    if completion == 0 {
        return finish(engine, 0);
    }
    let kind = read_u32(engine, completion + WSACOMPLETION_TYPE)?;
    if kind == NSP_NOTIFY_IMMEDIATELY {
        return finish(engine, 0);
    }
    if !matches!(kind, NSP_NOTIFY_EVENT | NSP_NOTIFY_PORT | NSP_NOTIFY_APC) {
        return finish_wsa_error(engine, state, WSAEINVAL);
    }
    let overlapped = read_u64(engine, completion + WSACOMPLETION_OVERLAPPED)?;
    if overlapped == 0 {
        return finish_wsa_error(engine, state, WSAEINVAL);
    }
    crate::kernel32::os_floor::write_overlapped(engine, overlapped, STATUS_PENDING, 0);
    state.ws2().arm_lookup_notification(lookup, overlapped);
    finish_wsa_error(engine, state, WSA_IO_PENDING)
}

fn handle_wsa_close_event(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let ok = ctx.state.kernel.sync.remove_object(handle);
    // The association goes with the event: a recycled handle must not inherit
    // a selection that would signal it for another socket.
    ctx.state.ws2().forget_event(handle);
    finish(&mut *ctx.engine, u64::from(ok))
}

fn handle_wsa_set_event(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let ok = ctx.state.kernel.sync.signal_event(handle);
    if ok {
        // Same rule as `SetEvent`: the signal queues a registered threadpool
        // wait's callback, so it fires before the guest thread returns.
        crate::kernel32::os_floor::poll_threadpool_for_signal(
            &mut *ctx.engine,
            &mut *ctx.state,
            handle,
        );
    }
    finish(&mut *ctx.engine, u64::from(ok))
}

fn handle_wsa_reset_event(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let ok = match ctx.state.kernel.sync.object(handle) {
        Some(crate::sync_obj::KernelObject::Event(ev)) => {
            ev.reset();
            true
        }
        _ => false,
    };
    finish(&mut *ctx.engine, u64::from(ok))
}

/// `int WSAEventSelect(SOCKET s, WSAEVENT hEventObject, long lNetworkEvents)`
///
/// Associates `hEventObject` with the socket's selected `FD_*` events, and — as
/// MSDN puts it — switches the socket to non-blocking mode as a side effect.
/// Both halves are recorded: the association is what a settled `connect`
/// signals, and the mode is what makes that `connect` report
/// `WSAEWOULDBLOCK`. An empty `lNetworkEvents` clears the association and
/// restores blocking mode, the documented way to undo the call.
///
/// `FD_CONNECT` comes from the settled `connect`; `FD_READ`, `FD_WRITE`,
/// `FD_ACCEPT` and `FD_CLOSE` come from the host socket ([`watch`]).
fn handle_wsa_event_select(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let socket = engine.read_rcx()?;
    let event = engine.read_rdx()?;
    let mask = low_u32(engine.read_r8()?, "WSAEventSelect events")?;
    if !state.ws2().sockets.contains_key(&socket) {
        return finish_wsa_error(engine, state, WSAENOTSOCK);
    }
    if mask == 0 {
        state.ws2().clear_event_selection(socket);
        state.process.last_error = 0;
        return finish(engine, 0);
    }
    let Some(object) = event_object(state, event) else {
        return finish_wsa_error(engine, state, WSAENOTSOCK);
    };
    let announce = Announce::Event(object);
    state.ws2().select_events(socket, event, announce, mask);
    // An attempt that settled just before it learned of the event did not
    // signal it, and the guest may not call Winsock again before it is.
    settle_connects(engine, state);
    state.process.last_error = 0;
    finish(engine, 0)
}

/// `int WSAAsyncSelect(SOCKET s, HWND hWnd, unsigned int wMsg, long lEvent)`
///
/// `WSAEventSelect` for a program with a message loop: each network event posts
/// `wMsg` to the window, the socket in `wParam` and the event with its error in
/// `lParam`.
fn handle_wsa_async_select(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let socket = engine.read_rcx()?;
    let window = crate::handles::Hwnd::from(engine.read_rdx()?);
    let message = low_u32(engine.read_r8()?, "WSAAsyncSelect wMsg")?;
    let mask = low_u32(engine.read_r9()?, "WSAAsyncSelect lEvent")?;
    if !state.ws2().sockets.contains_key(&socket) {
        return finish_wsa_error(engine, state, WSAENOTSOCK);
    }
    if mask == 0 {
        // Unlike `WSAEventSelect`, this leaves the socket non-blocking.
        state.ws2().clear_event_selection(socket);
        state.ws2().set_nonblocking(socket, true);
    } else {
        let announce = Announce::Window {
            queue: Arc::clone(&state.message_queue),
            window,
            message,
            socket,
        };
        // An attempt that failed before this call has nobody left to say so.
        let failed = state.ws2().modes.get(&socket);
        let failed = failed.and_then(|mode| mode.connect_outcome.filter(|code| *code != 0));
        if let Some(code) = failed.filter(|_| mask & (1 << FD_CONNECT_BIT) != 0) {
            announce.tell(FD_CONNECT_BIT, code);
        }
        state.ws2().select_events(socket, 0, announce, mask);
        settle_connects(engine, state);
    }
    state.process.last_error = 0;
    finish(engine, 0)
}

/// `int WSAEnumNetworkEvents(SOCKET s, WSAEVENT hEventObject,
///                           LPWSANETWORKEVENTS lpNetworkEvents)`
///
/// Hands back the events that occurred since the previous call — `FD_CONNECT`
/// with the settled `connect` outcome in `iErrorCode[FD_CONNECT_BIT]` — and
/// resets the event, which is what Windows does as part of the enumeration.
fn handle_wsa_enum_network_events(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let socket = engine.read_rcx()?;
    let requested_event = engine.read_rdx()?;
    let events_va = engine.read_r8()?;
    // Validate before consuming anything: a failed call must leave the recorded
    // events and the event object as they were.
    if events_va == 0 {
        return finish_wsa_error(engine, state, WSAEFAULT);
    }
    let Some(associated_event) = state
        .ws2()
        .event_selections
        .get(&socket)
        .filter(|selection| selection.event != 0)
        .map(|selection| selection.event)
    else {
        // No event association: Windows fails here rather than inventing one.
        return finish_wsa_error(engine, state, WSAEINVAL);
    };
    // Windows resets the caller's event, or the associated one when the call
    // passes zero — either way the next `FD_CONNECT` re-signals it.
    let to_reset = if requested_event == 0 {
        associated_event
    } else {
        requested_event
    };
    if let Some(crate::sync_obj::KernelObject::Event(event)) = state.kernel.sync.object(to_reset) {
        event.reset();
    }
    // Taken after the reset: an event that lands in between signals again
    // instead of being cleared unseen.
    let Some((occurred, codes, _)) = state.ws2().take_network_events(socket) else {
        return finish_wsa_error(engine, state, WSAEINVAL);
    };
    let mut blob = Vec::with_capacity(usize::try_from(WSANETWORKEVENTS_SIZE).unwrap_or(0));
    blob.extend_from_slice(&occurred.to_le_bytes());
    for code in codes {
        blob.extend_from_slice(&code.to_le_bytes());
    }
    engine.mem_write(events_va, &blob)?;
    state.process.last_error = 0;
    finish(engine, 0)
}

/// Format a guest address the way `WSAAddressToString` does: `host:port`, with
/// an IPv6 host bracketed so the port stays unambiguous.
///
/// A port of 0 is omitted — the reading every caller of this emulator's
/// `WSAAddressToString` relies on, and one no address syntax can confuse with a
/// real port.
fn format_guest_sockaddr(addr: GuestSockAddr) -> String {
    let host = addr.ip().to_string();
    match addr.port() {
        0 if matches!(addr, GuestSockAddr::V6(_)) => format!("[{host}]"),
        0 => host,
        port if matches!(addr, GuestSockAddr::V6(_)) => format!("[{host}]:{port}"),
        port => format!("{host}:{port}"),
    }
}

/// Shared body of `WSAAddressToStringA`/`W` (`A` writes bytes, `W` writes
/// `WCHAR`s; both report the required length in their own units).
fn wsa_address_to_string_common(
    ctx: &mut HandlerContext<'_>,
    encoding: NameEncoding,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let addr_va = engine.read_rcx()?;
    let addr_len = engine.read_rdx()?;
    let _protocol_info = engine.read_r8()?;
    let string_va = engine.read_r9()?;
    let length_va = arg(engine, 4)?;
    if addr_va == 0 || length_va == 0 {
        return finish_wsa_error(engine, state, WSAEINVAL);
    }
    if addr_len > SOCKADDR_STORAGE_SIZE {
        return finish_wsa_error(engine, state, WSAEINVAL);
    }
    let Some(addr) = read_guest_sockaddr(engine, addr_va, addr_len)? else {
        return finish_wsa_error(engine, state, WSAEAFNOSUPPORT);
    };
    let bytes = encoding.encode(&format_guest_sockaddr(addr));
    // The caller's `*lpdwAddressStringLength` is in the encoding's units.
    let needed = match encoding {
        NameEncoding::Ansi => bytes.len(),
        NameEncoding::Wide => bytes.len() / 2,
    };
    let supplied = usize::try_from(read_u32(engine, length_va)?).unwrap_or(0);
    write_u32(engine, length_va, u32::try_from(needed).unwrap_or(u32::MAX))?;
    if string_va == 0 || supplied < needed {
        return finish_wsa_error(engine, state, WSAEFAULT);
    }
    engine.mem_write(string_va, &bytes)?;
    finish(engine, 0)
}

/// `INT WSAAddressToStringW(LPSOCKADDR lpsaAddress, DWORD dwAddressLength, LPWSAPROTOCOL_INFOW lpProtocolInfo, LPWSTR lpszAddressString, LPDWORD lpdwAddressStringLength)`
fn handle_wsa_address_to_string_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    wsa_address_to_string_common(ctx, NameEncoding::Wide)
}

/// `INT WSAAddressToStringA(...)` — the ANSI form.
fn handle_wsa_address_to_string_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    wsa_address_to_string_common(ctx, NameEncoding::Ansi)
}

/// Parse an address string into a guest `sockaddr`: `host`, `host:port`, or
/// `[v6]:port`. `family` of `AF_UNSPEC` accepts either family.
fn parse_guest_addr(text: &str, family: u16) -> Option<GuestSockAddr> {
    let (host, port) = if let Some(rest) = text.strip_prefix('[') {
        // Bracketed IPv6 literal with an optional `:port` suffix.
        let (host, tail) = rest.split_once(']')?;
        match tail.strip_prefix(':') {
            Some(port_text) => (host, port_text.parse::<u16>().ok()?),
            None if tail.is_empty() => (host, 0),
            None => return None,
        }
    } else if text.matches(':').count() > 1 {
        // A bare IPv6 literal: more than one colon and no brackets means no
        // port, since `a:b` is the only host:port shape.
        (text, 0)
    } else {
        match text.split_once(':') {
            Some((host, port_text)) => (host, port_text.parse::<u16>().ok()?),
            None => (text, 0),
        }
    };
    match family {
        AF_INET => host
            .parse::<Ipv4Addr>()
            .ok()
            .map(|ip| GuestSockAddr::V4(SocketAddrV4::new(ip, port))),
        AF_INET6 => host
            .parse::<Ipv6Addr>()
            .ok()
            .map(|ip| GuestSockAddr::V6(SocketAddrV6::new(ip, port, 0, 0))),
        _ => match host.parse::<IpAddr>().ok()? {
            IpAddr::V4(ip) => Some(GuestSockAddr::V4(SocketAddrV4::new(ip, port))),
            IpAddr::V6(ip) => Some(GuestSockAddr::V6(SocketAddrV6::new(ip, port, 0, 0))),
        },
    }
}

/// Shared body of `WSAStringToAddressA`/`W`.
fn wsa_string_to_address_common(
    ctx: &mut HandlerContext<'_>,
    encoding: NameEncoding,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let string_va = engine.read_rcx()?;
    let family = low_u32(engine.read_rdx()?, "WSAStringToAddress family")?;
    let _protocol_info = engine.read_r8()?;
    let addr_va = engine.read_r9()?;
    let length_va = arg(engine, 4)?;
    if string_va == 0 || addr_va == 0 || length_va == 0 {
        return finish_wsa_error(engine, state, WSAEINVAL);
    }
    let family = match family {
        0 => AF_UNSPEC,
        2 => AF_INET,
        23 => AF_INET6,
        _ => return finish_wsa_error(engine, state, WSAEAFNOSUPPORT),
    };
    let text = encoding.read(engine, string_va, 128)?;
    let Some(addr) = parse_guest_addr(&text, family) else {
        return finish_wsa_error(engine, state, WSAEINVAL);
    };
    let supplied = u64::from(read_u32(engine, length_va)?);
    if supplied != 0 && supplied < addr.length() {
        return finish_wsa_error(engine, state, WSAEFAULT);
    }
    match write_guest_sockaddr(engine, addr_va, length_va, addr)? {
        Ok(()) => finish(engine, 0),
        Err(code) => finish_wsa_error(engine, state, code),
    }
}

/// `INT WSAStringToAddressW(LPWSTR AddressString, INT AddressFamily, LPWSAPROTOCOL_INFOW lpProtocolInfo, LPSOCKADDR lpAddress, LPINT lpAddressLength)`
fn handle_wsa_string_to_address_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    wsa_string_to_address_common(ctx, NameEncoding::Wide)
}

/// `INT WSAStringToAddressA(...)` — the ANSI form.
fn handle_wsa_string_to_address_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    wsa_string_to_address_common(ctx, NameEncoding::Ansi)
}

fn handle_wsa_wait_for_multiple_events(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    // WAIT_TIMEOUT (0x102) when non-blocking wait has no signaled event.
    finish(&mut *ctx.engine, 0x102)
}

/// `WSAEOPNOTSUPP`: layered providers and handing sockets to another process.
fn handle_wsa_not_supported(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    finish_wsa_error(&mut *ctx.engine, &mut *ctx.state, 10045)
}

/// No providers to list, and nothing to free or cancel.
fn handle_wsa_nothing(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}

/// `GetAddrInfoExW`, which returns its error: callers then use `getaddrinfo`.
fn handle_get_addr_info_ex_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(10045)
}

#[cfg(test)]
mod tests {
    //! Socket-model, address-layout and readiness tests for the Winsock lane.
    //!
    //! The transport tests drive real loopback sockets, because the point of
    //! this lane is that a guest's bytes reach a real peer. Everything else —
    //! the `sockaddr` layouts, the resolver, the address formatters — is
    //! asserted against guest memory directly, so a layout regression fails here
    //! rather than inside a guest.
    #![allow(clippy::expect_used)]

    use wie_cpu::{CpuEngine, IcedCpu};

    use std::time::Instant;

    use super::*;
    use crate::test_support::{test_engine, test_state};

    /// Guest scratch address for a written `sockaddr` or payload buffer.
    ///
    /// Deliberately above the fixture heap (`0x2000..0x10000`) so a
    /// `getaddrinfo` allocation cannot land on top of a test's address.
    const SCRATCH: u64 = 0x8_0000;
    /// Second scratch address (a second `sockaddr`, or a length cell).
    const SCRATCH_ALT: u64 = 0x8_2000;

    #[test]
    fn every_ordinal_has_a_handler() {
        for (ordinal, name) in ORDINALS {
            assert!(EXPORTS.contains(name), "{ordinal} is {name}");
        }
    }

    /// Dispatch one `WS2_32.dll` export through the real table, re-entering a
    /// call that parked as the runtime does.
    fn dispatch(engine: &mut IcedCpu, state: &mut WinApiState, name: &str) -> u64 {
        loop {
            match dispatch_once(engine, state, name) {
                Ok(value) => return value,
                Err(error) => assert!(parked(&error), "dispatch must succeed: {error:#}"),
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// One pass through the handler, parks included.
    fn dispatch_once(
        engine: &mut IcedCpu,
        state: &mut WinApiState,
        name: &str,
    ) -> anyhow::Result<u64> {
        let mut ctx = HandlerContext::new(engine, crate::test_support::test_environment(), state);
        Ok(crate::ws2_32::dispatch_ws2(&mut ctx, name)?
            .expect("export must be implemented")
            .return_value)
    }

    /// Whether a handler asked the runtime to park its thread.
    fn parked(error: &anyhow::Error) -> bool {
        matches!(
            error.downcast_ref::<crate::WinApiControlSignal>(),
            Some(crate::WinApiControlSignal::HostPark { .. })
        )
    }

    /// Wait, bounded, for something a connection thread does on its own.
    fn eventually(mut done: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if done() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        false
    }

    /// Put a connection attempt on `socket` that lasts until the returned
    /// sender is used, then connects to `port`.
    fn held_connect(
        state: &mut WinApiState,
        socket: u64,
        waiter: Option<u32>,
        event: Option<u64>,
        port: u16,
    ) -> std::sync::mpsc::Sender<()> {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let event = event.and_then(|handle| event_object(state, handle));
        let announce = event.map(Announce::Event);
        let peer = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let attempt = ConnectAttempt::start(waiter, peer, announce, move || {
            let _released = held.recv();
            TcpStream::connect(peer)
        })
        .expect("connection thread");
        state.ws2().connects.insert(socket, attempt);
        release
    }

    /// Set the four register arguments for the next dispatch.
    fn write_args(engine: &mut IcedCpu, args: [u64; 4]) {
        drop(engine.write_rcx(args[0]));
        drop(engine.write_rdx(args[1]));
        drop(engine.write_r8(args[2]));
        drop(engine.write_r9(args[3]));
    }

    /// Write the Win64 arguments from index 4 up into the shadow-space slots
    /// [`crate::win64_args::arg`] reads them from: `rsp + 0x28 + 8 * (n - 4)`.
    fn write_stack_args(engine: &mut IcedCpu, extra: &[u64]) {
        let rsp = engine.read_rsp().expect("rsp for stack arguments");
        for (offset, value) in extra.iter().enumerate() {
            let slot = 0x28 + u64::try_from(offset).expect("slot index") * 8;
            drop(write_u64(engine, rsp.wrapping_add(slot), *value));
        }
    }

    /// Write a guest `sockaddr_in`.
    fn write_sockaddr_in(engine: &mut IcedCpu, va: u64, port: u16, octets: [u8; 4]) {
        drop(write_u16(engine, va, AF_INET));
        drop(write_u16(engine, va + 2, port.swap_bytes()));
        engine
            .mem_write(va + 4, &octets)
            .expect("write sockaddr_in address");
        drop(write_u32(engine, va + 8, 0));
        drop(write_u32(engine, va + 12, 0));
    }

    /// Write a guest `sockaddr_in6`.
    fn write_sockaddr_in6(engine: &mut IcedCpu, va: u64, port: u16, octets: [u8; 16]) {
        drop(write_u16(engine, va, AF_INET6));
        drop(write_u16(engine, va + 2, port.swap_bytes()));
        drop(write_u32(engine, va + 4, 0));
        engine
            .mem_write(va + 8, &octets)
            .expect("write sockaddr_in6 address");
        drop(write_u32(engine, va + 24, 0));
    }

    /// The 16-byte `::1` address.
    fn loopback_v6() -> [u8; 16] {
        let mut octets = [0_u8; 16];
        octets[15] = 1;
        octets
    }

    /// `socket()` a fresh handle.
    fn new_socket(engine: &mut IcedCpu, state: &mut WinApiState, family: u32, kind: u32) -> u64 {
        write_args(engine, [u64::from(family), u64::from(kind), 0, 0]);
        dispatch(engine, state, "socket")
    }

    /// `socket()` + `bind(127.0.0.1:0)` for a datagram socket.
    fn bind_udp_loopback(engine: &mut IcedCpu, state: &mut WinApiState) -> u64 {
        let handle = new_socket(engine, state, 2, 2);
        assert_ne!(handle, INVALID_SOCKET, "SOCK_DGRAM must be accepted");
        write_sockaddr_in(engine, SCRATCH, 0, [127, 0, 0, 1]);
        write_args(engine, [handle, SCRATCH, SOCKADDR_IN_SIZE, 0]);
        assert_eq!(dispatch(engine, state, "bind"), 0, "bind must succeed");
        handle
    }

    /// `getsockname` on a socket: the bound port and address octets.
    fn bound_port(engine: &mut IcedCpu, state: &mut WinApiState, handle: u64) -> (u16, [u8; 4]) {
        drop(write_u32(
            engine,
            SCRATCH_ALT,
            u32::try_from(SOCKADDR_STORAGE_SIZE).unwrap(),
        ));
        write_args(engine, [handle, SCRATCH, SCRATCH_ALT, 0]);
        assert_eq!(dispatch(engine, state, "getsockname"), 0, "getsockname");
        assert_eq!(
            read_u16(engine, SCRATCH).expect("family"),
            AF_INET,
            "getsockname reports AF_INET"
        );
        let port = read_u16(engine, SCRATCH + 2).expect("port").swap_bytes();
        let mut octets = [0_u8; 4];
        engine
            .mem_read(SCRATCH + 4, &mut octets)
            .expect("read address");
        (port, octets)
    }

    /// `sendto(socket, SCRATCH, len, 0, to, tolen)`.
    fn sendto(
        engine: &mut IcedCpu,
        state: &mut WinApiState,
        socket: u64,
        len: u64,
        to_va: u64,
        to_len: u64,
    ) -> u64 {
        write_args(engine, [socket, SCRATCH, len, 0]);
        write_stack_args(engine, &[to_va, to_len]);
        dispatch(engine, state, "sendto")
    }

    // --- socket() argument handling ---

    #[test]
    fn test_socket_accepts_datagram_and_ipv6() {
        let mut engine = test_engine();
        let mut state = test_state();
        let dgram = new_socket(&mut engine, &mut state, 2, 2);
        let dgram6 = new_socket(&mut engine, &mut state, 23, 2);
        let stream6 = new_socket(&mut engine, &mut state, 23, 1);
        for handle in [dgram, dgram6, stream6] {
            assert_ne!(handle, INVALID_SOCKET, "socket() must accept the pair");
        }
        assert!(dgram6 > dgram, "handles increase monotonically");
    }

    #[test]
    fn test_socket_rejects_unknown_family() {
        let mut engine = test_engine();
        let mut state = test_state();
        // AF_APPLETALK is a real family Winsock names and this lane cannot back.
        let handle = new_socket(&mut engine, &mut state, 16, 1);
        assert_eq!(handle, SOCKET_ERROR);
        assert_eq!(state.process.last_error, WSAEAFNOSUPPORT);
    }

    #[test]
    fn test_socket_rejects_unknown_type() {
        let mut engine = test_engine();
        let mut state = test_state();
        // SOCK_RAW (3) is not backed by any host object here.
        let handle = new_socket(&mut engine, &mut state, 2, 3);
        assert_eq!(handle, SOCKET_ERROR);
        assert_eq!(state.process.last_error, WSAESOCKTNOSUPPORT);
    }

    #[test]
    fn test_socket_rejects_mismatched_protocol() {
        let mut engine = test_engine();
        let mut state = test_state();
        // SOCK_DGRAM with IPPROTO_TCP: the type and the protocol disagree.
        write_args(&mut engine, [2, 2, u64::try_from(IPPROTO_TCP).unwrap(), 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "socket"), SOCKET_ERROR);
        assert_eq!(state.process.last_error, WSAEPROTONOSUPPORT);
    }

    // --- UDP transport ---

    #[test]
    fn test_udp_sendto_recvfrom_round_trip() {
        let mut engine = test_engine();
        let mut state = test_state();
        let receiver = bind_udp_loopback(&mut engine, &mut state);
        let (port, octets) = bound_port(&mut engine, &mut state, receiver);
        assert_eq!(octets, [127, 0, 0, 1], "bound to loopback");
        assert_ne!(port, 0, "bind(:0) must pick an ephemeral port");

        let sender = new_socket(&mut engine, &mut state, 2, 2);
        let payload = b"wie-udp";
        let payload_len = u64::try_from(payload.len()).unwrap();
        engine.mem_write(SCRATCH, payload).expect("write payload");
        write_sockaddr_in(&mut engine, SCRATCH_ALT, port, [127, 0, 0, 1]);
        assert_eq!(
            sendto(
                &mut engine,
                &mut state,
                sender,
                payload_len,
                SCRATCH_ALT,
                SOCKADDR_IN_SIZE
            ),
            payload_len,
            "sendto must report the datagram length"
        );

        // recvfrom on the bound receiver, asking for the source address.
        engine
            .mem_write(SCRATCH, &[0_u8; 16])
            .expect("clear buffer");
        drop(write_u32(
            &mut engine,
            SCRATCH_ALT + 64,
            u32::try_from(SOCKADDR_STORAGE_SIZE).unwrap(),
        ));
        write_args(&mut engine, [receiver, SCRATCH, payload_len, 0]);
        write_stack_args(&mut engine, &[SCRATCH_ALT, SCRATCH_ALT + 64]);
        let received = dispatch(&mut engine, &mut state, "recvfrom");
        assert_eq!(
            received, payload_len,
            "recvfrom reports the datagram length"
        );
        let mut echoed = vec![0_u8; payload.len()];
        engine.mem_read(SCRATCH, &mut echoed).expect("read payload");
        assert_eq!(echoed, payload, "payload must survive the round trip");
        assert_eq!(
            read_u16(&mut engine, SCRATCH_ALT).expect("source family"),
            AF_INET,
            "recvfrom must write the source sockaddr_in"
        );
        assert_eq!(
            read_u32(&mut engine, SCRATCH_ALT + 64).expect("fromlen"),
            u32::try_from(SOCKADDR_IN_SIZE).unwrap(),
            "recvfrom must report the address length"
        );
    }

    /// `WSASendTo` completes synchronously, so the overlapped query that
    /// follows it reports the datagram length — in `lpcbTransfer` and in the
    /// `OVERLAPPED` a real completion would have filled in.
    #[test]
    fn test_wsagetoverlappedresult_reports_the_last_transfer() {
        let mut engine = test_engine();
        let mut state = test_state();
        let receiver = bind_udp_loopback(&mut engine, &mut state);
        let (port, _octets) = bound_port(&mut engine, &mut state, receiver);
        let sender = new_socket(&mut engine, &mut state, 2, 2);

        // Guest layout: the payload at SCRATCH, then one WSABUF, the
        // destination sockaddr, the transferred cell, a 32-byte OVERLAPPED and
        // the flags cell.
        const WSABUF_VA: u64 = SCRATCH_ALT;
        const TO_VA: u64 = SCRATCH_ALT + 0x20;
        const TRANSFERRED_VA: u64 = SCRATCH_ALT + 0x60;
        const OVERLAPPED_VA: u64 = SCRATCH_ALT + 0x80;
        const FLAGS_VA: u64 = SCRATCH_ALT + 0xA8;

        let payload = b"wie-overlapped";
        let payload_len = u64::try_from(payload.len()).unwrap();
        engine.mem_write(SCRATCH, payload).expect("write payload");
        drop(write_u32(
            &mut engine,
            WSABUF_VA,
            u32::try_from(payload.len()).unwrap(),
        ));
        drop(write_u64(&mut engine, WSABUF_VA + 8, SCRATCH));
        write_sockaddr_in(&mut engine, TO_VA, port, [127, 0, 0, 1]);

        write_args(&mut engine, [sender, WSABUF_VA, 1, 0]);
        write_stack_args(&mut engine, &[0, TO_VA, SOCKADDR_IN_SIZE, OVERLAPPED_VA]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "wsasendto"),
            0,
            "WSASendTo reports success"
        );

        // WSAGetOverlappedResult(s, overlapped, &transferred, TRUE, &flags).
        write_args(&mut engine, [sender, OVERLAPPED_VA, TRANSFERRED_VA, 1]);
        write_stack_args(&mut engine, &[FLAGS_VA]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "wsagetoverlappedresult"),
            1,
            "a completed operation reports TRUE"
        );
        assert_eq!(
            read_u32(&mut engine, TRANSFERRED_VA).expect("transferred"),
            u32::try_from(payload.len()).unwrap(),
            "the byte count is the datagram length"
        );
        assert_eq!(read_u32(&mut engine, FLAGS_VA).expect("flags"), 0);
        assert_eq!(
            read_u64(&mut engine, OVERLAPPED_VA + 8).expect("InternalHigh"),
            payload_len,
            "OVERLAPPED::InternalHigh carries the same count"
        );
        assert_eq!(
            read_u64(&mut engine, OVERLAPPED_VA).expect("Internal"),
            0,
            "OVERLAPPED::Internal is STATUS_SUCCESS"
        );
    }

    /// The two documented failures: a socket that was never created, and a
    /// missing length cell.
    #[test]
    fn test_wsagetoverlappedresult_rejects_bad_arguments() {
        let mut engine = test_engine();
        let mut state = test_state();

        write_args(&mut engine, [0x3300, 0, SCRATCH, 0]);
        write_stack_args(&mut engine, &[0]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "wsagetoverlappedresult"),
            0,
            "an unknown socket reports FALSE"
        );
        assert_eq!(state.process.last_error, WSAENOTSOCK);

        let handle = new_socket(&mut engine, &mut state, 2, 2);
        write_args(&mut engine, [handle, 0, 0, 0]);
        write_stack_args(&mut engine, &[0]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "wsagetoverlappedresult"),
            0,
            "a null lpcbTransfer reports FALSE"
        );
        assert_eq!(state.process.last_error, WSAEFAULT);
    }

    #[test]
    fn test_select_parks_and_redelivers_a_datagram() {
        let mut engine = test_engine();
        let mut state = test_state();
        let receiver = bind_udp_loopback(&mut engine, &mut state);
        let (port, _) = bound_port(&mut engine, &mut state, receiver);
        let sender = new_socket(&mut engine, &mut state, 2, 2);
        engine.mem_write(SCRATCH, b"hi").expect("write payload");
        write_sockaddr_in(&mut engine, SCRATCH_ALT, port, [127, 0, 0, 1]);
        assert_eq!(
            sendto(
                &mut engine,
                &mut state,
                sender,
                2,
                SCRATCH_ALT,
                SOCKADDR_IN_SIZE
            ),
            2
        );

        // select(readfds = {receiver}, no write set, 60 s timeout).
        drop(write_u32(&mut engine, SCRATCH, 1));
        drop(write_u64(&mut engine, SCRATCH + FD_ARRAY_OFFSET, receiver));
        // The first datagram a process receives can cost seconds on macOS —
        // the packet filter classifies the binary before it lets loopback UDP
        // through, and the same exchange costs microseconds afterwards. The
        // assertion is about readiness, not latency, so the budget is far
        // above that one-time cost instead of racing it.
        drop(write_u32(&mut engine, SCRATCH_ALT, 60)); // tv_sec
        drop(write_u32(&mut engine, SCRATCH_ALT + 4, 0)); // tv_usec
        write_args(&mut engine, [0, SCRATCH, 0, 0]);
        write_stack_args(&mut engine, &[SCRATCH_ALT]);
        let ready = dispatch(&mut engine, &mut state, "select");
        assert_eq!(ready, 1, "select must report the receiver readable");
        assert_eq!(
            read_u32(&mut engine, SCRATCH).expect("count"),
            1,
            "the ready fd_set keeps the receiver"
        );
        assert_eq!(
            read_u64(&mut engine, SCRATCH + FD_ARRAY_OFFSET).expect("fd"),
            receiver,
            "the parked socket stays in the set"
        );

        // The probe consumed the datagram off the socket, so this proves the
        // pre-fetch queue redelivers it instead of losing it.
        engine.mem_write(SCRATCH, &[0_u8; 2]).expect("clear buffer");
        write_args(&mut engine, [receiver, SCRATCH, 2, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "recv"), 2);
        let mut echoed = [0_u8; 2];
        engine.mem_read(SCRATCH, &mut echoed).expect("read payload");
        assert_eq!(&echoed, b"hi", "the parked datagram must be redelivered");
    }

    /// Run a call that has to park, and hand out what the runtime would sleep on.
    fn park(engine: &mut IcedCpu, state: &mut WinApiState, name: &str) -> crate::pthread::PtPark {
        let error = dispatch_once(engine, state, name).expect_err("nothing is ready");
        assert!(parked(&error), "{error:#}");
        let tid = state.current_tid();
        state.pthread().parks.remove(&tid).expect("a park")
    }

    fn woken(park: &crate::pthread::PtPark) -> bool {
        eventually(|| park.queue.observe() != park.observed)
    }

    /// `select`, `accept` and `recv` wait outside the handler, so another thread
    /// can make calls meanwhile: here, the one that ends the wait.
    #[test]
    fn blocking_calls_park_until_their_socket_is_ready_or_closed() {
        let mut engine = test_engine();
        let mut state = test_state();
        let (engine, state) = (&mut engine, &mut state);
        let listener = new_socket(engine, state, 2, 1);
        write_sockaddr_in(engine, SCRATCH, 0, [127, 0, 0, 1]);
        write_args(engine, [listener, SCRATCH, SOCKADDR_IN_SIZE, 0]);
        assert_eq!(dispatch(engine, state, "bind"), 0);
        let (port, _) = bound_port(engine, state, listener);

        let select = |engine: &mut IcedCpu| {
            drop(write_u32(engine, SCRATCH, 1));
            drop(write_u64(engine, SCRATCH + FD_ARRAY_OFFSET, listener));
            write_args(engine, [0, SCRATCH, 0, 0]);
            write_stack_args(engine, &[0]);
        };
        select(engine);
        let wait = park(engine, state, "select");
        assert_eq!(wait.deadline, None, "no timeout");
        assert_eq!(wait.queue.observe(), wait.observed, "nobody connected");
        let mut peer = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        assert!(woken(&wait), "the connection ends the wait");
        for _ in 0..2 {
            select(engine);
            let ready = dispatch_once(engine, state, "select").expect("ready");
            assert_eq!(ready, 1, "and stays there until it is accepted");
        }

        write_args(engine, [listener, 0, 0, 0]);
        let stream = dispatch_once(engine, state, "accept").expect("accepts it");
        assert_ne!(stream, INVALID_SOCKET);
        let first = park(engine, state, "accept");

        write_args(engine, [stream, SCRATCH, 8, 0]);
        let wait = park(engine, state, "recv");
        peer.write_all(b"hi").expect("send");
        assert!(woken(&wait), "the bytes end the wait");
        let waiting = |engine: &mut IcedCpu, state: &mut WinApiState| {
            write_args(engine, [stream, u64::from(FIONREAD), SCRATCH + 64, 0]);
            assert_eq!(dispatch(engine, state, "ioctlsocket"), 0);
            read_u32(engine, SCRATCH + 64).expect("the count")
        };
        let stack = engine.read_rsp().expect("rsp");
        assert_eq!(waiting(engine, state), 2);
        engine.write_rsp(stack).expect("rsp");
        write_args(engine, [stream, SCRATCH, 8, 0]);
        assert_eq!(dispatch_once(engine, state, "recv").expect("reads"), 2);
        let stack = engine.read_rsp().expect("rsp");
        assert_eq!(waiting(engine, state), 0);
        engine.write_rsp(stack).expect("rsp");
        write_args(engine, [stream, SCRATCH, 8, 0]);

        let wait = park(engine, state, "recv");
        // Another thread's call: this one's stack stays as it is.
        let stack = engine.read_rsp().expect("rsp");
        write_args(engine, [stream, 0, 0, 0]);
        assert_eq!(dispatch(engine, state, "closesocket"), 0);
        engine.write_rsp(stack).expect("rsp");
        assert!(woken(&wait), "closing the socket ends the wait");
        assert_eq!(first.queue.observe(), first.observed, "of that one only");
        write_args(engine, [stream, SCRATCH, 8, 0]);
        let closed = dispatch_once(engine, state, "recv").expect("answers");
        assert_eq!(
            (closed, state.process.last_error),
            (SOCKET_ERROR, WSAENOTSOCK)
        );
        assert!(state.ws2().waits.is_empty());
    }

    /// `SO_RCVTIMEO` counts from the call, not from each look.
    #[test]
    fn a_blocking_receive_gives_up_after_its_timeout() {
        const TIMEOUT: Duration = Duration::from_millis(30);
        let mut engine = test_engine();
        let mut state = test_state();
        let socket = bind_udp_loopback(&mut engine, &mut state);
        let Some(HostSocket::Udp(host)) = state.ws2().sockets.get(&socket) else {
            panic!("a bound datagram socket");
        };
        host.set_read_timeout(Some(TIMEOUT)).expect("timeout");
        write_args(&mut engine, [socket, SCRATCH, 8, 0]);
        let started = Instant::now();
        assert_eq!(dispatch(&mut engine, &mut state, "recv"), SOCKET_ERROR);
        assert!(started.elapsed() >= TIMEOUT);
        assert_eq!(state.process.last_error, WSAETIMEDOUT);
        assert!(state.ws2().waits.is_empty());
    }

    #[test]
    fn test_select_with_zero_timeout_is_a_pure_poll() {
        let mut engine = test_engine();
        let mut state = test_state();
        let receiver = bind_udp_loopback(&mut engine, &mut state);
        drop(write_u32(&mut engine, SCRATCH, 1));
        drop(write_u64(&mut engine, SCRATCH + FD_ARRAY_OFFSET, receiver));
        drop(write_u32(&mut engine, SCRATCH_ALT, 0));
        drop(write_u32(&mut engine, SCRATCH_ALT + 4, 0));
        write_args(&mut engine, [0, SCRATCH, 0, 0]);
        write_stack_args(&mut engine, &[SCRATCH_ALT]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "select"),
            0,
            "nothing queued, zero timeout: no ready socket"
        );
        assert_eq!(
            read_u32(&mut engine, SCRATCH).expect("count"),
            0,
            "the result set is emptied"
        );
    }

    #[test]
    fn test_wsapoll_reports_readiness_and_invalid_descriptors() {
        let mut engine = test_engine();
        let mut state = test_state();
        let receiver = bind_udp_loopback(&mut engine, &mut state);
        let (port, _) = bound_port(&mut engine, &mut state, receiver);
        let sender = new_socket(&mut engine, &mut state, 2, 2);
        engine.mem_write(SCRATCH, b"x").expect("write payload");
        write_sockaddr_in(&mut engine, SCRATCH_ALT, port, [127, 0, 0, 1]);
        assert_eq!(
            sendto(
                &mut engine,
                &mut state,
                sender,
                1,
                SCRATCH_ALT,
                SOCKADDR_IN_SIZE
            ),
            1
        );

        // The invalid descriptor is polled on its own: `POLLNVAL` is immediate,
        // so a poll that also watched the receiver would return before the
        // datagram landed and report a single ready row.
        let rows = SCRATCH;
        let unknown = 0x5099_9999_u64;
        drop(write_u64(&mut engine, rows, unknown));
        drop(write_u16(&mut engine, rows + 8, POLLRDNORM));
        drop(write_u16(&mut engine, rows + 10, 0));
        write_args(&mut engine, [rows, 1, 0, 0]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "wsapoll"),
            1,
            "an unknown SOCKET is ready with an error"
        );
        assert_eq!(
            read_u16(&mut engine, rows + 10).expect("revents"),
            POLLNVAL,
            "an unknown SOCKET reports POLLNVAL"
        );

        // Then the receiver alone, with the same 60 s budget `select` uses: the
        // datagram is already sent, but the first one a process receives can
        // cost seconds while the host packet filter classifies the binary.
        drop(write_u64(&mut engine, rows, receiver));
        drop(write_u16(&mut engine, rows + 8, POLLRDNORM));
        drop(write_u16(&mut engine, rows + 10, 0));
        write_args(&mut engine, [rows, 1, 60_000, 0]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "wsapoll"),
            1,
            "the receiver must be reported once the datagram lands"
        );
        assert_eq!(
            read_u16(&mut engine, rows + 10).expect("revents"),
            POLLRDNORM,
            "a queued datagram reports POLLRDNORM"
        );
    }

    // --- socket options ---

    /// `SO_REUSEADDR` and its complement `SO_EXCLUSIVEADDRUSE`, a negative `int`.
    const ADDRESS_OPTIONS: [i32; 2] = [0x0004, !0x0004];

    /// `setsockopt(socket, SOL_SOCKET, option, SCRATCH, 4)` with `1` in the
    /// value slot.
    fn set_flag(engine: &mut IcedCpu, state: &mut WinApiState, socket: u64, option: i32) -> u64 {
        drop(write_u32(engine, SCRATCH, 1));
        write_args(
            engine,
            [
                socket,
                u64::from(SOL_SOCKET as u32),
                u64::from(option as u32),
                SCRATCH,
            ],
        );
        write_stack_args(engine, &[4]);
        dispatch(engine, state, "setsockopt")
    }

    #[test]
    fn test_setsockopt_round_trips_through_getsockopt() {
        let mut engine = test_engine();
        let mut state = test_state();
        for option in ADDRESS_OPTIONS {
            let handle = new_socket(&mut engine, &mut state, 2, 1);
            assert_eq!(set_flag(&mut engine, &mut state, handle, option), 0);

            drop(write_u32(&mut engine, SCRATCH_ALT, 4));
            drop(write_u32(&mut engine, SCRATCH, 0));
            write_args(
                &mut engine,
                [
                    handle,
                    u64::from(SOL_SOCKET as u32),
                    u64::from(option as u32),
                    SCRATCH,
                ],
            );
            write_stack_args(&mut engine, &[SCRATCH_ALT]);
            assert_eq!(dispatch(&mut engine, &mut state, "getsockopt"), 0);
            assert_eq!(
                read_u32(&mut engine, SCRATCH).expect("option value"),
                1,
                "getsockopt must report what setsockopt stored"
            );
            assert_eq!(
                read_u32(&mut engine, SCRATCH_ALT).expect("option length"),
                4,
                "the reported length is the stored value's"
            );
        }
    }

    #[test]
    fn test_getsockopt_defaults_are_type_and_zero_error() {
        let mut engine = test_engine();
        let mut state = test_state();
        let handle = new_socket(&mut engine, &mut state, 2, 2);
        drop(write_u32(&mut engine, SCRATCH_ALT, 4));
        write_args(
            &mut engine,
            [
                handle,
                u64::from(SOL_SOCKET as u32),
                u64::try_from(SO_TYPE).unwrap(),
                SCRATCH,
            ],
        );
        write_stack_args(&mut engine, &[SCRATCH_ALT]);
        assert_eq!(dispatch(&mut engine, &mut state, "getsockopt"), 0);
        assert_eq!(
            read_u32(&mut engine, SCRATCH).expect("SO_TYPE"),
            u32::try_from(SOCK_DGRAM).unwrap(),
            "SO_TYPE reports SOCK_DGRAM"
        );

        // SO_ERROR is 0 — nothing is ever pending in this lane.
        drop(write_u32(&mut engine, SCRATCH_ALT, 4));
        drop(write_u32(&mut engine, SCRATCH, 0xffff_ffff));
        write_args(
            &mut engine,
            [
                handle,
                u64::from(SOL_SOCKET as u32),
                // SO_ERROR, which this lane always reports as 0.
                0x1007,
                SCRATCH,
            ],
        );
        write_stack_args(&mut engine, &[SCRATCH_ALT]);
        assert_eq!(dispatch(&mut engine, &mut state, "getsockopt"), 0);
        assert_eq!(
            read_u32(&mut engine, SCRATCH).expect("SO_ERROR"),
            0,
            "SO_ERROR is never pending"
        );
    }

    #[test]
    fn test_getsockopt_rejects_a_short_buffer() {
        let mut engine = test_engine();
        let mut state = test_state();
        let handle = new_socket(&mut engine, &mut state, 2, 1);
        drop(write_u32(&mut engine, SCRATCH_ALT, 2));
        write_args(
            &mut engine,
            [handle, u64::from(SOL_SOCKET as u32), 0x0004, SCRATCH],
        );
        write_stack_args(&mut engine, &[SCRATCH_ALT]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "getsockopt"),
            SOCKET_ERROR
        );
        assert_eq!(state.process.last_error, WSAEFAULT);
        assert_eq!(
            read_u32(&mut engine, SCRATCH_ALT).expect("required length"),
            4,
            "the required length is still reported"
        );
    }

    // --- IPv6 transport ---

    #[test]
    fn test_ipv6_tcp_loopback_round_trip() {
        let mut engine = test_engine();
        let mut state = test_state();
        let listener = new_socket(&mut engine, &mut state, 23, 1);
        let loopback = loopback_v6();
        write_sockaddr_in6(&mut engine, SCRATCH, 0, loopback);
        write_args(&mut engine, [listener, SCRATCH, SOCKADDR_IN6_SIZE, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "bind"), 0, "bind ::1");

        drop(write_u32(
            &mut engine,
            SCRATCH_ALT,
            u32::try_from(SOCKADDR_STORAGE_SIZE).unwrap(),
        ));
        write_args(&mut engine, [listener, SCRATCH, SCRATCH_ALT, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "getsockname"), 0);
        assert_eq!(
            read_u16(&mut engine, SCRATCH).expect("family"),
            AF_INET6,
            "getsockname reports AF_INET6"
        );
        assert_eq!(
            read_u32(&mut engine, SCRATCH_ALT).expect("namelen"),
            u32::try_from(SOCKADDR_IN6_SIZE).unwrap(),
            "sockaddr_in6 is 28 bytes"
        );
        let port = read_u16(&mut engine, SCRATCH + 2)
            .expect("port")
            .swap_bytes();
        assert_ne!(port, 0, "bind(::1:0) picks an ephemeral port");

        // `connect` completes the handshake at the kernel level on loopback, so
        // `accept` then has a connection waiting.
        let client = new_socket(&mut engine, &mut state, 23, 1);
        write_sockaddr_in6(&mut engine, SCRATCH, port, loopback);
        write_args(&mut engine, [client, SCRATCH, SOCKADDR_IN6_SIZE, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "connect"), 0, "connect");

        drop(write_u32(
            &mut engine,
            SCRATCH_ALT,
            u32::try_from(SOCKADDR_STORAGE_SIZE).unwrap(),
        ));
        write_args(&mut engine, [listener, SCRATCH, SCRATCH_ALT, 0]);
        let accepted = dispatch(&mut engine, &mut state, "accept");
        assert_ne!(accepted, INVALID_SOCKET, "accept must yield a handle");
        assert_eq!(
            read_u16(&mut engine, SCRATCH).expect("peer family"),
            AF_INET6,
            "accept reports an AF_INET6 peer"
        );

        engine.mem_write(SCRATCH, b"v6").expect("write payload");
        write_args(&mut engine, [client, SCRATCH, 2, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "send"), 2, "send on v6");
        engine.mem_write(SCRATCH, &[0_u8; 2]).expect("clear");
        write_args(&mut engine, [accepted, SCRATCH, 2, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "recv"), 2, "recv on v6");
        let mut echoed = [0_u8; 2];
        engine.mem_read(SCRATCH, &mut echoed).expect("read payload");
        assert_eq!(&echoed, b"v6", "the IPv6 stream carries the payload");
    }

    // --- WSAEventSelect and non-blocking connect ---

    /// A fresh manual-reset event, as `WSACreateEvent` makes one.
    fn new_event(engine: &mut IcedCpu, state: &mut WinApiState) -> u64 {
        write_args(engine, [0, 0, 0, 0]);
        dispatch(engine, state, "wsacreateevent")
    }

    /// Whether the event `handle` is signalled right now.
    fn event_signaled(state: &WinApiState, handle: u64) -> bool {
        matches!(
            state.kernel.sync.object(handle),
            Some(crate::sync_obj::KernelObject::Event(event)) if event.is_signaled()
        )
    }

    /// A listening loopback stream socket, and the ephemeral port it got.
    fn loopback_listener(engine: &mut IcedCpu, state: &mut WinApiState) -> (u64, u16) {
        let listener = new_socket(engine, state, 2, 1);
        assert_ne!(listener, INVALID_SOCKET, "SOCK_STREAM must be accepted");
        write_sockaddr_in(engine, SCRATCH, 0, [127, 0, 0, 1]);
        write_args(engine, [listener, SCRATCH, SOCKADDR_IN_SIZE, 0]);
        assert_eq!(dispatch(engine, state, "bind"), 0, "bind loopback");
        let (port, _) = bound_port(engine, state, listener);
        assert_ne!(port, 0, "bind(127.0.0.1:0) picks an ephemeral port");
        (listener, port)
    }

    /// `connect(socket, 127.0.0.1:port)`.
    fn connect_loopback(
        engine: &mut IcedCpu,
        state: &mut WinApiState,
        socket: u64,
        port: u16,
    ) -> u64 {
        write_sockaddr_in(engine, SCRATCH, port, [127, 0, 0, 1]);
        write_args(engine, [socket, SCRATCH, SOCKADDR_IN_SIZE, 0]);
        dispatch(engine, state, "connect")
    }

    /// `WSAEnumNetworkEvents(socket, event, &events)`: the `lNetworkEvents` mask
    /// it reported, leaving `iErrorCode` at `SCRATCH_ALT + 4`.
    fn enum_network_events(
        engine: &mut IcedCpu,
        state: &mut WinApiState,
        socket: u64,
        event: u64,
    ) -> u64 {
        write_args(engine, [socket, event, SCRATCH_ALT, 0]);
        let result = dispatch(engine, state, "wsaenumnetworkevents");
        assert_eq!(result, 0, "WSAEnumNetworkEvents must succeed");
        u64::from(read_u32(engine, SCRATCH_ALT).expect("lNetworkEvents"))
    }

    /// `getsockopt(socket, SOL_SOCKET, SO_ERROR, ...)` — the value Windows
    /// reports and clears.
    fn socket_error(engine: &mut IcedCpu, state: &mut WinApiState, socket: u64) -> u32 {
        drop(write_u32(engine, SCRATCH + 64, 4));
        write_args(
            engine,
            [
                socket,
                u64::try_from(SOL_SOCKET).expect("SOL_SOCKET fits"),
                u64::try_from(SO_ERROR).expect("SO_ERROR fits"),
                SCRATCH,
            ],
        );
        write_stack_args(engine, &[SCRATCH + 64]);
        assert_eq!(
            dispatch(engine, state, "getsockopt"),
            0,
            "getsockopt(SO_ERROR)"
        );
        read_u32(engine, SCRATCH).expect("SO_ERROR value")
    }

    #[test]
    fn test_non_blocking_connect_reports_pending_then_fd_connect() {
        let mut engine = test_engine();
        let mut state = test_state();
        let (_listener, port) = loopback_listener(&mut engine, &mut state);
        let event = new_event(&mut engine, &mut state);
        let client = new_socket(&mut engine, &mut state, 2, 1);

        // WSAEventSelect associates the event and switches to non-blocking.
        write_args(&mut engine, [client, event, 0x10, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "wsaeventselect"), 0);

        assert_eq!(
            connect_loopback(&mut engine, &mut state, client, port),
            SOCKET_ERROR,
            "MSDN: a non-blocking connect never returns 0"
        );
        assert_eq!(state.process.last_error, WSAEWOULDBLOCK);
        assert!(
            eventually(|| event_signaled(&state, event)),
            "FD_CONNECT signals the associated event with no further call"
        );

        assert_eq!(
            enum_network_events(&mut engine, &mut state, client, event),
            u64::from(0x10_u32),
            "the enumeration reports FD_CONNECT"
        );
        assert_eq!(
            read_u32(&mut engine, SCRATCH_ALT + 4 + 4 * 4).expect("iErrorCode[FD_CONNECT_BIT]"),
            0,
            "a connection that completed reports no error"
        );
        assert!(
            !event_signaled(&state, event),
            "the enumeration resets the event"
        );
        assert_eq!(
            enum_network_events(&mut engine, &mut state, client, event),
            0,
            "and the event is only reported once"
        );
        assert_eq!(
            socket_error(&mut engine, &mut state, client),
            0,
            "SO_ERROR reports the settled connect as no error"
        );
        assert_eq!(
            socket_error(&mut engine, &mut state, client),
            0,
            "SO_ERROR clears on read"
        );
    }

    /// The mode is set before `bind` makes the host socket, as Chromium does.
    #[test]
    fn test_accept_does_not_wait_on_a_nonblocking_listener() {
        let mut engine = test_engine();
        let mut state = test_state();
        let handle = new_socket(&mut engine, &mut state, 2, 1);
        let event = new_event(&mut engine, &mut state);
        write_args(&mut engine, [handle, event, 1 << FD_ACCEPT_BIT, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "wsaeventselect"), 0);
        let listener = TcpListener::bind("127.0.0.1:0").expect("host listener");
        let address = listener.local_addr().expect("listener address");
        drop(
            state
                .ws2()
                .sockets
                .insert(handle, HostSocket::TcpListener(listener)),
        );
        write_args(&mut engine, [handle, 0, 0, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "accept"), INVALID_SOCKET);
        assert_eq!(state.process.last_error, WSAEWOULDBLOCK);

        // The host may queue the connection a moment after `connect` returns.
        let _peer = TcpStream::connect(address).expect("host connect");
        assert!(eventually(|| {
            write_args(&mut engine, [handle, 0, 0, 0]);
            dispatch(&mut engine, &mut state, "accept") != INVALID_SOCKET
        }));
    }

    /// `WSAAsyncSelect`: the event arrives as a window message.
    #[test]
    fn test_async_select_posts_a_message_for_arriving_data() {
        const MESSAGE: u32 = 0x0401;
        let mut engine = test_engine();
        let mut state = test_state();
        let listener = TcpListener::bind("127.0.0.1:0").expect("host listener");
        let address = listener.local_addr().expect("listener address");
        let stream = TcpStream::connect(address).expect("host connect");
        let (mut peer, _) = listener.accept().expect("host accept");
        let client = state.ws2().insert_socket(HostSocket::TcpStream(stream));
        let mask = 1_u64 << FD_READ_BIT;
        write_args(&mut engine, [client, 0x55, u64::from(MESSAGE), mask]);
        assert_eq!(dispatch(&mut engine, &mut state, "wsaasyncselect"), 0);

        peer.write_all(b"data").expect("host write");
        let queue = Arc::clone(&state.message_queue);
        assert!(eventually(|| {
            let queue = queue.lock().expect("the queue");
            queue
                .queues
                .messages(queue.primary_tid)
                .iter()
                .any(|posted| {
                    (
                        posted.window_handle.as_u64(),
                        posted.message,
                        posted.word_parameter,
                    ) == (0x55, MESSAGE, client)
                        && posted.long_parameter == mask
                })
        }));
    }

    #[test]
    fn test_selected_events_follow_the_host_socket() {
        let mut engine = test_engine();
        let mut state = test_state();
        let listener = TcpListener::bind("127.0.0.1:0").expect("host listener");
        let address = listener.local_addr().expect("listener address");
        let stream = TcpStream::connect(address).expect("host connect");
        let (mut peer, _) = listener.accept().expect("host accept");
        let client = state.ws2().insert_socket(HostSocket::TcpStream(stream));
        let event = new_event(&mut engine, &mut state);
        let (fd_read, fd_close) = (1_u64 << FD_READ_BIT, 1_u64 << FD_CLOSE_BIT);

        write_args(&mut engine, [client, event, fd_read | fd_close, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "wsaeventselect"), 0);
        write_args(&mut engine, [client, SCRATCH, 4, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "recv"), SOCKET_ERROR);
        assert_eq!(state.process.last_error, WSAEWOULDBLOCK);
        assert!(!event_signaled(&state, event), "nothing has arrived yet");

        peer.write_all(b"data").expect("host write");
        assert!(
            eventually(|| event_signaled(&state, event)),
            "arriving data signals the event with no Winsock call"
        );
        assert_eq!(
            enum_network_events(&mut engine, &mut state, client, event),
            fd_read
        );

        write_args(&mut engine, [client, SCRATCH, 2, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "recv"), 2);
        assert!(
            eventually(|| event_signaled(&state, event)),
            "a recv that leaves data behind reports FD_READ again"
        );
        write_args(&mut engine, [client, SCRATCH, 4, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "recv"), 2);
        let _read = enum_network_events(&mut engine, &mut state, client, event);

        drop(peer);
        assert!(
            eventually(|| event_signaled(&state, event)),
            "the peer closing signals the event"
        );
        assert_ne!(
            enum_network_events(&mut engine, &mut state, client, event) & fd_close,
            0
        );
    }

    #[test]
    fn test_non_blocking_connect_refusal_arrives_through_fd_connect() {
        let mut engine = test_engine();
        let mut state = test_state();
        // A port nothing listens on: bind it, note it, then close the listener.
        let (listener, port) = loopback_listener(&mut engine, &mut state);
        write_args(&mut engine, [listener, 0, 0, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "closesocket"), 0);

        let event = new_event(&mut engine, &mut state);
        let client = new_socket(&mut engine, &mut state, 2, 1);
        write_args(&mut engine, [client, event, 0x10, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "wsaeventselect"), 0);

        assert_eq!(
            connect_loopback(&mut engine, &mut state, client, port),
            SOCKET_ERROR,
            "a refused attempt is pending first, not a failure of the call"
        );
        assert_eq!(state.process.last_error, WSAEWOULDBLOCK);
        assert!(eventually(|| event_signaled(&state, event)));
        assert_eq!(
            enum_network_events(&mut engine, &mut state, client, event),
            u64::from(0x10_u32)
        );
        assert_eq!(
            read_u32(&mut engine, SCRATCH_ALT + 4 + 4 * 4).expect("iErrorCode[FD_CONNECT_BIT]"),
            WSAECONNREFUSED,
            "the refusal arrives through FD_CONNECT, as on Windows"
        );
        // select(NULL, NULL, exceptfds = {client}, no timeout) says so too.
        drop(write_u32(&mut engine, SCRATCH, 1));
        drop(write_u64(&mut engine, SCRATCH + FD_ARRAY_OFFSET, client));
        write_args(&mut engine, [0, 0, 0, SCRATCH]);
        write_stack_args(&mut engine, &[0]);
        assert_eq!(dispatch(&mut engine, &mut state, "select"), 1);
        assert_eq!(
            socket_error(&mut engine, &mut state, client),
            WSAECONNREFUSED
        );
        assert_eq!(
            socket_error(&mut engine, &mut state, client),
            0,
            "the second read has nothing pending"
        );
    }

    #[test]
    fn test_blocking_connect_still_completes_in_the_call() {
        let mut engine = test_engine();
        let mut state = test_state();
        let (_listener, port) = loopback_listener(&mut engine, &mut state);
        let client = new_socket(&mut engine, &mut state, 2, 1);
        assert_eq!(
            connect_loopback(&mut engine, &mut state, client, port),
            0,
            "a blocking connect reports the established connection"
        );
    }

    #[test]
    fn test_fionbio_alone_makes_connect_pending() {
        let mut engine = test_engine();
        let mut state = test_state();
        let (_listener, port) = loopback_listener(&mut engine, &mut state);
        let client = new_socket(&mut engine, &mut state, 2, 1);
        drop(write_u32(&mut engine, SCRATCH, 1));
        write_args(&mut engine, [client, u64::from(FIONBIO_32), SCRATCH, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "ioctlsocket"), 0);
        assert_eq!(
            connect_loopback(&mut engine, &mut state, client, port),
            SOCKET_ERROR
        );
        assert_eq!(
            state.process.last_error, WSAEWOULDBLOCK,
            "the non-blocking flag alone defers the connect"
        );
        assert!(
            eventually(|| {
                settle_connects(&mut engine, &mut state);
                state.ws2().connects.is_empty()
            }),
            "the attempt settles with no event to signal"
        );
        assert_eq!(
            socket_error(&mut engine, &mut state, client),
            0,
            "and its outcome waits in SO_ERROR"
        );
    }

    #[test]
    fn test_a_blocking_connect_parks_instead_of_holding_the_process() {
        let mut engine = test_engine();
        let mut state = test_state();
        let (_listener, port) = loopback_listener(&mut engine, &mut state);
        let client = new_socket(&mut engine, &mut state, 2, 1);
        let tid = state.current_tid();
        let release = held_connect(&mut state, client, Some(tid), None, port);

        write_sockaddr_in(&mut engine, SCRATCH, port, [127, 0, 0, 1]);
        write_args(&mut engine, [client, SCRATCH, SOCKADDR_IN_SIZE, 0]);
        let error = dispatch_once(&mut engine, &mut state, "connect")
            .expect_err("the host has not answered yet");
        assert!(parked(&error), "the thread waits outside the handler");
        assert!(state.pthread().parks.contains_key(&tid));

        release.send(()).expect("the attempt is still held");
        write_args(&mut engine, [client, SCRATCH, SOCKADDR_IN_SIZE, 0]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "connect"),
            0,
            "the re-entered call reports its own connection"
        );
        assert_eq!(
            connect_loopback(&mut engine, &mut state, client, port),
            SOCKET_ERROR
        );
        assert_eq!(state.process.last_error, WSAEISCONN);
    }

    /// The socket pair Firefox wakes its network thread with: it sends on the
    /// connecting end as soon as `accept` returned.
    #[test]
    fn both_ends_of_an_accepted_connection_are_connected() {
        let mut engine = test_engine();
        let mut state = test_state();
        let (listener, port) = loopback_listener(&mut engine, &mut state);
        let client = new_socket(&mut engine, &mut state, 2, 1);
        for socket in [listener, client] {
            state.ws2().set_nonblocking(socket, true);
        }
        let release = held_connect(&mut state, client, None, None, port);
        // The host has a connection for the listener already.
        let _arrived = TcpStream::connect(("127.0.0.1", port)).expect("host connect");
        assert!(eventually(|| state.ws2().is_readable(listener)));

        write_args(&mut engine, [listener, 0, 0, 0]);
        let error = dispatch_once(&mut engine, &mut state, "accept")
            .expect_err("the other end does not know yet");
        assert!(parked(&error));
        release.send(()).expect("the attempt is still held");
        write_args(&mut engine, [listener, 0, 0, 0]);
        assert_ne!(dispatch(&mut engine, &mut state, "accept"), INVALID_SOCKET);
        write_args(&mut engine, [client, SCRATCH, 1, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "send"), 1);
    }

    #[test]
    fn test_a_pending_connect_reports_nothing_until_it_settles() {
        let mut engine = test_engine();
        let mut state = test_state();
        let (_listener, port) = loopback_listener(&mut engine, &mut state);
        let event = new_event(&mut engine, &mut state);
        let client = new_socket(&mut engine, &mut state, 2, 1);
        write_args(&mut engine, [client, event, 0x10, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "wsaeventselect"), 0);
        let release = held_connect(&mut state, client, None, Some(event), port);

        assert_eq!(
            connect_loopback(&mut engine, &mut state, client, port),
            SOCKET_ERROR
        );
        assert_eq!(state.process.last_error, WSAEALREADY);
        assert_eq!(
            enum_network_events(&mut engine, &mut state, client, event),
            0
        );

        release.send(()).expect("the attempt is still held");
        assert!(eventually(|| event_signaled(&state, event)));
        assert_eq!(
            enum_network_events(&mut engine, &mut state, client, event),
            u64::from(0x10_u32)
        );
        assert!(
            !event_signaled(&state, event),
            "one attempt signals once, or the guest enumerates an empty record"
        );
    }

    #[test]
    fn test_a_closed_socket_drops_its_pending_connect() {
        let mut engine = test_engine();
        let mut state = test_state();
        let (_listener, port) = loopback_listener(&mut engine, &mut state);
        let event = new_event(&mut engine, &mut state);
        let client = new_socket(&mut engine, &mut state, 2, 1);
        let release = held_connect(&mut state, client, None, Some(event), port);
        let attempt = Arc::clone(state.ws2().connects.get(&client).expect("attempt"));

        write_args(&mut engine, [client, 0, 0, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "closesocket"), 0);
        release.send(()).expect("the attempt is still held");
        assert!(eventually(|| attempt.take_settled().is_some()));
        assert!(
            !event_signaled(&state, event),
            "the guest may have given the event to another socket"
        );
    }

    #[test]
    fn test_wsa_event_select_with_an_empty_mask_restores_blocking_mode() {
        let mut engine = test_engine();
        let mut state = test_state();
        let (_listener, port) = loopback_listener(&mut engine, &mut state);
        let event = new_event(&mut engine, &mut state);
        let client = new_socket(&mut engine, &mut state, 2, 1);
        write_args(&mut engine, [client, event, 0x10, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "wsaeventselect"), 0);
        write_args(&mut engine, [client, 0, 0, 0]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "wsaeventselect"),
            0,
            "an empty event mask is the documented way to undo the call"
        );
        assert_eq!(
            connect_loopback(&mut engine, &mut state, client, port),
            0,
            "the socket is blocking again"
        );
        write_args(&mut engine, [client, event, SCRATCH_ALT, 0]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "wsaenumnetworkevents"),
            SOCKET_ERROR
        );
        assert_eq!(
            state.process.last_error, WSAEINVAL,
            "no association left to enumerate"
        );
    }

    #[test]
    fn test_wsa_event_select_rejects_an_unknown_socket_or_event() {
        let mut engine = test_engine();
        let mut state = test_state();
        let event = new_event(&mut engine, &mut state);
        write_args(&mut engine, [0xdead_0000, event, 0x10, 0]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "wsaeventselect"),
            SOCKET_ERROR
        );
        assert_eq!(state.process.last_error, WSAENOTSOCK);
        let client = new_socket(&mut engine, &mut state, 2, 1);
        write_args(&mut engine, [client, 0xdead_0001, 0x10, 0]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "wsaeventselect"),
            SOCKET_ERROR,
            "a handle that is not an event is WSAENOTSOCK"
        );
        assert_eq!(state.process.last_error, WSAENOTSOCK);
    }

    // --- sockaddr layouts ---

    #[test]
    fn test_read_guest_sockaddr_reads_both_families() {
        let mut engine = test_engine();
        write_sockaddr_in(&mut engine, SCRATCH, 8080, [10, 0, 0, 7]);
        let parsed = self::read_guest_sockaddr(&mut engine, SCRATCH, SOCKADDR_IN_SIZE)
            .expect("read v4")
            .expect("v4 family");
        assert_eq!(parsed.port(), 8080, "the wire port is network order");
        assert_eq!(parsed.ip().to_string(), "10.0.0.7");
        assert_eq!(parsed.length(), SOCKADDR_IN_SIZE);

        write_sockaddr_in6(&mut engine, SCRATCH_ALT, 443, loopback_v6());
        let parsed = self::read_guest_sockaddr(&mut engine, SCRATCH_ALT, SOCKADDR_IN6_SIZE)
            .expect("read v6")
            .expect("v6 family");
        assert_eq!(parsed.port(), 443);
        assert_eq!(parsed.ip().to_string(), "::1");
        assert_eq!(parsed.length(), SOCKADDR_IN6_SIZE);
    }

    #[test]
    fn test_read_guest_sockaddr_rejects_short_and_unknown() {
        let mut engine = test_engine();
        write_sockaddr_in(&mut engine, SCRATCH, 80, [1, 2, 3, 4]);
        assert!(
            self::read_guest_sockaddr(&mut engine, SCRATCH, 8)
                .expect("read")
                .is_none(),
            "a buffer shorter than sockaddr_in is rejected"
        );
        // AF_INET6 needs 28 bytes, so a 16-byte window is not enough.
        write_sockaddr_in6(&mut engine, SCRATCH_ALT, 80, [0_u8; 16]);
        assert!(
            self::read_guest_sockaddr(&mut engine, SCRATCH_ALT, SOCKADDR_IN_SIZE)
                .expect("read")
                .is_none(),
            "sockaddr_in6 needs its full 28 bytes"
        );
        assert!(
            self::read_guest_sockaddr(&mut engine, 0, SOCKADDR_IN_SIZE)
                .expect("read")
                .is_none(),
            "a NULL name is rejected"
        );
    }

    #[test]
    fn test_write_guest_sockaddr_zeroes_sin_zero_and_sets_length() {
        let mut engine = test_engine();
        engine
            .mem_write(SCRATCH, &[0xAA_u8; 32])
            .expect("pre-fill buffer");
        drop(write_u32(
            &mut engine,
            SCRATCH_ALT,
            u32::try_from(SOCKADDR_STORAGE_SIZE).unwrap(),
        ));
        self::write_guest_sockaddr(
            &mut engine,
            SCRATCH,
            SCRATCH_ALT,
            GuestSockAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 9), 1234)),
        )
        .expect("write v4")
        .expect("capacity is enough");
        assert_eq!(
            read_u32(&mut engine, SCRATCH_ALT).expect("namelen"),
            16,
            "namelen is the full struct size"
        );
        let mut padding = [0xFF_u8; 8];
        engine
            .mem_read(SCRATCH + 8, &mut padding)
            .expect("read sin_zero");
        assert_eq!(padding, [0_u8; 8], "sin_zero is zeroed");
        assert_eq!(
            read_u16(&mut engine, SCRATCH + 2)
                .expect("port")
                .swap_bytes(),
            1234,
            "the port is written in network order"
        );
    }

    #[test]
    fn test_write_guest_sockaddr_reports_a_short_buffer() {
        let mut engine = test_engine();
        drop(write_u32(&mut engine, SCRATCH_ALT, 4));
        let outcome = self::write_guest_sockaddr(
            &mut engine,
            SCRATCH,
            SCRATCH_ALT,
            GuestSockAddr::V6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, 1, 0, 0)),
        )
        .expect("write v6");
        assert_eq!(
            outcome,
            Err(WSAEFAULT),
            "a 4-byte window cannot hold a sockaddr_in6"
        );
    }

    // --- the resolver ---

    #[test]
    fn test_resolve_node_dual_stack() {
        // An empty node is the wildcard of each requested family.
        let v4 = self::resolve_node("", 80, AF_INET).expect("wildcard v4");
        assert_eq!(v4.len(), 1);
        assert_eq!(
            v4.first().map(ToString::to_string).as_deref(),
            Some("0.0.0.0:80")
        );
        let v6 = self::resolve_node("", 80, AF_INET6).expect("wildcard v6");
        assert_eq!(v6.len(), 1);
        assert_eq!(
            v6.first().map(ToString::to_string).as_deref(),
            Some("[::]:80")
        );
        let both = self::resolve_node("", 80, AF_UNSPEC).expect("wildcard both");
        assert_eq!(both.len(), 2, "AF_UNSPEC yields both families");

        // A literal resolves to itself, filtered by family.
        let literal = self::resolve_node("::1", 9, AF_UNSPEC).expect("literal v6");
        assert_eq!(
            literal,
            vec![SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::LOCALHOST,
                9,
                0,
                0
            ))]
        );
        assert!(
            self::resolve_node("::1", 9, AF_INET).is_none(),
            "an IPv6 literal under AF_INET resolves to nothing"
        );
        assert!(
            self::resolve_node("127.0.0.1", 9, AF_INET6).is_none(),
            "an IPv4 literal under AF_INET6 resolves to nothing"
        );
    }

    #[test]
    fn test_getaddrinfo_writes_an_ipv4_chain() {
        let mut engine = test_engine();
        let mut state = test_state();
        // Hints: family = AF_UNSPEC, socktype = SOCK_STREAM, protocol = 0.
        drop(write_u32(&mut engine, SCRATCH_ALT, 0)); // ai_flags
        drop(write_u32(
            &mut engine,
            SCRATCH_ALT + 4,
            u32::from(AF_UNSPEC),
        ));
        drop(write_u32(
            &mut engine,
            SCRATCH_ALT + 8,
            u32::try_from(SOCK_STREAM).unwrap(),
        ));
        drop(write_u32(&mut engine, SCRATCH_ALT + 12, 0));
        engine
            .mem_write(SCRATCH, b"127.0.0.1\0")
            .expect("write node");
        engine
            .mem_write(SCRATCH + 64, b"8080\0")
            .expect("write service");
        let result_va = SCRATCH + 128;
        write_args(&mut engine, [SCRATCH, SCRATCH + 64, SCRATCH_ALT, result_va]);
        assert_eq!(dispatch(&mut engine, &mut state, "getaddrinfo"), 0);

        let chain = read_u64(&mut engine, result_va).expect("result pointer");
        assert_ne!(chain, 0, "getaddrinfo must fill *result");
        assert_eq!(
            read_u32(&mut engine, chain + 4).expect("ai_family"),
            u32::from(AF_INET),
            "127.0.0.1 is AF_INET"
        );
        assert_eq!(
            read_u64(&mut engine, chain + 16).expect("ai_addrlen"),
            SOCKADDR_IN_SIZE,
            "an IPv4 result reports a 16-byte address"
        );
        assert_eq!(
            read_u64(&mut engine, chain + 40).expect("ai_next"),
            0,
            "one literal is a one-entry chain"
        );
        let sockaddr_va = read_u64(&mut engine, chain + 32).expect("ai_addr");
        assert_eq!(
            read_u16(&mut engine, sockaddr_va + 2)
                .expect("port")
                .swap_bytes(),
            8080,
            "the service port lands in the sockaddr"
        );

        // freeaddrinfo must release the single block the chain lives in.
        drop(engine.write_rcx(chain));
        assert_eq!(dispatch(&mut engine, &mut state, "freeaddrinfo"), 0);
    }

    #[test]
    fn test_getaddrinfo_ipv6_chain_uses_sockaddr_in6() {
        let mut engine = test_engine();
        let mut state = test_state();
        drop(write_u32(&mut engine, SCRATCH_ALT + 4, u32::from(AF_INET6)));
        drop(write_u32(
            &mut engine,
            SCRATCH_ALT + 8,
            u32::try_from(SOCK_STREAM).unwrap(),
        ));
        engine.mem_write(SCRATCH, b"::1\0").expect("write node");
        let result_va = SCRATCH + 128;
        write_args(&mut engine, [SCRATCH, 0, SCRATCH_ALT, result_va]);
        assert_eq!(dispatch(&mut engine, &mut state, "getaddrinfo"), 0);
        let chain = read_u64(&mut engine, result_va).expect("result pointer");
        assert_eq!(
            read_u32(&mut engine, chain + 4).expect("ai_family"),
            u32::from(AF_INET6)
        );
        assert_eq!(
            read_u64(&mut engine, chain + 16).expect("ai_addrlen"),
            SOCKADDR_IN6_SIZE,
            "an IPv6 result reports a 28-byte address"
        );
    }

    #[test]
    fn test_getaddrinfo_maps_a_service_name_to_its_port() {
        let mut engine = test_engine();
        let mut state = test_state();
        engine.mem_write(SCRATCH, b"127.0.0.1\0").expect("node");
        let result_va = SCRATCH + 128;
        for (service, answer) in [(b"http\0".as_slice(), 0), (b"nosuch\0", WSATYPE_NOT_FOUND)] {
            engine.mem_write(SCRATCH + 64, service).expect("service");
            write_args(&mut engine, [SCRATCH, SCRATCH + 64, 0, result_va]);
            assert_eq!(
                dispatch(&mut engine, &mut state, "getaddrinfo"),
                u64::from(answer)
            );
            if answer == 0 {
                let chain = read_u64(&mut engine, result_va).expect("result pointer");
                let address = read_u64(&mut engine, chain + 32).expect("ai_addr");
                let mut port = [0_u8; 2];
                engine.mem_read(address + 2, &mut port).expect("sin_port");
                assert_eq!(u16::from_be_bytes(port), 80);
            }
        }
    }

    // --- address text conversion ---

    #[test]
    fn test_getnameinfo_formats_numeric_host_and_service() {
        let mut engine = test_engine();
        let mut state = test_state();
        write_sockaddr_in6(&mut engine, SCRATCH, 443, loopback_v6());
        write_args(&mut engine, [SCRATCH, SOCKADDR_IN6_SIZE, SCRATCH_ALT, 64]);
        write_stack_args(&mut engine, &[SCRATCH_ALT + 64, 16]);
        assert_eq!(dispatch(&mut engine, &mut state, "getnameinfo"), 0);
        let host = crate::kernel32::read_ansi_string_from_cpu(&mut engine, SCRATCH_ALT, 64)
            .expect("read host");
        assert_eq!(host, "::1", "numeric IPv6 host");
        let service = crate::kernel32::read_ansi_string_from_cpu(&mut engine, SCRATCH_ALT + 64, 16)
            .expect("read service");
        assert_eq!(service, "443", "numeric service");
    }

    #[test]
    fn test_getnameinfo_honours_ni_namereqd() {
        let mut engine = test_engine();
        let mut state = test_state();
        write_sockaddr_in(&mut engine, SCRATCH, 80, [127, 0, 0, 1]);
        write_args(&mut engine, [SCRATCH, SOCKADDR_IN_SIZE, SCRATCH_ALT, 64]);
        write_stack_args(&mut engine, &[SCRATCH_ALT + 64, 16, u64::from(NI_NAMEREQD)]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "getnameinfo"),
            u64::from(EAI_NONAME),
            "no reverse DNS means NI_NAMEREQD fails rather than lying"
        );
    }

    #[test]
    fn test_format_guest_sockaddr_forms() {
        let v4 = GuestSockAddr::V4(SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 1), 80));
        assert_eq!(self::format_guest_sockaddr(v4), "10.0.0.1:80");
        let v4_any = GuestSockAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0));
        assert_eq!(self::format_guest_sockaddr(v4_any), "0.0.0.0");
        let v6 = GuestSockAddr::V6(SocketAddrV6::new(Ipv6Addr::LOCALHOST, 8080, 0, 0));
        assert_eq!(self::format_guest_sockaddr(v6), "[::1]:8080");
        let v6_any = GuestSockAddr::V6(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0));
        assert_eq!(self::format_guest_sockaddr(v6_any), "[::]");
    }

    #[test]
    fn test_parse_guest_addr_shapes() {
        let plain = self::parse_guest_addr("10.0.0.1", AF_UNSPEC).expect("bare v4");
        assert_eq!(plain.port(), 0, "no port means port 0");
        let with_port = self::parse_guest_addr("10.0.0.1:8080", AF_INET).expect("v4:port");
        assert_eq!(with_port.port(), 8080);
        let bracket = self::parse_guest_addr("[::1]:443", AF_INET6).expect("[v6]:port");
        assert_eq!(bracket.port(), 443);
        assert_eq!(bracket.ip().to_string(), "::1");
        let bare6 = self::parse_guest_addr("fe80::1", AF_INET6).expect("bare v6");
        assert_eq!(bare6.port(), 0, "a bare IPv6 literal has no port");
        assert!(
            self::parse_guest_addr("10.0.0.1:80", AF_INET6).is_none(),
            "a family mismatch parses to nothing"
        );
        assert!(
            self::parse_guest_addr("not-an-address", AF_UNSPEC).is_none(),
            "garbage parses to nothing"
        );
    }

    #[test]
    fn test_wsa_string_to_address_and_back() {
        let mut engine = test_engine();
        let mut state = test_state();
        // WSAStringToAddressW("[::1]:8080", AF_INET6, NULL, &addr, &len).
        let text: Vec<u8> = "[::1]:8080\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        engine
            .mem_write(SCRATCH, &text)
            .expect("write address text");
        drop(write_u32(
            &mut engine,
            SCRATCH_ALT,
            u32::try_from(SOCKADDR_STORAGE_SIZE).unwrap(),
        ));
        write_args(
            &mut engine,
            [SCRATCH, u64::from(AF_INET6), 0, SCRATCH_ALT + 8],
        );
        write_stack_args(&mut engine, &[SCRATCH_ALT]);
        assert_eq!(dispatch(&mut engine, &mut state, "wsastringtoaddressw"), 0);
        assert_eq!(
            read_u16(&mut engine, SCRATCH_ALT + 8).expect("family"),
            AF_INET6
        );
        assert_eq!(
            read_u16(&mut engine, SCRATCH_ALT + 10)
                .expect("port")
                .swap_bytes(),
            8080
        );
        assert_eq!(
            read_u32(&mut engine, SCRATCH_ALT).expect("namelen"),
            u32::try_from(SOCKADDR_IN6_SIZE).unwrap()
        );

        // WSAAddressToStringW back to text; the buffer length is in WCHARs.
        drop(write_u32(&mut engine, SCRATCH_ALT + 64, 64));
        write_args(
            &mut engine,
            [SCRATCH_ALT + 8, SOCKADDR_IN6_SIZE, 0, SCRATCH_ALT + 128],
        );
        write_stack_args(&mut engine, &[SCRATCH_ALT + 64]);
        assert_eq!(dispatch(&mut engine, &mut state, "wsaaddresstostringw"), 0);
        let formatted =
            crate::kernel32::read_wide_string_from_cpu(&mut engine, SCRATCH_ALT + 128, 64)
                .expect("read formatted address");
        assert_eq!(formatted, "[::1]:8080");
    }

    #[test]
    fn test_inet_pton_ntop_ipv6_round_trip() {
        let mut engine = test_engine();
        let mut state = test_state();
        engine
            .mem_write(SCRATCH, b"2001:db8::1\0")
            .expect("write text");
        write_args(&mut engine, [u64::from(AF_INET6), SCRATCH, SCRATCH_ALT, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "inet_pton"), 1);
        let mut octets = [0_u8; 16];
        engine
            .mem_read(SCRATCH_ALT, &mut octets)
            .expect("read packed address");
        assert_eq!(
            Ipv6Addr::from(octets).to_string(),
            "2001:db8::1",
            "inet_pton packs network order"
        );

        // The reverse direction needs a 64-byte window (INET6_ADDRSTRLEN is 46).
        write_args(
            &mut engine,
            [u64::from(AF_INET6), SCRATCH_ALT, SCRATCH + 128, 64],
        );
        assert_eq!(
            dispatch(&mut engine, &mut state, "inet_ntop"),
            SCRATCH + 128
        );
        let text = crate::kernel32::read_ansi_string_from_cpu(&mut engine, SCRATCH + 128, 64)
            .expect("read formatted address");
        assert_eq!(text, "2001:db8::1");
    }

    // --- close / release ---

    #[test]
    fn test_closesocket_releases_the_handle() {
        let mut engine = test_engine();
        let mut state = test_state();
        let handle = bind_udp_loopback(&mut engine, &mut state);
        assert_eq!(set_flag(&mut engine, &mut state, handle, 0x0004), 0);
        drop(engine.write_rcx(handle));
        assert_eq!(dispatch(&mut engine, &mut state, "closesocket"), 0);
        // A second close reports the handle as unknown.
        drop(engine.write_rcx(handle));
        assert_eq!(
            dispatch(&mut engine, &mut state, "closesocket"),
            SOCKET_ERROR
        );
        assert_eq!(state.process.last_error, WSAENOTSOCK);
    }

    #[test]
    fn a_duplicated_socket_outlives_the_first() {
        let mut engine = test_engine();
        let mut state = test_state();
        let first = bind_udp_loopback(&mut engine, &mut state);
        let info = 0x9000;
        drop(engine.write_rcx(first));
        drop(engine.write_r8(info));
        assert_eq!(dispatch(&mut engine, &mut state, "wsaduplicatesocketw"), 0);
        drop(engine.write_rcx(first));
        assert_eq!(dispatch(&mut engine, &mut state, "closesocket"), 0);
        drop(engine.write_r9(info));
        let second = dispatch(&mut engine, &mut state, "wsasocketw");
        assert_ne!(second, first);
        assert!(matches!(
            state.ws2().sockets.get(&second),
            Some(HostSocket::Udp(_))
        ));
        drop(engine.write_r9(info));
        assert_eq!(
            dispatch(&mut engine, &mut state, "wsasocketw"),
            SOCKET_ERROR,
            "one WSASocket per WSADuplicateSocket"
        );
    }

    // --- namespace provider (NLA) ---

    /// Chromium's shape: a `WSAQUERYSET` whose only relevant member is
    /// `dwNameSpace = NS_NLA`, a lookup handle out-parameter, and `LUP_RETURN_ALL`.
    fn begin_nla_lookup(engine: &mut IcedCpu, state: &mut WinApiState) -> (u64, u64) {
        const RESTRICTIONS: u64 = SCRATCH;
        const LOOKUP_OUT: u64 = SCRATCH + 0x100;
        drop(write_u32(engine, RESTRICTIONS, 120)); // dwSize
        drop(write_u32(engine, RESTRICTIONS + 40, NS_NLA));
        let mut zero = [0_u8; 8];
        engine
            .mem_write(LOOKUP_OUT, &mut zero)
            .expect("clear the lookup handle cell");
        write_args(engine, [RESTRICTIONS, 0x0FF0, LOOKUP_OUT, 0]);
        let ret = dispatch(engine, state, "wsalookupservicebeginw");
        assert_eq!(ret, 0, "an NLA query has a provider");
        let lookup = read_u64(engine, LOOKUP_OUT).expect("lookup handle");
        assert_ne!(lookup, 0, "Begin writes its handle");
        (lookup, LOOKUP_OUT)
    }

    /// The record itself: the `WSAQUERYSET` at the head of the caller's buffer,
    /// the service instance name right after it, `lpServiceClassId` NULL because
    /// this provider has no registration table, and the `NLA_BLOB` chain the
    /// caller asked for by passing `LUP_RETURN_ALL`.
    #[test]
    fn test_nla_record_carries_the_name_and_connectivity_blobs() {
        let mut engine = test_engine();
        const BUF: u64 = SCRATCH_ALT;
        for byte in 0..64_u64 {
            drop(write_u32(&mut engine, BUF + byte * 4, 0xdead_beef));
        }
        drop(write_u32(&mut engine, BUF, 120)); // the caller's dwSize
        let written = write_nla_record(
            &mut engine,
            BUF,
            1024,
            LUP_RETURN_NAME | LUP_RETURN_BLOB,
            NameEncoding::Wide,
            true,
        )
        .expect("record write");
        let NlaRecord::Written(used) = written else {
            panic!("a 1 KiB buffer holds the record");
        };
        assert_eq!(
            read_u32(&mut engine, BUF).expect("dwSize"),
            120,
            "the record keeps the caller's WSAQUERYSET size"
        );
        assert_eq!(
            read_u32(&mut engine, BUF + WSAQUERYSET_NAME_SPACE).expect("dwNameSpace"),
            NS_NLA
        );
        // lpServiceClassId is the third member; NULL because this provider has
        // no registration table to name one from.
        assert_eq!(
            read_u64(&mut engine, BUF + 16).expect("lpServiceClassId"),
            0
        );

        // The name: 8 UTF-16 characters plus a terminator, straight after the
        // WSAQUERYSET.
        let name_va = read_u64(&mut engine, BUF + WSAQUERYSET_SERVICE_INSTANCE_NAME)
            .expect("lpszServiceInstanceName");
        assert_eq!(name_va, BUF + WSAQUERYSET_SIZE);
        let name = crate::kernel32::read_wide_string_from_cpu(&mut engine, name_va, 128)
            .expect("read the service instance name");
        assert_eq!(name, NLA_NETWORK_NAME);

        // The blob chain: an interface blob whose nextOffset names a
        // connectivity blob reporting internet connectivity.
        let blob_va = read_u64(&mut engine, BUF + WSAQUERYSET_BLOB).expect("lpBlob");
        assert_ne!(blob_va, 0, "LUP_RETURN_BLOB was asked for");
        let interface_size = u32::try_from(NLA_BLOB_HEADER + NLA_INTERFACE_DATA).expect("size");
        assert_eq!(
            read_u32(&mut engine, blob_va + NLA_BLOB_TYPE).expect("blob type"),
            NLA_INTERFACE
        );
        assert_eq!(
            read_u32(&mut engine, blob_va + NLA_BLOB_DW_SIZE).expect("blob dwSize"),
            interface_size
        );
        assert_eq!(
            read_u32(&mut engine, blob_va + NLA_BLOB_NEXT_OFFSET).expect("nextOffset"),
            interface_size,
            "nextOffset is relative to the blob that carries it"
        );
        let adapter_va = blob_va + NLA_BLOB_DATA + NLA_INTERFACE_ADAPTER_NAME;
        let adapter = crate::kernel32::read_wide_string_from_cpu(&mut engine, adapter_va, 128)
            .expect("read the adapter name");
        assert_eq!(adapter, NLA_NETWORK_NAME);
        assert_eq!(
            read_u32(&mut engine, blob_va + NLA_BLOB_DATA + NLA_INTERFACE_TYPE).expect("ifType"),
            NLA_INTERFACE_ETHERNET
        );

        let connectivity_va = blob_va + u64::from(interface_size);
        assert_eq!(
            read_u32(&mut engine, connectivity_va + NLA_BLOB_TYPE).expect("blob type"),
            NLA_CONNECTIVITY
        );
        assert_eq!(
            read_u32(&mut engine, connectivity_va + NLA_BLOB_NEXT_OFFSET).expect("nextOffset"),
            0,
            "the connectivity blob ends the chain"
        );
        assert_eq!(
            read_u32(&mut engine, connectivity_va + NLA_BLOB_DATA).expect("connectivity type"),
            NLA_NETWORK_MANAGED
        );
        assert_eq!(
            read_u32(&mut engine, connectivity_va + NLA_BLOB_DATA + 4).expect("internet"),
            NLA_INTERNET_YES
        );
        assert_eq!(
            used,
            WSAQUERYSET_SIZE
                + u64::try_from(NameEncoding::Wide.encode(NLA_NETWORK_NAME).len()).expect("len")
                + u64::from(interface_size)
                + NLA_BLOB_HEADER
                + NLA_CONNECTIVITY_DATA,
            "the reported length is the bytes the record occupies"
        );
    }

    /// A buffer sized for the `WSAQUERYSET` alone cannot hold the blob chain:
    /// nothing is written and the needed size comes back, which is the
    /// `WSAEFAULT` Chromium treats as "there is a connection".
    #[test]
    fn test_nla_record_reports_the_size_a_small_buffer_needs() {
        let mut engine = test_engine();
        const BUF: u64 = SCRATCH_ALT;
        drop(write_u32(&mut engine, BUF, 120));
        let outcome = write_nla_record(
            &mut engine,
            BUF,
            376,
            LUP_RETURN_NAME | LUP_RETURN_BLOB,
            NameEncoding::Wide,
            true,
        )
        .expect("record write");
        let NlaRecord::TooSmall(needed) = outcome else {
            panic!("376 bytes cannot hold the blob chain");
        };
        assert_eq!(
            needed,
            WSAQUERYSET_SIZE
                + 18 // "Ethernet" plus its terminator, UTF-16
                + NLA_BLOB_HEADER
                + NLA_INTERFACE_DATA
                + NLA_BLOB_HEADER
                + NLA_CONNECTIVITY_DATA
        );
        assert_eq!(
            read_u32(&mut engine, BUF).expect("dwSize"),
            120,
            "a buffer that cannot hold the record is left untouched"
        );
    }

    /// The lifetime the namespace API promises: one record per lookup, then
    /// `WSA_E_NO_MORE`, and `End` frees the handle.
    #[test]
    fn test_nla_lookup_yields_one_record_then_no_more() {
        let mut engine = test_engine();
        let mut state = test_state();
        let (lookup, _) = begin_nla_lookup(&mut engine, &mut state);

        // Chromium's buffer: sizeof(WSAQUERYSET) + 256, asking for the name.
        const LENGTH: u64 = SCRATCH_ALT;
        const RESULT: u64 = SCRATCH_ALT + 0x100;
        drop(write_u32(&mut engine, LENGTH, 376));
        drop(write_u32(&mut engine, RESULT, 120));
        write_args(
            &mut engine,
            [lookup, u64::from(LUP_RETURN_NAME), LENGTH, RESULT],
        );
        let first = dispatch(&mut engine, &mut state, "wsalookupservicenextw");
        let connected = first == 0;
        if connected {
            assert_eq!(
                read_u32(&mut engine, RESULT + WSAQUERYSET_NAME_SPACE).expect("dwNameSpace"),
                NS_NLA
            );
            let name_va = read_u64(&mut engine, RESULT + WSAQUERYSET_SERVICE_INSTANCE_NAME)
                .expect("lpszServiceInstanceName");
            let name = crate::kernel32::read_wide_string_from_cpu(&mut engine, name_va, 128)
                .expect("read the name");
            assert_eq!(name, NLA_NETWORK_NAME);
            assert_eq!(
                read_u32(&mut engine, LENGTH).expect("length"),
                120 + 18,
                "the caller is told how much of its buffer is used"
            );
        } else {
            assert_eq!(first, SOCKET_ERROR);
            assert_eq!(
                state.process.last_error, WSA_E_NO_MORE,
                "a host with no default route has no connected network to report"
            );
        }

        // A second call has nothing left either way.
        write_args(
            &mut engine,
            [lookup, u64::from(LUP_RETURN_NAME), LENGTH, RESULT],
        );
        assert_eq!(
            dispatch(&mut engine, &mut state, "wsalookupservicenextw"),
            SOCKET_ERROR
        );
        assert_eq!(state.process.last_error, WSA_E_NO_MORE);

        // End frees the handle; a second End names nothing.
        drop(engine.write_rcx(lookup));
        assert_eq!(dispatch(&mut engine, &mut state, "wsalookupserviceend"), 0);
        drop(engine.write_rcx(lookup));
        assert_eq!(
            dispatch(&mut engine, &mut state, "wsalookupserviceend"),
            SOCKET_ERROR
        );
        assert_eq!(state.process.last_error, WSA_INVALID_HANDLE);
    }

    /// A namespace with no provider still reports `WSASERVICE_NOT_FOUND` — the
    /// honest answer, not a fabricated record.
    #[test]
    fn test_nla_query_in_another_namespace_finds_no_provider() {
        let mut engine = test_engine();
        let mut state = test_state();
        const RESTRICTIONS: u64 = SCRATCH;
        const LOOKUP_OUT: u64 = SCRATCH + 0x100;
        drop(write_u32(&mut engine, RESTRICTIONS, 120));
        drop(write_u32(&mut engine, RESTRICTIONS + 40, 12)); // NS_DNS
        write_args(&mut engine, [RESTRICTIONS, 0x0FF0, LOOKUP_OUT, 0]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "wsalookupservicebeginw"),
            SOCKET_ERROR
        );
        assert_eq!(state.process.last_error, WSASERVICE_NOT_FOUND);
        assert_eq!(
            read_u64(&mut engine, LOOKUP_OUT).expect("lookup cell"),
            0,
            "a failed Begin writes no handle"
        );
    }

    /// `WSANSPIoctl(SIO_NSP_NOTIFY_CHANGE)` with an event completion stays
    /// pending — the `OVERLAPPED` is armed and its event stays clear — and
    /// `WSALookupServiceEnd` completes it as cancelled, which is what wakes a
    /// thread parked on a provider that never changes.
    #[test]
    fn test_nsp_notify_change_stays_pending_until_the_lookup_ends() {
        let mut engine = test_engine();
        let mut state = test_state();
        let (lookup, _) = begin_nla_lookup(&mut engine, &mut state);
        let (event, event_object) = state.kernel.sync.register_event(true, false);

        // Guest layout: a 40-byte OVERLAPPED with hEvent set, a WSACOMPLETION
        // (type at +0, the OVERLAPPED pointer at +8) and the returned-size cell.
        const OVERLAPPED_VA: u64 = SCRATCH_ALT;
        const COMPLETION_VA: u64 = SCRATCH_ALT + 0x40;
        const RETURNED_VA: u64 = SCRATCH_ALT + 0x80;
        let mut overlapped = [0_u8; 40];
        overlapped[0x18..0x20].copy_from_slice(&event.to_le_bytes());
        engine
            .mem_write(OVERLAPPED_VA, &overlapped)
            .expect("write the OVERLAPPED");
        drop(write_u32(&mut engine, COMPLETION_VA, NSP_NOTIFY_EVENT));
        drop(write_u64(
            &mut engine,
            COMPLETION_VA + WSACOMPLETION_OVERLAPPED,
            OVERLAPPED_VA,
        ));

        write_args(
            &mut engine,
            [lookup, u64::from(SIO_NSP_NOTIFY_CHANGE), 0, 0],
        );
        write_stack_args(&mut engine, &[0, 0, RETURNED_VA, COMPLETION_VA]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "wsanspioctl"),
            SOCKET_ERROR,
            "a queued notification reports SOCKET_ERROR"
        );
        assert_eq!(state.process.last_error, WSA_IO_PENDING);
        assert_eq!(
            read_u64(&mut engine, OVERLAPPED_VA).expect("Internal"),
            STATUS_PENDING
        );
        assert!(
            !event_object.is_signaled(),
            "nothing has changed on this host, so the event stays clear"
        );

        drop(engine.write_rcx(lookup));
        assert_eq!(dispatch(&mut engine, &mut state, "wsalookupserviceend"), 0);
        assert_eq!(
            read_u64(&mut engine, OVERLAPPED_VA).expect("Internal"),
            STATUS_CANCELLED,
            "closing the lookup completes the pending notification"
        );
        assert!(
            event_object.is_signaled(),
            "the parked waiter wakes instead of hanging"
        );
    }

    /// The immediate completion type answers in the call, and an unknown
    /// control code or a stale handle is rejected rather than queued.
    #[test]
    fn test_nsp_ioctl_rejects_what_it_cannot_queue() {
        let mut engine = test_engine();
        let mut state = test_state();
        let (lookup, _) = begin_nla_lookup(&mut engine, &mut state);
        const COMPLETION_VA: u64 = SCRATCH_ALT;
        drop(write_u32(
            &mut engine,
            COMPLETION_VA,
            NSP_NOTIFY_IMMEDIATELY,
        ));

        // NSP_NOTIFY_IMMEDIATELY: "no change is pending", answered in the call.
        write_args(
            &mut engine,
            [lookup, u64::from(SIO_NSP_NOTIFY_CHANGE), 0, 0],
        );
        write_stack_args(&mut engine, &[0, 0, 0, COMPLETION_VA]);
        assert_eq!(dispatch(&mut engine, &mut state, "wsanspioctl"), 0);

        // An unsupported control code.
        write_args(&mut engine, [lookup, 0x1234_5678, 0, 0]);
        write_stack_args(&mut engine, &[0, 0, 0, 0]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "wsanspioctl"),
            SOCKET_ERROR
        );
        assert_eq!(state.process.last_error, WSAEINVAL);

        // A handle that names no lookup.
        write_args(
            &mut engine,
            [lookup + 0x1000, u64::from(SIO_NSP_NOTIFY_CHANGE), 0, 0],
        );
        write_stack_args(&mut engine, &[0, 0, 0, COMPLETION_VA]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "wsanspioctl"),
            SOCKET_ERROR
        );
        assert_eq!(state.process.last_error, WSA_INVALID_HANDLE);
    }

    /// .NET's `Socket.ConnectAsync` and `ReceiveAsync`: every call answers
    /// `WSA_IO_PENDING` and the port tells how it ended.
    #[test]
    fn overlapped_socket_calls_end_on_their_completion_port() {
        const OVERLAPPED: u64 = SCRATCH_ALT + 0x100;
        const BUFFERS: u64 = SCRATCH_ALT + 0x200;
        const DATA: u64 = SCRATCH_ALT + 0x300;
        const OUT: u64 = SCRATCH_ALT + 0x400;
        /// `GetQueuedCompletionStatus`: its answer, the bytes and the error.
        fn next(engine: &mut IcedCpu, state: &mut WinApiState, port: u64) -> (u64, u32, u32) {
            let mut answer = None;
            let rsp = engine.read_rsp().expect("rsp");
            assert!(eventually(|| {
                // Every answered call pops its return address.
                engine.write_rsp(rsp).expect("rsp");
                write_args(engine, [port, OUT, OUT + 8, OUT + 16]);
                write_stack_args(engine, &[0]);
                let mut ctx =
                    HandlerContext::new(engine, crate::test_support::test_environment(), state);
                let result =
                    crate::kernel32::os_floor::handle_get_queued_completion_status(&mut ctx)
                        .expect("no wait was asked for")
                        .return_value;
                // WAIT_TIMEOUT: nothing yet.
                answer = (result != 0 || state.process.last_error != 258)
                    .then_some((result, state.process.last_error));
                answer.is_some()
            }));
            let (result, error) = answer.expect("a packet");
            assert_eq!(read_u64(engine, OUT + 8).expect("key"), 77);
            assert_eq!(read_u64(engine, OUT + 16).expect("overlapped"), OVERLAPPED);
            (result, read_u32(engine, OUT).expect("bytes"), error)
        }
        let mut engine = test_engine();
        let mut state = test_state();
        let host = TcpListener::bind("127.0.0.1:0").expect("listen");
        let host_port = host.local_addr().expect("address").port();

        write_args(&mut engine, [u64::MAX, 0, 0, 0]);
        let mut port = |engine: &mut IcedCpu, state: &mut WinApiState| {
            let mut ctx =
                HandlerContext::new(engine, crate::test_support::test_environment(), state);
            crate::kernel32::os_floor::handle_create_io_completion_port(&mut ctx)
                .expect("port")
                .return_value
        };
        let completion_port = port(&mut engine, &mut state);
        write_args(&mut engine, [2, 1, 6, 0]);
        let socket = dispatch(&mut engine, &mut state, "WSASocketW");
        write_args(&mut engine, [socket, completion_port, 77, 0]);
        assert_eq!(port(&mut engine, &mut state), completion_port);

        // A caller binds to "any" first, as `ConnectEx` demands.
        write_sockaddr_in(&mut engine, SCRATCH, 0, [0, 0, 0, 0]);
        write_args(&mut engine, [socket, SCRATCH, 16, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "bind"), 0);
        write_sockaddr_in(&mut engine, SCRATCH, host_port, [127, 0, 0, 1]);
        write_args(&mut engine, [socket, SCRATCH, 16, 0]);
        write_stack_args(&mut engine, &[0, 0, OVERLAPPED]);
        assert_eq!(dispatch(&mut engine, &mut state, "ConnectEx"), 0);
        assert_eq!(state.process.last_error, WSA_IO_PENDING);
        assert_eq!(next(&mut engine, &mut state, completion_port), (1, 0, 0));
        let (mut peer, _) = host.accept().expect("the guest connected");

        let receive = |engine: &mut IcedCpu, state: &mut WinApiState| {
            write_u32(engine, BUFFERS, 16).expect("len");
            write_u64(engine, BUFFERS + 8, DATA).expect("buf");
            write_args(engine, [socket, BUFFERS, 1, 0]);
            write_stack_args(engine, &[0, OVERLAPPED, 0]);
            dispatch(engine, state, "WSARecv")
        };
        // Nothing has arrived, so the call must come back at once.
        assert_eq!(receive(&mut engine, &mut state), SOCKET_ERROR);
        assert_eq!(state.process.last_error, WSA_IO_PENDING);
        peer.write_all(b"hello").expect("send");
        assert_eq!(next(&mut engine, &mut state, completion_port), (1, 5, 0));
        let mut got = [0_u8; 5];
        engine.mem_read(DATA, &mut got).expect("data");
        assert_eq!(&got, b"hello");

        // `AcceptEx`: nobody calls at first, then one does.
        write_args(&mut engine, [2, 1, 6, 0]);
        let listener = dispatch(&mut engine, &mut state, "WSASocketW");
        let accepted = dispatch(&mut engine, &mut state, "WSASocketW");
        write_sockaddr_in(&mut engine, SCRATCH, 0, [127, 0, 0, 1]);
        write_args(&mut engine, [listener, SCRATCH, 16, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "bind"), 0);
        write_args(&mut engine, [listener, 5, 0, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "listen"), 0);
        write_args(&mut engine, [listener, completion_port, 77, 0]);
        assert_eq!(port(&mut engine, &mut state), completion_port);
        write_args(&mut engine, [listener, accepted, DATA, 0]);
        write_stack_args(&mut engine, &[32, 32, 0, OVERLAPPED]);
        assert_eq!(dispatch(&mut engine, &mut state, "AcceptEx"), 0);
        assert_eq!(state.process.last_error, WSA_IO_PENDING);
        let Some(HostSocket::TcpListener(host)) = state.ws2().sockets.get(&listener) else {
            panic!("a listener");
        };
        let caller = TcpStream::connect(host.local_addr().expect("address")).expect("call");
        assert_eq!(next(&mut engine, &mut state, completion_port), (1, 0, 0));
        assert!(matches!(
            state.ws2().sockets.get(&accepted),
            Some(HostSocket::TcpStream(_))
        ));
        write_args(&mut engine, [DATA, 0, 32, 32]);
        write_stack_args(&mut engine, &[OUT, OUT + 8, OUT + 16, OUT + 24]);
        let _void = dispatch(&mut engine, &mut state, "GetAcceptExSockaddrs");
        let remote = read_u64(&mut engine, OUT + 16).expect("remote");
        assert_eq!(remote, DATA + 32);
        assert_eq!(read_u32(&mut engine, OUT + 24).expect("length"), 16);
        let caller_port = caller.local_addr().expect("address").port();
        assert_eq!(
            read_u16(&mut engine, remote + 2)
                .expect("port")
                .swap_bytes(),
            caller_port
        );

        // Closing the socket ends the receive that is in flight.
        assert_eq!(receive(&mut engine, &mut state), SOCKET_ERROR);
        write_args(&mut engine, [socket, 0, 0, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "closesocket"), 0);
        assert_eq!(next(&mut engine, &mut state, completion_port), (0, 0, 995));
    }

    /// mio's selector: a poll on `\Device\Afd` ends on the port when the socket
    /// is ready, and `NtCancelIoFileEx` ends one early.
    #[test]
    fn a_readiness_poll_ends_on_its_completion_port() {
        const DEVICE: u64 = 0x77;
        const IO_STATUS: u64 = SCRATCH_ALT + 0x100;
        const INFO: u64 = SCRATCH_ALT + 0x200;
        const OUT: u64 = SCRATCH_ALT + 0x400;
        const CONTEXT: u64 = 0x1234;
        let mut engine = test_engine();
        let mut state = test_state();
        let socket = bind_udp_loopback(&mut engine, &mut state);
        let mut port = |engine: &mut IcedCpu, state: &mut WinApiState, args| {
            write_args(engine, args);
            let mut ctx =
                HandlerContext::new(engine, crate::test_support::test_environment(), state);
            crate::kernel32::os_floor::handle_create_io_completion_port(&mut ctx)
                .expect("port")
                .return_value
        };
        let completion_port = port(&mut engine, &mut state, [u64::MAX, 0, 0, 0]);
        let _same = port(&mut engine, &mut state, [DEVICE, completion_port, 5, 0]);
        let poll = |engine: &mut IcedCpu, state: &mut WinApiState| {
            write_u32(engine, INFO + 8, 1).expect("count");
            write_u64(engine, INFO + 16, socket).expect("handle");
            write_u32(engine, INFO + 24, 0x1).expect("AFD_POLL_RECEIVE");
            let request = afd::Request {
                device: DEVICE,
                io_status: IO_STATUS,
                context: CONTEXT,
                input: INFO,
                output: INFO,
            };
            afd::start_poll(engine, state, request, (32, 32)).expect("poll")
        };
        let rsp = engine.read_rsp().expect("rsp");
        let next = |engine: &mut IcedCpu, state: &mut WinApiState| {
            engine.write_rsp(rsp).expect("rsp");
            write_args(engine, [completion_port, OUT, OUT + 8, OUT + 16]);
            write_stack_args(engine, &[0]);
            let mut ctx =
                HandlerContext::new(engine, crate::test_support::test_environment(), state);
            crate::kernel32::os_floor::handle_get_queued_completion_status(&mut ctx)
                .expect("no wait was asked for");
            (
                state.process.last_error != 258,
                read_u64(engine, OUT + 16).expect("context"),
            )
        };

        assert_eq!(poll(&mut engine, &mut state), STATUS_PENDING);
        assert!(!next(&mut engine, &mut state).0, "nothing has arrived");
        let (guest_port, _) = bound_port(&mut engine, &mut state, socket);
        let sender = UdpSocket::bind("127.0.0.1:0").expect("bind");
        sender
            .send_to(b"x", ("127.0.0.1", guest_port))
            .expect("send");
        assert!(eventually(
            || next(&mut engine, &mut state) == (true, CONTEXT)
        ));
        assert_eq!(read_u32(&mut engine, INFO + 24).expect("events"), 0x1);
        assert_eq!(read_u64(&mut engine, IO_STATUS).expect("status"), 0);

        // The datagram goes, so the next poll waits until it is cancelled.
        state.ws2().pending_datagrams.clear();
        assert_eq!(poll(&mut engine, &mut state), STATUS_PENDING);
        engine.write_rsp(rsp).expect("rsp");
        write_args(&mut engine, [DEVICE, IO_STATUS, OUT, 0]);
        let mut ctx = HandlerContext::new(
            &mut engine,
            crate::test_support::test_environment(),
            &mut state,
        );
        crate::ntdll::dispatch_ntdll(&mut ctx, "NtCancelIoFileEx").expect("cancel");
        assert_eq!(engine.read_rax().expect("rax"), 0, "STATUS_SUCCESS");
        assert_eq!(next(&mut engine, &mut state), (true, CONTEXT));
        assert_eq!(
            read_u64(&mut engine, IO_STATUS).expect("status"),
            0xC000_0120
        );
    }
}
