//! Overlapped calls on a socket that a completion port hears of.
//!
//! .NET, libuv and Dart start a `ConnectEx`, an `AcceptEx` or a `WSARecv`, go
//! back to their loop and learn the outcome from `GetQueuedCompletionStatus`. A
//! receive with nothing to read is kept here with a watch that wakes the port;
//! the thread that waits on the port then does the read, since only a handler
//! reaches guest memory. An accept without a caller is kept the same way.
//!
//! shortcut: a call on a socket without a port is not kept: `ConnectEx` and
//! `AcceptEx` fail there and a receive parks its thread. Add them when a
//! program needs them.

use std::io::Write;
use std::net::TcpStream;
use std::sync::Arc;

use anyhow::Result;
use wie_cpu::CpuEngine;

use super::connect::ConnectAttempt;
use super::wait::watch;
use super::watch::HostWatch;
use super::{
    AF_INET, AF_INET6, GuestSockAddr, HostSocket, MAX_IO_COPY, SocketKind, WSA_IO_PENDING,
    WSAEALREADY, WSAEFAULT, WSAEINVAL, WSAEISCONN, WSAENOTCONN, WSAENOTSOCK, WSAEOPNOTSUPP,
    WSAEWOULDBLOCK, ensure_datagram, finish, finish_wsa_error, read_datagram_or_stream,
    read_guest_sockaddr, read_io_buffer, read_wsa_recv_flags, write_guest_sockaddr,
    wsa_error_from_io,
};
use crate::guest_memory::{read_u32, read_u64, write_u32, write_u64};
use crate::kernel32::low_u32;
use crate::kernel32::os_floor::{
    completion_port_for, finish_on_port, packet_ntstatus, write_overlapped,
};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult, WinApiState};

/// `WSAID_CONNECTEX` as it lies in guest memory.
const CONNECTEX_ID: [u8; 16] = [
    0xB9, 0x07, 0xA2, 0x25, 0xF3, 0xDD, 0x60, 0x46, 0x8E, 0xE9, 0x76, 0xE5, 0x8C, 0x74, 0x06, 0x3E,
];
/// `WSAID_ACCEPTEX` as it lies in guest memory.
const ACCEPTEX_ID: [u8; 16] = [
    0xF1, 0x7D, 0x36, 0xB5, 0xAC, 0xCB, 0xCF, 0x11, 0x95, 0xCA, 0x00, 0x80, 0x5F, 0x48, 0xA1, 0x92,
];
/// `WSAID_GETACCEPTEXSOCKADDRS` as it lies in guest memory.
const GETACCEPTEXSOCKADDRS_ID: [u8; 16] = [
    0xF2, 0x7D, 0x36, 0xB5, 0xAC, 0xCB, 0xCF, 0x11, 0x95, 0xCA, 0x00, 0x80, 0x5F, 0x48, 0xA1, 0x92,
];
/// `WSAID_DISCONNECTEX` as it lies in guest memory.
const DISCONNECTEX_ID: [u8; 16] = [
    0x11, 0x2E, 0xDA, 0x7F, 0x30, 0x86, 0x6F, 0x43, 0xA0, 0x31, 0xF5, 0x36, 0xA6, 0xEE, 0xC1, 0x57,
];
/// `ERROR_OPERATION_ABORTED`: a cancelled call, or one whose socket was closed.
const ABORTED: u32 = 995;

/// One overlapped call in flight.
#[derive(Debug)]
pub(super) struct PendingCall {
    socket: u64,
    /// The port and completion key of the socket.
    association: (u64, u64),
    overlapped: u64,
    kind: Kind,
}

#[derive(Debug)]
enum Kind {
    Connect {
        attempt: Arc<ConnectAttempt>,
        /// How much of the caller's first data goes out with the connection.
        sent: u32,
    },
    Receive {
        into: Destination,
        _watch: Option<HostWatch>,
    },
    Accept {
        into: Accepted,
        _watch: Option<HostWatch>,
    },
}

