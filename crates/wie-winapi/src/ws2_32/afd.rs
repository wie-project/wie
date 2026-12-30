//! `\Device\Afd`: the readiness poll under Winsock.
//!
//! mio (all of tokio) and wepoll open the device themselves, bind it to their
//! completion port and ask it which sockets are ready. A poll with nothing to
//! report is kept here; the thread that waits on the port finishes it.
//!
//! shortcut: one socket per poll and no timeout, which is all mio and wepoll
//! ask for. Read the whole array and arm a deadline when a program needs them.

use std::sync::Arc;

use anyhow::Result;
use wie_cpu::CpuEngine;

use super::wait::watch;
use super::watch::HostWatch;
use super::{HostSocket, POLLERR, POLLHUP, POLLIN, POLLWRNORM, STATUS_PENDING, Ws2State};
use crate::WinApiState;
use crate::guest_memory::{read_u32, read_u64, write_u32, write_u64};
use crate::kernel32::os_floor::{completion_port_of, post_packet, write_overlapped};
use crate::pthread::WakeQueue;

/// `IOCTL_AFD_POLL`.
pub(crate) const IOCTL_AFD_POLL: u64 = 0x0001_2024;

const STATUS_INVALID_PARAMETER: u64 = 0xC000_000D;
/// `ERROR_OPERATION_ABORTED`.
const ABORTED: u32 = 995;

// AFD_POLL_INFO: the count, then from 16 on `{ HANDLE, events, status }`.
const POLL_COUNT: u64 = 8;
const POLL_HANDLE: u64 = 16;
const POLL_EVENTS: u64 = 24;
const POLL_STATUS: u64 = 28;
const POLL_SIZE: u32 = 32;

// AFD_POLL_*
const RECEIVE: u32 = 0x1;
const SEND: u32 = 0x4;
const DISCONNECT: u32 = 0x8;
const ABORT: u32 = 0x10;
const LOCAL_CLOSE: u32 = 0x20;
const ACCEPT: u32 = 0x80;
const CONNECT_FAIL: u32 = 0x100;

/// Where a poll reports to.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Request {
    pub(crate) device: u64,
    pub(crate) io_status: u64,
    /// `ApcContext`, which the completion packet carries.
    pub(crate) context: u64,
    pub(crate) input: u64,
    pub(crate) output: u64,
}

/// One poll in flight.
#[derive(Debug)]
pub(super) struct PendingPoll {
    request: Request,
    association: (u64, u64),
    socket: u64,
    events: u32,
    wake: Arc<WakeQueue>,
    watch: Option<HostWatch>,
}

impl Ws2State {
    /// Have the polls for `socket` look again. Their watches go, since each
    /// keeps the host socket open.
    pub(super) fn wake_polls(&mut self, socket: u64) {
        for poll in self.polls.iter_mut().filter(|poll| poll.socket == socket) {
            poll.watch = None;
            poll.wake.wake();
        }
    }

    /// The device handle `device` closed: nobody hears of its polls any more.
    pub(crate) fn forget_polls(&mut self, device: u64) {
        self.polls.retain(|poll| poll.request.device != device);
    }

    /// Which of the `asked` events are true of `socket` now.
    fn poll_events(&mut self, socket: u64, asked: u32) -> u32 {
        // A closed socket is reported whether or not it was asked for.
        let found = match self.sockets.get(&socket) {
            None => return LOCAL_CLOSE,
            Some(HostSocket::Unbound { .. }) if self.connect_failed(socket) => CONNECT_FAIL,
            Some(HostSocket::Unbound { .. }) => 0,
            Some(HostSocket::TcpListener(_)) => {
                if asked & ACCEPT != 0 && self.is_readable(socket) {
                    ACCEPT
                } else {
                    0
                }
            }
            Some(HostSocket::TcpStream(_) | HostSocket::Udp(_)) => {
                let bits = super::probe_events(self, socket, POLLIN | POLLWRNORM);
                let mut found = if bits & POLLHUP != 0 {
                    DISCONNECT
                } else if bits & POLLIN != 0 {
                    RECEIVE
                } else {
                    0
                };
                if bits & POLLERR != 0 {
                    found |= ABORT;
                }
                if bits & POLLWRNORM != 0 {
                    found |= SEND;
                }
                found
            }
        };
        found & asked
    }
}

