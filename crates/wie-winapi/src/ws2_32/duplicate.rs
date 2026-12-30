//! `WSADuplicateSocket`: a second handle of a socket, in this process or another.
//!
//! The caller gets a `WSAPROTOCOL_INFOW` that names the socket, and `WSASocket`
//! turns it into a handle. The guests of one application share the host process,
//! so a table finds the socket for any of them.

use std::sync::{Mutex, PoisonError};

use anyhow::{Context as _, Result};

use super::{
    AF_INET, AF_INET6, AF_UNSPEC, HostSocket, IPPROTO_TCP, IPPROTO_UDP, SOCK_DGRAM, SOCK_STREAM,
    SocketKind, SocketOptions, WSAEINVAL, WSAENOTSOCK, finish, finish_wsa_error, wsa_error_from_io,
};
use crate::guest_memory::{read_u32, write_bytes};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

// `WSAPROTOCOL_INFOW` (winsock2.h).
const INFO_SIZE: usize = 628;
const INFO_VERSION: usize = 72;
const INFO_FAMILY: usize = 76;
const INFO_TYPE: usize = 88;
const INFO_PROTOCOL: usize = 92;
/// `dwProviderReserved`, which is the provider's own.
const INFO_RESERVED: usize = 112;

/// A socket between the two calls.
struct Duplicate {
    id: u32,
    socket: HostSocket,
    options: SocketOptions,
    nonblocking: bool,
}

static WAITING: Mutex<(u32, Vec<Duplicate>)> = Mutex::new((0, Vec::new()));

impl HostSocket {
    fn second(&self) -> std::io::Result<Self> {
        Ok(match self {
            // shortcut: what one handle binds or connects later the other does
            // not get, share the host object when a program duplicates that early.
            Self::Unbound { family, kind } => Self::Unbound {
                family: *family,
                kind: *kind,
            },
            Self::TcpListener(listener) => Self::TcpListener(listener.try_clone()?),
            Self::TcpStream(stream) => Self::TcpStream(stream.try_clone()?),
            Self::Udp(socket) => Self::Udp(socket.try_clone()?),
        })
    }

    /// The family, asked from the address when the guest did not say.
    fn known_family(&self) -> u16 {
        let address = match self {
            Self::Unbound { family, .. } => return *family,
            Self::TcpListener(listener) => listener.local_addr(),
            Self::TcpStream(stream) => stream.local_addr(),
            Self::Udp(socket) => socket.local_addr(),
        };
        match address {
            Ok(address) if address.is_ipv6() => AF_INET6,
            Ok(_) => AF_INET,
            Err(_) => AF_UNSPEC,
        }
    }
}

/// `int WSADuplicateSocketW(SOCKET s, DWORD dwProcessId, LPWSAPROTOCOL_INFOW info)`
pub(super) fn handle_wsa_duplicate_socket_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let socket = arg(&mut *ctx.engine, 0).context("WSADuplicateSocketW socket")?;
    let info = arg(&mut *ctx.engine, 2).context("WSADuplicateSocketW info")?;
    if info == 0 {
        return finish_wsa_error(&mut *ctx.engine, ctx.state, WSAEINVAL);
    }
    let winsock = ctx.state.ws2();
    let Some(host) = winsock.sockets.get(&socket) else {
        return finish_wsa_error(&mut *ctx.engine, ctx.state, WSAENOTSOCK);
    };
    let copy = match host.second() {
        Ok(copy) => copy,
        Err(error) => {
            let code = wsa_error_from_io(&error);
            return finish_wsa_error(&mut *ctx.engine, ctx.state, code);
        }
    };
    let (family, kind) = (host.known_family(), host.kind());
    let options = winsock.options.get(&socket).cloned().unwrap_or_default();
    let nonblocking = winsock.is_nonblocking(socket);
    let id = {
        let mut waiting = WAITING.lock().unwrap_or_else(PoisonError::into_inner);
        waiting.0 = waiting.0.wrapping_add(1).max(1);
        let id = waiting.0;
        waiting.1.push(Duplicate {
            id,
            socket: copy,
            options,
            nonblocking,
        });
        id
    };
    let (kind, protocol) = match kind {
        Some(SocketKind::Dgram) => (SOCK_DGRAM, IPPROTO_UDP),
        _ => (SOCK_STREAM, IPPROTO_TCP),
    };
    let mut bytes = [0_u8; INFO_SIZE];
    for (at, value) in [
        (INFO_VERSION, 2),
        (INFO_FAMILY, u32::from(family)),
        (INFO_TYPE, u32::try_from(kind).unwrap_or_default()),
        (INFO_PROTOCOL, u32::try_from(protocol).unwrap_or_default()),
        (INFO_RESERVED, id),
    ] {
        if let Some(field) = bytes.get_mut(at..at + 4) {
            field.copy_from_slice(&value.to_le_bytes());
        }
    }
    write_bytes(&mut *ctx.engine, info, &bytes)?;
    finish(&mut *ctx.engine, 0)
}

/// `SOCKET WSASocketW(int af, int type, int protocol, LPWSAPROTOCOL_INFOW info,
/// GROUP g, DWORD flags)`, which is `socket` unless `info` names one.
pub(super) fn handle_wsa_socket_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let info = arg(&mut *ctx.engine, 3).context("WSASocketW info")?;
    let id = if info == 0 {
        0
    } else {
        read_u32(&mut *ctx.engine, info + INFO_RESERVED as u64)?
    };
    if id == 0 {
        return super::handle_socket(ctx);
    }
    let copy = {
        let mut waiting = WAITING.lock().unwrap_or_else(PoisonError::into_inner);
        let at = waiting.1.iter().position(|known| known.id == id);
        at.map(|at| waiting.1.swap_remove(at))
    };
    let Some(copy) = copy else {
        return finish_wsa_error(&mut *ctx.engine, ctx.state, WSAEINVAL);
    };
    let winsock = ctx.state.ws2();
    let handle = winsock.insert_socket(copy.socket);
    winsock.options.insert(handle, copy.options);
    winsock.set_nonblocking(handle, copy.nonblocking);
    finish(&mut *ctx.engine, handle)
}