/// Where an `AcceptEx` puts the connection.
#[derive(Debug, Clone, Copy)]
struct Accepted {
    socket: u64,
    /// The two addresses in the caller's buffer.
    local: u64,
    remote: u64,
}

/// Where a receive puts what it reads.
#[derive(Debug, Clone, Copy)]
struct Destination {
    buffer: u64,
    length: usize,
    flags: u32,
    /// `lpFrom` and `lpFromlen`; both 0 for `WSARecv`.
    from: (u64, u64),
}

/// `SIO_GET_EXTENSION_FUNCTION_POINTER`: the address of the function that the
/// GUID at `id_va` names, if this lane has it.
pub(super) fn extension_function(ctx: &mut HandlerContext<'_>, id_va: u64) -> Result<Option<u64>> {
    let mut id = [0_u8; 16];
    ctx.engine.mem_read(id_va, &mut id)?;
    let name = match id {
        CONNECTEX_ID => "ConnectEx",
        ACCEPTEX_ID => "AcceptEx",
        GETACCEPTEXSOCKADDRS_ID => "GetAcceptExSockaddrs",
        DISCONNECTEX_ID => "DisconnectEx",
        _ => return Ok(None),
    };
    let Some(mut resolver) = ctx.state.module_state.import_resolver.clone() else {
        return Ok(None);
    };
    resolver.resolve("WS2_32.dll", name, 0).map(Some)
}

/// `BOOL ConnectEx(SOCKET s, const sockaddr *name, int namelen, PVOID
/// lpSendBuffer, DWORD dwSendDataLength, LPDWORD lpdwBytesSent, LPOVERLAPPED)`
pub(super) fn handle_connect_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    match start_connect(ctx)? {
        0 => finish(ctx.engine, 1),
        code => {
            ctx.state.set_last_error(code);
            finish(ctx.engine, 0)
        }
    }
}

/// Start the connection and return the Winsock code, `WSA_IO_PENDING` for one
/// that is under way.
fn start_connect(ctx: &mut HandlerContext<'_>) -> Result<u32> {
    let socket = ctx.engine.read_rcx()?;
    let name = ctx.engine.read_rdx()?;
    let name_len = ctx.engine.read_r8()?;
    let data = ctx.engine.read_r9()?;
    let data_len = low_u32(arg(ctx.engine, 4)?, "ConnectEx dwSendDataLength")?;
    let overlapped = arg(ctx.engine, 6)?;
    let Some(peer) = read_guest_sockaddr(ctx.engine, name, name_len)? else {
        return Ok(WSAEINVAL);
    };
    let first = match data {
        0 => Vec::new(),
        data => match read_io_buffer(ctx.engine, data, data_len)? {
            Some(first) => first,
            None => return Ok(WSAEINVAL),
        },
    };
    let Some(association) = completion_port_for(ctx.engine, ctx.state, socket, overlapped) else {
        return Ok(WSAEOPNOTSUPP);
    };
    let Some(port) = ctx.state.kernel.sync.port(association.0).cloned() else {
        return Ok(WSAEOPNOTSUPP);
    };
    let winsock = ctx.state.ws2();
    let in_flight =
        |call: &PendingCall| call.socket == socket && matches!(call.kind, Kind::Connect { .. });
    if winsock.pending_calls.iter().any(in_flight) {
        return Ok(WSAEALREADY);
    }
    match winsock.sockets.get_mut(&socket) {
        Some(HostSocket::Unbound {
            kind: SocketKind::Stream,
            ..
        }) => {}
        // `ConnectEx` asks for a bound socket, and callers bind to "any".
        // shortcut: the host picks the local address again; keep it when a
        // program binds to one that matters.
        Some(slot @ HostSocket::TcpListener(_)) => {
            *slot = HostSocket::Unbound {
                family: match peer {
                    GuestSockAddr::V4(_) => AF_INET,
                    GuestSockAddr::V6(_) => AF_INET6,
                },
                kind: SocketKind::Stream,
            };
        }
        Some(HostSocket::TcpStream(_)) => return Ok(WSAEISCONN),
        Some(_) => return Ok(WSAEINVAL),
        None => return Ok(WSAENOTSOCK),
    }
    let sent = u32::try_from(first.len()).unwrap_or(0);
    let peer = peer.to_socket_addr();
    let attempt = ConnectAttempt::start(None, None, move || {
        let mut stream = TcpStream::connect(peer)?;
        stream.write_all(&first)?;
        Ok(stream)
    });
    let attempt = match attempt {
        Ok(attempt) => attempt,
        Err(error) => return Ok(wsa_error_from_io(&error)),
    };
    write_overlapped(ctx.engine, overlapped, super::STATUS_PENDING, 0);
    attempt.tell(port.wake_queue());
    ctx.state.ws2().pending_calls.push(PendingCall {
        socket,
        association,
        overlapped,
        kind: Kind::Connect { attempt, sent },
    });
    Ok(WSA_IO_PENDING)
}