/// `NtDeviceIoControlFile(IOCTL_AFD_POLL)`: the status of the call. The result
/// always comes through the port, also when a socket is ready already.
pub(crate) fn start_poll(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    request: Request,
    lengths: (u64, u64),
) -> Result<u64> {
    if request.input == 0 || request.output == 0 || lengths.0.min(lengths.1) < u64::from(POLL_SIZE)
    {
        return Ok(STATUS_INVALID_PARAMETER);
    }
    if read_u32(engine, request.input + POLL_COUNT)? != 1 {
        return Ok(STATUS_INVALID_PARAMETER);
    }
    let association = completion_port_of(state, request.device);
    let Some((association, port)) =
        association.and_then(|it| Some((it, state.kernel.sync.port(it.0).cloned()?)))
    else {
        return Ok(STATUS_INVALID_PARAMETER);
    };
    let socket = read_u64(engine, request.input + POLL_HANDLE)?;
    let events = read_u32(engine, request.input + POLL_EVENTS)?;
    write_overlapped(engine, request.io_status, STATUS_PENDING, 0);
    state.ws2().polls.push(PendingPoll {
        request,
        association,
        socket,
        events,
        wake: Arc::clone(port.wake_queue()),
        watch: None,
    });
    service_port(engine, state, association.0);
    Ok(STATUS_PENDING)
}

/// Finish the polls of the port `port` that have something to report, and watch
/// the sockets of the others.
pub(super) fn service_port(engine: &mut dyn CpuEngine, state: &mut WinApiState, port: u64) {
    if state.ws2().polls.is_empty() {
        return;
    }
    super::settle_connects(engine, state);
    let winsock = state.ws2();
    let mut ready = Vec::new();
    for mut poll in std::mem::take(&mut winsock.polls) {
        if poll.association.0 == port {
            // Before the look: the host reports what becomes true after it.
            arm(winsock, &mut poll);
            let events = winsock.poll_events(poll.socket, poll.events);
            if events != 0 {
                ready.push((poll, events));
                continue;
            }
        }
        winsock.polls.push(poll);
    }
    for (poll, events) in ready {
        let request = poll.request;
        let written = write_u32(engine, request.output + POLL_COUNT, 1)
            .and_then(|()| write_u64(engine, request.output + POLL_HANDLE, poll.socket))
            .and_then(|()| write_u32(engine, request.output + POLL_EVENTS, events))
            .and_then(|()| write_u32(engine, request.output + POLL_STATUS, 0));
        if let Err(error) = written {
            tracing::warn!(%error, "AFD poll result");
        }
        finish(engine, state, &poll, 0, POLL_SIZE);
    }
}

fn arm(winsock: &Ws2State, poll: &mut PendingPoll) {
    if poll.watch.is_some() {
        return;
    }
    if let Some(attempt) = winsock.connects.get(&poll.socket) {
        attempt.tell(&poll.wake);
    }
    match watch(winsock, poll.socket, &poll.wake) {
        Ok(watch) => poll.watch = watch,
        Err(error) => tracing::warn!(socket = poll.socket, %error, "AFD poll: no watch"),
    }
}

/// `NtCancelIoFileEx` on the device: the poll with this `IO_STATUS_BLOCK`, or
/// all of them.
pub(super) fn cancel(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    device: u64,
    io_status: Option<u64>,
) {
    let cancelled: Vec<PendingPoll> = state
        .ws2()
        .polls
        .extract_if(.., |poll| {
            poll.request.device == device
                && io_status.is_none_or(|one| one == poll.request.io_status)
        })
        .collect();
    for poll in cancelled {
        finish(engine, state, &poll, ABORTED, 0);
    }
}

fn finish(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    poll: &PendingPoll,
    status: u32,
    bytes: u32,
) {
    let status_code = crate::kernel32::os_floor::packet_ntstatus(status);
    write_overlapped(engine, poll.request.io_status, status_code, bytes);
    // Without a context Windows posts no packet.
    if poll.request.context != 0 {
        post_packet(state, poll.association, poll.request.context, status, bytes);
    }
}