/// `BOOL AcceptEx(SOCKET sListenSocket, SOCKET sAcceptSocket, PVOID
/// lpOutputBuffer, DWORD dwReceiveDataLength, DWORD dwLocalAddressLength, DWORD
/// dwRemoteAddressLength, LPDWORD lpdwBytesReceived, LPOVERLAPPED)`
pub(super) fn handle_accept_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    match start_accept(ctx)? {
        0 => finish(ctx.engine, 1),
        code => {
            ctx.state.set_last_error(code);
            finish(ctx.engine, 0)
        }
    }
}

/// Take a caller that is there or wait for one; the result is a Winsock code.
///
/// shortcut: an accept that also wants the first data is refused. libuv, Dart
/// and Go ask for none.
fn start_accept(ctx: &mut HandlerContext<'_>) -> Result<u32> {
    let listener = ctx.engine.read_rcx()?;
    let socket = ctx.engine.read_rdx()?;
    let buffer = ctx.engine.read_r8()?;
    let data_length = low_u32(ctx.engine.read_r9()?, "AcceptEx dwReceiveDataLength")?;
    let local_length = low_u32(arg(ctx.engine, 4)?, "AcceptEx dwLocalAddressLength")?;
    let overlapped = arg(ctx.engine, 7)?;
    if buffer == 0 {
        return Ok(WSAEFAULT);
    }
    let Some(association) = completion_port_for(ctx.engine, ctx.state, listener, overlapped) else {
        return Ok(WSAEOPNOTSUPP);
    };
    let Some(port) = ctx.state.kernel.sync.port(association.0).cloned() else {
        return Ok(WSAEOPNOTSUPP);
    };
    if data_length != 0 {
        return Ok(WSAEOPNOTSUPP);
    }
    let into = Accepted {
        socket,
        local: buffer,
        remote: buffer.wrapping_add(u64::from(local_length)),
    };
    match accept(ctx.engine, ctx.state.ws2(), listener, into)? {
        Ok(bytes) => {
            finish_on_port(ctx.engine, ctx.state, association, overlapped, 0, bytes);
            Ok(0)
        }
        Err(WSAEWOULDBLOCK) => {
            write_overlapped(ctx.engine, overlapped, super::STATUS_PENDING, 0);
            let winsock = ctx.state.ws2();
            let watch = match watch(winsock, listener, port.wake_queue()) {
                Ok(watch) => watch,
                Err(error) => return Ok(wsa_error_from_io(&error)),
            };
            winsock.pending_calls.push(PendingCall {
                socket: listener,
                association,
                overlapped,
                kind: Kind::Accept {
                    into,
                    _watch: watch,
                },
            });
            Ok(WSA_IO_PENDING)
        }
        Err(code) => Ok(code),
    }
}

/// Give the next caller of `listener` to the socket the program made for it.
/// The inner error is a Winsock code, `WSAEWOULDBLOCK` without a caller.
fn accept(
    engine: &mut dyn CpuEngine,
    winsock: &mut super::Ws2State,
    listener: u64,
    into: Accepted,
) -> Result<std::result::Result<u32, u32>> {
    match winsock.sockets.get(&into.socket) {
        Some(HostSocket::Unbound {
            kind: SocketKind::Stream,
            ..
        }) => {}
        Some(_) => return Ok(Err(WSAEINVAL)),
        None => return Ok(Err(WSAENOTSOCK)),
    }
    if !matches!(
        winsock.sockets.get(&listener),
        Some(HostSocket::TcpListener(_))
    ) {
        return Ok(Err(WSAEINVAL));
    }
    // The look takes the caller off the host's queue.
    if !winsock.is_readable(listener) {
        return Ok(Err(WSAEWOULDBLOCK));
    }
    let waiting = winsock.pending_accepts.get_mut(&listener);
    let Some(stream) = waiting.and_then(Vec::pop) else {
        return Ok(Err(WSAEWOULDBLOCK));
    };
    for (va, address) in [
        (into.local, stream.local_addr()),
        (into.remote, stream.peer_addr()),
    ] {
        if let Ok(address) = address {
            let address = GuestSockAddr::from_socket_addr(address);
            if let Err(code) = write_guest_sockaddr(engine, va, 0, address)? {
                return Ok(Err(code));
            }
        }
    }
    winsock
        .sockets
        .insert(into.socket, HostSocket::TcpStream(stream));
    Ok(Ok(0))
}

/// `void GetAcceptExSockaddrs(PVOID lpOutputBuffer, DWORD dwReceiveDataLength,
/// DWORD dwLocalAddressLength, DWORD dwRemoteAddressLength, LPSOCKADDR *local,
/// LPINT localLength, LPSOCKADDR *remote, LPINT remoteLength)`
pub(super) fn handle_get_accept_ex_sockaddrs(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let low = |value: u64| value & u64::from(u32::MAX);
    let local = ctx
        .engine
        .read_rcx()?
        .wrapping_add(low(ctx.engine.read_rdx()?));
    let remote = local.wrapping_add(low(ctx.engine.read_r8()?));
    for (address, out, length_out) in [(local, 4, 5), (remote, 6, 7)] {
        let (out, length_out) = (arg(ctx.engine, out)?, arg(ctx.engine, length_out)?);
        let family = crate::guest_memory::read_u16(ctx.engine, address)?;
        let length = if family == AF_INET6 { 28 } else { 16 };
        write_u64(ctx.engine, out, address)?;
        write_u32(ctx.engine, length_out, length)?;
    }
    finish(ctx.engine, 0)
}

/// `BOOL DisconnectEx(SOCKET, LPOVERLAPPED, DWORD dwFlags, DWORD dwReserved)`:
/// both directions are closed, and an overlapped call hears of it on its port.
///
/// shortcut: `TF_REUSE_SOCKET` is not honoured, the socket cannot connect again.
pub(super) fn handle_disconnect_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let socket = ctx.engine.read_rcx()?;
    let overlapped = ctx.engine.read_rdx()?;
    let Some(HostSocket::TcpStream(stream)) = ctx.state.ws2().sockets.get(&socket) else {
        ctx.state.set_last_error(WSAENOTCONN);
        return finish(ctx.engine, 0);
    };
    // A peer that is gone already is as disconnected as asked.
    let _gone = stream.shutdown(std::net::Shutdown::Both);
    if let Some(association) = completion_port_for(ctx.engine, ctx.state, socket, overlapped) {
        finish_on_port(ctx.engine, ctx.state, association, overlapped, 0, 0);
    }
    finish(ctx.engine, 1)
}

/// Run an overlapped `WSARecv` or `WSARecvFrom` whose socket has a port.
/// `None` for every other call.
pub(super) fn receive(
    ctx: &mut HandlerContext<'_>,
    name: &str,
    socket: u64,
) -> Result<Option<WinApiHandlerResult>> {
    let with_sender = name.eq_ignore_ascii_case("wsarecvfrom");
    if !with_sender && !name.eq_ignore_ascii_case("wsarecv") {
        return Ok(None);
    }
    let overlapped = arg(ctx.engine, if with_sender { 7 } else { 5 })?;
    let Some(association) = completion_port_for(ctx.engine, ctx.state, socket, overlapped) else {
        return Ok(None);
    };
    let buffers = ctx.engine.read_rdx()?;
    let count = low_u32(ctx.engine.read_r8()?, "WSARecv count")?;
    let received = ctx.engine.read_r9()?;
    let flags = arg(ctx.engine, 4)?;
    if buffers == 0 || count == 0 {
        return finish_wsa_error(ctx.engine, ctx.state, WSAEFAULT).map(Some);
    }
    let into = Destination {
        buffer: read_u64(ctx.engine, buffers.wrapping_add(8))?,
        length: usize::try_from(read_u32(ctx.engine, buffers)?)?.min(MAX_IO_COPY),
        flags: read_wsa_recv_flags(ctx.engine, flags)?,
        from: if with_sender {
            (arg(ctx.engine, 5)?, arg(ctx.engine, 6)?)
        } else {
            (0, 0)
        },
    };
    match take(ctx.engine, ctx.state, socket, into)? {
        Ok(bytes) => {
            if received != 0 {
                write_u32(ctx.engine, received, bytes)?;
            }
            // Windows posts the packet of a call that ended at once, too.
            finish_on_port(ctx.engine, ctx.state, association, overlapped, 0, bytes);
            finish(ctx.engine, 0).map(Some)
        }
        Err(WSAEWOULDBLOCK) => {
            write_overlapped(ctx.engine, overlapped, super::STATUS_PENDING, 0);
            let Some(port) = ctx.state.kernel.sync.port(association.0).cloned() else {
                return finish_wsa_error(ctx.engine, ctx.state, WSAEINVAL).map(Some);
            };
            let winsock = ctx.state.ws2();
            // The host reports at once what arrived since the look above.
            let watch = match watch(winsock, socket, port.wake_queue()) {
                Ok(watch) => watch,
                Err(error) => {
                    let code = wsa_error_from_io(&error);
                    return finish_wsa_error(ctx.engine, ctx.state, code).map(Some);
                }
            };
            winsock.pending_calls.push(PendingCall {
                socket,
                association,
                overlapped,
                kind: Kind::Receive {
                    into,
                    _watch: watch,
                },
            });
            finish_wsa_error(ctx.engine, ctx.state, WSA_IO_PENDING).map(Some)
        }
        Err(code) => finish_wsa_error(ctx.engine, ctx.state, code).map(Some),
    }
}

/// Read what is there. The inner error is a Winsock code, `WSAEWOULDBLOCK` for
/// a socket with nothing to read.
fn take(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    socket: u64,
    into: Destination,
) -> Result<std::result::Result<u32, u32>> {
    let winsock = state.ws2();
    match winsock.sockets.get(&socket) {
        None => return Ok(Err(WSAENOTSOCK)),
        Some(HostSocket::Unbound {
            kind: SocketKind::Dgram,
            ..
        }) => {
            let _bound = ensure_datagram(winsock, socket);
        }
        Some(HostSocket::Unbound { .. } | HostSocket::TcpListener(_)) => {
            return Ok(Err(WSAENOTCONN));
        }
        Some(HostSocket::TcpStream(_) | HostSocket::Udp(_)) => {}
    }
    if !winsock.is_readable(socket) {
        return Ok(Err(WSAEWOULDBLOCK));
    }
    // A receive of nothing asks when there is something, and leaves it there.
    if into.length == 0 {
        return Ok(Ok(0));
    }
    let mut bytes = vec![0_u8; into.length];
    let (read, peer, error) = read_datagram_or_stream(state, socket, &mut bytes, into.flags, true);
    if let Some(code) = error {
        return Ok(Err(code));
    }
    engine.mem_write(into.buffer, bytes.get(..read).unwrap_or_default())?;
    if let Some(peer) = peer {
        let (name, name_len) = into.from;
        let sender = GuestSockAddr::from_socket_addr(peer);
        if let Err(code) = write_guest_sockaddr(engine, name, name_len, sender)? {
            return Ok(Err(code));
        }
    }
    Ok(Ok(u32::try_from(read).unwrap_or(0)))
}

/// Finish the calls of the port `port` that can finish now.
pub(crate) fn service_port(engine: &mut dyn CpuEngine, state: &mut WinApiState, port: u64) {
    let mut index = 0;
    while let Some(call) = state.ws2().pending_calls.get(index) {
        if call.association.0 != port {
            index += 1;
            continue;
        }
        let socket = call.socket;
        let outcome = match &call.kind {
            Kind::Connect { attempt, sent } => {
                let sent = *sent;
                attempt.take_settled().map(|settled| {
                    match state.ws2().install_connect(socket, settled.outcome) {
                        0 => Ok(sent),
                        code => Err(code),
                    }
                })
            }
            Kind::Accept { into, .. } => {
                let into = *into;
                match accept(engine, state.ws2(), socket, into) {
                    Ok(Err(WSAEWOULDBLOCK)) => None,
                    Ok(outcome) => Some(outcome),
                    Err(error) => {
                        tracing::warn!(socket, %error, "overlapped accept");
                        Some(Err(WSAEFAULT))
                    }
                }
            }
            Kind::Receive { into, .. } => {
                let into = *into;
                match take(engine, state, socket, into) {
                    Ok(Err(WSAEWOULDBLOCK)) => None,
                    Ok(outcome) => Some(outcome),
                    Err(error) => {
                        tracing::warn!(socket, %error, "overlapped receive");
                        Some(Err(WSAEFAULT))
                    }
                }
            }
        };
        match outcome {
            None => index += 1,
            Some(outcome) => {
                let call = state.ws2().pending_calls.remove(index);
                let (code, bytes) = outcome.map_or_else(|code| (code, 0), |bytes| (0, bytes));
                finish_on_port(
                    engine,
                    state,
                    call.association,
                    call.overlapped,
                    code,
                    bytes,
                );
            }
        }
    }
}

/// Abort the calls in flight on `socket`: the one with `overlapped`, or all.
pub(crate) fn cancel(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    socket: u64,
    overlapped: Option<u64>,
) {
    let cancelled: Vec<PendingCall> = state
        .ws2()
        .pending_calls
        .extract_if(.., |call| {
            call.socket == socket && overlapped.is_none_or(|one| one == call.overlapped)
        })
        .collect();
    for call in cancelled {
        finish_on_port(engine, state, call.association, call.overlapped, ABORTED, 0);
    }
}

/// The Winsock code of a call that left `status` in its `OVERLAPPED`; `None`
/// for one that succeeded.
pub(super) fn code_of(status: u64) -> Option<u32> {
    use super::{
        WSAECONNABORTED, WSAECONNREFUSED, WSAECONNRESET, WSAEHOSTUNREACH, WSAENETUNREACH,
        WSAETIMEDOUT, WSASYSCALLFAILURE,
    };
    const CODES: [u32; 7] = [
        ABORTED,
        WSAECONNREFUSED,
        WSAECONNRESET,
        WSAECONNABORTED,
        WSAETIMEDOUT,
        WSAENETUNREACH,
        WSAEHOSTUNREACH,
    ];
    (status != 0).then(|| {
        CODES
            .into_iter()
            .find(|&code| packet_ntstatus(code) == status)
            .unwrap_or(WSASYSCALLFAILURE)
    })
}
