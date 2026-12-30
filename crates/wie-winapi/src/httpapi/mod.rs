//! `httpapi.dll`, the HTTP Server API: a program registers URLs and takes the
//! requests for them from a queue. .NET's `HttpListener` is made of it.
//!
//! Wine's DLL needs its kernel driver `http.sys`, so the host does both parts:
//! [`server`] talks to the clients, this file to the program.
//!
//! A request queue is a file handle, since a program binds it to a completion
//! port and closes it like one. An overlapped call that succeeds always reports
//! through the port, also when it had nothing to wait for.
//!
//! shortcut: plain HTTP only, and one value per known response header. TLS needs
//! the certificate that `netsh http add sslcert` binds on Windows.

mod server;

use std::collections::HashSet;

use anyhow::Result;
use foldhash::HashMap;
use wie_cpu::CpuEngine;

use crate::guest_memory::{
    read_bytes, read_u16, read_u32, read_u64, write_bytes, write_u32, write_u64,
};
use crate::guest_string::read_arg_string;
use crate::kernel32::os_floor::{
    completion_port_for, finish_on_port, park_until, signal_overlapped_event, write_overlapped,
};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult, WinApiState};
use server::{Prefix, Refused, Request, Server, response_head};

const NO_ERROR: u64 = 0;
const ERROR_FILE_NOT_FOUND: u64 = 2;
const ERROR_INVALID_HANDLE: u64 = 6;
const ERROR_SHARING_VIOLATION: u64 = 32;
const ERROR_HANDLE_EOF: u64 = 38;
const ERROR_NOT_SUPPORTED: u64 = 50;
const ERROR_INVALID_PARAMETER: u64 = 87;
const ERROR_ALREADY_EXISTS: u64 = 183;
const ERROR_MORE_DATA: u32 = 234;
const ERROR_OPERATION_ABORTED: u32 = 995;
const ERROR_IO_PENDING: u64 = 997;
const ERROR_CONNECTION_INVALID: u64 = 1229;
const STATUS_PENDING: u64 = 0x103;

/// `HTTP_REQUEST_V2` on x64.
const REQUEST_SIZE: usize = 864;
/// The most body bytes one call sends.
const MAX_SEND: u64 = 1 << 30;

/// `HTTP_VERB`, from 3 on.
const VERBS: [&[u8]; 17] = [
    b"OPTIONS",
    b"GET",
    b"HEAD",
    b"POST",
    b"PUT",
    b"DELETE",
    b"TRACE",
    b"CONNECT",
    b"TRACK",
    b"MOVE",
    b"COPY",
    b"PROPFIND",
    b"PROPPATCH",
    b"MKCOL",
    b"LOCK",
    b"UNLOCK",
    b"SEARCH",
];
const VERB_UNKNOWN: u32 = 1;

/// The first ids of `HTTP_HEADER_ID`, which both directions share.
const GENERAL_HEADERS: [&str; 20] = [
    "Cache-Control",
    "Connection",
    "Date",
    "Keep-Alive",
    "Pragma",
    "Trailer",
    "Transfer-Encoding",
    "Upgrade",
    "Via",
    "Warning",
    "Allow",
    "Content-Length",
    "Content-Type",
    "Content-Encoding",
    "Content-Language",
    "Content-Location",
    "Content-MD5",
    "Content-Range",
    "Expires",
    "Last-Modified",
];
/// Its ids for a request, from 20 on.
const REQUEST_HEADERS: [&str; 21] = [
    "Accept",
    "Accept-Charset",
    "Accept-Encoding",
    "Accept-Language",
    "Authorization",
    "Cookie",
    "Expect",
    "From",
    "Host",
    "If-Match",
    "If-Modified-Since",
    "If-None-Match",
    "If-Range",
    "If-Unmodified-Since",
    "Max-Forwards",
    "Proxy-Authorization",
    "Referer",
    "Range",
    "TE",
    "Translate",
    "User-Agent",
];
/// Its ids for a response, from 20 on.
const RESPONSE_HEADERS: [&str; 10] = [
    "Accept-Ranges",
    "Age",
    "ETag",
    "Location",
    "Proxy-Authenticate",
    "Retry-After",
    "Server",
    "Set-Cookie",
    "Vary",
    "WWW-Authenticate",
];

crate::soft_dispatch::soft_exports! {
    ("httpaddurl", add_url),
    ("httpaddurltourlgroup", add_url_to_group),
    ("httpcancelhttprequest", cancel_request),
    ("httpcloserequestqueue", close_queue),
    ("httpcloseserversession", close_session),
    ("httpcloseurlgroup", close_group),
    ("httpcreatehttphandle", create_handle),
    ("httpcreaterequestqueue", create_queue),
    ("httpcreateserversession", create_session),
    ("httpcreateurlgroup", create_group),
    ("httpdeleteserviceconfiguration", accept),
    ("httpinitialize", accept),
    ("httpqueryserviceconfiguration", no_configuration),
    ("httpreceiveclientcertificate", not_supported),
    ("httpreceivehttprequest", receive_request),
    ("httpreceiverequestentitybody", receive_body),
    ("httpremoveurl", remove_url),
    ("httpremoveurlfromurlgroup", remove_url_from_group),
    ("httpsendhttpresponse", send_response),
    ("httpsendresponseentitybody", send_body),
    ("httpsetrequestqueueproperty", accept),
    ("httpsetserversessionproperty", accept),
    ("httpsetserviceconfiguration", accept),
    ("httpseturlgroupproperty", set_group_property),
    ("httpshutdownrequestqueue", shutdown_queue),
    ("httpterminate", accept),
    ("httpwaitfordisconnect", not_supported),
}

/// An overlapped `HttpReceiveHttpRequest` that waits for a request.
#[derive(Debug, Clone, Copy)]
struct PendingReceive {
    queue: u64,
    association: (u64, u64),
    buffer: u64,
    length: u64,
    overlapped: u64,
}

/// The server sessions, URL groups and request queues of one process.
#[derive(Debug, Default)]
pub struct HttpState {
    server: Server,
    queues: HashSet<u64>,
    /// Each URL group with its server session.
    groups: HashMap<u64, u64>,
    sessions: HashSet<u64>,
    last_id: u64,
    pending: Vec<PendingReceive>,
}

impl HttpState {
    fn next_id(&mut self) -> u64 {
        /// Above every handle, which name URL groups too ([`add_url`]).
        const IDS: u64 = 0xFB00_0000_0000_0000;
        self.last_id += 1;
        IDS | self.last_id
    }

    pub(crate) fn is_queue(&self, handle: u64) -> bool {
        self.queues.contains(&handle)
    }

    /// `handle` closed, which may be a request queue.
    pub(crate) fn forget(&mut self, handle: u64) {
        if self.queues.remove(&handle) {
            self.pending.retain(|receive| receive.queue != handle);
            self.server.remove_queue(handle);
            self.server.remove_urls(handle, None);
        }
    }

    fn drop_group(&mut self, group: u64) {
        self.server.remove_urls(group, None);
        self.server.bind(group, None);
    }
}

fn accept(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(NO_ERROR)
}

fn not_supported(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(ERROR_NOT_SUPPORTED)
}

/// `HttpQueryServiceConfiguration`: nobody configured anything.
fn no_configuration(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(ERROR_FILE_NOT_FOUND)
}

/// `HttpCreateHttpHandle(PHANDLE, ULONG)`
fn create_handle(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    new_queue(ctx, 0)
}

/// `HttpCreateRequestQueue(HTTPAPI_VERSION, PCWSTR name, PSECURITY_ATTRIBUTES,
/// ULONG flags, PHANDLE)`
fn create_queue(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    new_queue(ctx, 4)
}

fn new_queue(ctx: &mut HandlerContext<'_>, out: usize) -> Result<WinApiHandlerResult> {
    let out = arg(ctx.engine, out)?;
    if out == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let queue = crate::kernel32::file_io::open_guest_path(ctx.state, "NUL")?;
    let http = ctx.state.httpapi();
    http.queues.insert(queue);
    http.server.add_queue(queue);
    write_u64(ctx.engine, out, queue)?;
    ctx.finish(NO_ERROR)
}

/// `HttpCloseRequestQueue(HANDLE)`
fn close_queue(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    if !ctx.state.httpapi().is_queue(queue) {
        return ctx.finish(ERROR_INVALID_HANDLE);
    }
    let _known = crate::handle_table::close(Some(&mut *ctx.engine), ctx.state, queue);
    ctx.finish(NO_ERROR)
}

/// `HttpShutdownRequestQueue(HANDLE)`: nobody waits on it any longer.
fn shutdown_queue(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    cancel(ctx.engine, ctx.state, queue, None);
    ctx.finish(NO_ERROR)
}

/// `HttpCreateServerSession(HTTPAPI_VERSION, PHTTP_SERVER_SESSION_ID, ULONG)`
fn create_session(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out = ctx.engine.read_rdx()?;
    if out == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let http = ctx.state.httpapi();
    let id = http.next_id();
    http.sessions.insert(id);
    write_u64(ctx.engine, out, id)?;
    ctx.finish(NO_ERROR)
}

/// `HttpCloseServerSession(HTTP_SERVER_SESSION_ID)`, its URL groups with it.
fn close_session(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let session = ctx.engine.read_rcx()?;
    let http = ctx.state.httpapi();
    if !http.sessions.remove(&session) {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let own = http.groups.iter().filter(|(_, of)| **of == session);
    for group in own.map(|(group, _)| *group).collect::<Vec<_>>() {
        http.groups.remove(&group);
        http.drop_group(group);
    }
    ctx.finish(NO_ERROR)
}

/// `HttpCreateUrlGroup(HTTP_SERVER_SESSION_ID, PHTTP_URL_GROUP_ID, ULONG)`
fn create_group(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let session = ctx.engine.read_rcx()?;
    let out = ctx.engine.read_rdx()?;
    let http = ctx.state.httpapi();
    if out == 0 || !http.sessions.contains(&session) {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let id = http.next_id();
    http.groups.insert(id, session);
    write_u64(ctx.engine, out, id)?;
    ctx.finish(NO_ERROR)
}

/// `HttpCloseUrlGroup(HTTP_URL_GROUP_ID)`
fn close_group(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let group = ctx.engine.read_rcx()?;
    let http = ctx.state.httpapi();
    if http.groups.remove(&group).is_none() {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    http.drop_group(group);
    ctx.finish(NO_ERROR)
}

/// `HttpSetUrlGroupProperty(HTTP_URL_GROUP_ID, HTTP_SERVER_PROPERTY, PVOID,
/// ULONG)`: which queue gets the requests. The other properties are limits and
/// authentication schemes, which change nothing here.
fn set_group_property(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const SERVER_BINDING: u64 = 7;
    let group = ctx.engine.read_rcx()?;
    let property = ctx.engine.read_rdx()? & 0xffff_ffff;
    let value = ctx.engine.read_r8()?;
    let length = ctx.engine.read_r9()? & 0xffff_ffff;
    if !ctx.state.httpapi().groups.contains_key(&group) {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    if property != SERVER_BINDING {
        return ctx.finish(NO_ERROR);
    }
    if value == 0 || length < 16 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    // HTTP_BINDING_INFO: whether there is a queue, and which.
    let present = read_u32(ctx.engine, value)? & 1 != 0;
    let queue = read_u64(ctx.engine, value + 8)?;
    let http = ctx.state.httpapi();
    if present && !http.is_queue(queue) {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    http.server.bind(group, present.then_some(queue));
    ctx.finish(NO_ERROR)
}

/// `HttpAddUrl(HANDLE, PCWSTR, PVOID)`: the first version of the API has no URL
/// groups, so the queue's handle names one.
fn add_url(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let http = ctx.state.httpapi();
    if !http.is_queue(queue) {
        return ctx.finish(ERROR_INVALID_HANDLE);
    }
    http.server.bind(queue, Some(queue));
    add(ctx, queue, 0)
}

/// `HttpAddUrlToUrlGroup(HTTP_URL_GROUP_ID, PCWSTR, HTTP_URL_CONTEXT, ULONG)`
fn add_url_to_group(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let group = ctx.engine.read_rcx()?;
    let context = ctx.engine.read_r8()?;
    if !ctx.state.httpapi().groups.contains_key(&group) {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    add(ctx, group, context)
}

fn url_arg(ctx: &mut HandlerContext<'_>) -> Result<String> {
    match ctx.engine.read_rdx()? {
        0 => Ok(String::new()),
        url => read_arg_string(ctx.engine, url, true),
    }
}

fn add(ctx: &mut HandlerContext<'_>, group: u64, context: u64) -> Result<WinApiHandlerResult> {
    let url = url_arg(ctx)?;
    let Some(prefix) = Prefix::parse(&url) else {
        let secure = url.to_ascii_lowercase().starts_with("https://");
        return ctx.finish(if secure {
            ERROR_NOT_SUPPORTED
        } else {
            ERROR_INVALID_PARAMETER
        });
    };
    let added = ctx.state.httpapi().server.add_url(group, prefix, context);
    ctx.finish(match added {
        Ok(()) => NO_ERROR,
        Err(Refused::Taken) => ERROR_ALREADY_EXISTS,
        Err(Refused::InUse) => ERROR_SHARING_VIOLATION,
    })
}

/// `HttpRemoveUrl(HANDLE, PCWSTR)`
fn remove_url(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    remove(ctx, false)
}

/// `HttpRemoveUrlFromUrlGroup(HTTP_URL_GROUP_ID, PCWSTR, ULONG)`
fn remove_url_from_group(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const REMOVE_ALL: u64 = 1;
    let all = ctx.engine.read_r8()? & REMOVE_ALL != 0;
    remove(ctx, all)
}

fn remove(ctx: &mut HandlerContext<'_>, all: bool) -> Result<WinApiHandlerResult> {
    let group = ctx.engine.read_rcx()?;
    let prefix = Prefix::parse(&url_arg(ctx)?);
    if prefix.is_none() && !all {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let one = prefix.as_ref().filter(|_| !all);
    let found = ctx.state.httpapi().server.remove_urls(group, one);
    ctx.finish(if found {
        NO_ERROR
    } else {
        ERROR_FILE_NOT_FOUND
    })
}

/// `HttpCancelHttpRequest(HANDLE, HTTP_REQUEST_ID, LPOVERLAPPED)`
fn cancel_request(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let id = ctx.engine.read_rdx()?;
    let overlapped = ctx.engine.read_r8()?;
    if !ctx.state.httpapi().server.cancel(queue, id) {
        return ctx.finish(ERROR_CONNECTION_INVALID);
    }
    succeed(ctx, queue, overlapped, 0, 0)
}

/// End a call that worked. `bytes` go to `out`, and to the overlapped call.
fn succeed(
    ctx: &mut HandlerContext<'_>,
    queue: u64,
    overlapped: u64,
    bytes: u32,
    out: u64,
) -> Result<WinApiHandlerResult> {
    if out != 0 {
        write_u32(ctx.engine, out, bytes)?;
    }
    if let Some(association) = completion_port_for(ctx.engine, ctx.state, queue, overlapped) {
        finish_on_port(ctx.engine, ctx.state, association, overlapped, 0, bytes);
        return ctx.finish(ERROR_IO_PENDING);
    }
    write_overlapped(ctx.engine, overlapped, 0, bytes);
    signal_overlapped_event(ctx.engine, ctx.state, overlapped);
    ctx.finish(NO_ERROR)
}

/// `HttpReceiveHttpRequest(HANDLE, HTTP_REQUEST_ID, ULONG flags, PHTTP_REQUEST,
/// ULONG length, PULONG returned, LPOVERLAPPED)`
///
/// shortcut: an overlapped call without a completion port blocks. Keep it like
/// the others when a program waits for its event.
fn receive_request(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let id = ctx.engine.read_rdx()?;
    let buffer = ctx.engine.read_r9()?;
    let length = arg(ctx.engine, 4)? & 0xffff_ffff;
    let out = arg(ctx.engine, 5)?;
    let overlapped = arg(ctx.engine, 6)?;
    let Some(wake) = ctx.state.httpapi().server.wake_queue(queue) else {
        return ctx.finish(ERROR_INVALID_HANDLE);
    };
    if buffer == 0 || length < REQUEST_SIZE as u64 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let association = completion_port_for(ctx.engine, ctx.state, queue, overlapped);
    let port = association.and_then(|(port, _)| ctx.state.kernel.sync.port(port).cloned());
    // Before the look, so that a request after it is heard of.
    if let Some(port) = &port {
        ctx.state.httpapi().server.tell(queue, port.wake_queue());
    }
    let observed = wake.observe();
    match fill(ctx.engine, ctx.state, queue, id, buffer, length)? {
        Some((bytes, true)) => succeed(ctx, queue, overlapped, bytes, out),
        Some((needed, false)) => {
            if out != 0 {
                write_u32(ctx.engine, out, needed)?;
            }
            ctx.finish(u64::from(ERROR_MORE_DATA))
        }
        None if id != 0 => ctx.finish(ERROR_CONNECTION_INVALID),
        None => match association {
            Some(association) => {
                write_overlapped(ctx.engine, overlapped, STATUS_PENDING, 0);
                ctx.state.httpapi().pending.push(PendingReceive {
                    queue,
                    association,
                    buffer,
                    length,
                    overlapped,
                });
                ctx.finish(ERROR_IO_PENDING)
            }
            None => Err(park_until(ctx.state, &wake, observed, None)),
        },
    }
}

/// Finish the waiting calls of the port `port` that a request came for.
pub(crate) fn service_port(engine: &mut dyn CpuEngine, state: &mut WinApiState, port: u64) {
    if state.httpapi().pending.is_empty() {
        return;
    }
    for call in std::mem::take(&mut state.httpapi().pending) {
        let filled = if call.association.0 == port {
            fill(engine, state, call.queue, 0, call.buffer, call.length)
        } else {
            Ok(None)
        };
        let (status, bytes) = match filled {
            Ok(None) => {
                state.httpapi().pending.push(call);
                continue;
            }
            Ok(Some((bytes, true))) => (0, bytes),
            Ok(Some((needed, false))) => (ERROR_MORE_DATA, needed),
            Err(error) => {
                tracing::warn!(%error, "HttpReceiveHttpRequest buffer");
                (ERROR_OPERATION_ABORTED, 0)
            }
        };
        finish_on_port(
            engine,
            state,
            call.association,
            call.overlapped,
            status,
            bytes,
        );
    }
}

/// Abort the calls that wait on `queue`: the one with `overlapped`, or all.
pub(crate) fn cancel(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    queue: u64,
    overlapped: Option<u64>,
) {
    let cancelled: Vec<PendingReceive> = state
        .httpapi()
        .pending
        .extract_if(.., |call| {
            call.queue == queue && overlapped.is_none_or(|one| one == call.overlapped)
        })
        .collect();
    for call in cancelled {
        finish_on_port(
            engine,
            state,
            call.association,
            call.overlapped,
            ERROR_OPERATION_ABORTED,
            0,
        );
    }
}

/// Write the request `id`, or the next one for 0, into the program's buffer:
/// how much that is and whether it fits. `None` when there is none.
///
/// One that does not fit leaves its id, by which the program asks again.
fn fill(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    queue: u64,
    id: u64,
    buffer: u64,
    length: u64,
) -> Result<Option<(u32, bool)>> {
    let server = &state.httpapi().server;
    let Some((id, block)) = server.look(queue, id, |id, request| (id, layout(id, request, buffer)))
    else {
        return Ok(None);
    };
    let fits = block.len() as u64 <= length;
    let mut ids = vec![0; REQUEST_SIZE];
    if !fits && let (Some(to), Some(from)) = (ids.get_mut(8..24), block.get(8..24)) {
        to.copy_from_slice(from);
    }
    write_bytes(engine, buffer, if fits { &block } else { &ids })?;
    state.httpapi().server.take(id);
    Ok(Some((u32::try_from(block.len()).unwrap_or(u32::MAX), fits)))
}

/// A guest structure and what it points to, in one block.
struct Block {
    bytes: Vec<u8>,
    base: u64,
}

impl Block {
    fn set(&mut self, at: usize, bytes: &[u8]) {
        if let Some(to) = self.bytes.get_mut(at..at + bytes.len()) {
            to.copy_from_slice(bytes);
        }
    }

    /// Append `bytes`, and answer their guest address.
    fn add(&mut self, bytes: &[u8]) -> u64 {
        self.bytes.resize(self.bytes.len().next_multiple_of(8), 0);
        let address = self.base + self.bytes.len() as u64;
        self.bytes.extend_from_slice(bytes);
        address
    }

    /// A `USHORT` at `length_at` and a pointer at `pointer_at` for a string.
    fn text(&mut self, length_at: usize, pointer_at: usize, text: &[u8]) {
        let address = self.add(&[text, b"\0"].concat());
        self.set(length_at, &length_of(text));
        self.set(pointer_at, &address.to_le_bytes());
    }
}

/// The connection limits what a request has to less than 64 KiB.
fn length_of(bytes: &[u8]) -> [u8; 2] {
    u16::try_from(bytes.len()).unwrap_or(u16::MAX).to_le_bytes()
}

/// The `HTTP_REQUEST_V2` of `request`, to be written at `base`.
fn layout(id: u64, request: &Request, base: u64) -> Vec<u8> {
    const MORE_ENTITY_BODY: u32 = 1;
    const COOKED_URL: usize = 64;
    const HEADERS: usize = 120;
    const KNOWN: usize = HEADERS + 32;
    let mut block = Block {
        bytes: vec![0; REQUEST_SIZE],
        base,
    };
    if !request.body.is_empty() {
        block.set(0, &MORE_ENTITY_BODY.to_le_bytes());
    }
    block.set(8, &request.connection.to_le_bytes());
    block.set(16, &id.to_le_bytes());
    block.set(24, &request.context.to_le_bytes());
    block.set(32, &request.version.0.to_le_bytes());
    block.set(34, &request.version.1.to_le_bytes());
    let verb = (3..).zip(VERBS).find(|(_, verb)| *verb == request.method);
    let verb = verb.map_or(VERB_UNKNOWN, |(number, _)| number);
    block.set(36, &verb.to_le_bytes());
    if verb == VERB_UNKNOWN {
        block.text(40, 48, &request.method);
    }
    block.text(42, 56, &request.raw_url);

    // The full URL, and its host, path and query inside.
    let parts = ["http://", &request.host, &request.path, &request.query];
    let wide = parts.map(|part| {
        part.encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<u8>>()
    });
    let full = wide.concat();
    let mut address = block.add(&[full.as_slice(), &[0, 0]].concat());
    block.set(COOKED_URL, &length_of(&full));
    block.set(COOKED_URL + 8, &address.to_le_bytes());
    for (index, part) in wide.iter().enumerate() {
        if index != 0 && !part.is_empty() {
            block.set(COOKED_URL + index * 2, &length_of(part));
            block.set(COOKED_URL + 8 + index * 8, &address.to_le_bytes());
        }
        address += part.len() as u64;
    }

    for (at, address) in [(104, request.remote), (112, request.local)] {
        let address = block.add(&crate::ws2_32::sockaddr_bytes(address));
        block.set(at, &address.to_le_bytes());
    }

    let mut unknown = Vec::new();
    for (name, value) in &request.headers {
        let known = GENERAL_HEADERS
            .iter()
            .chain(&REQUEST_HEADERS)
            .position(|known| known.eq_ignore_ascii_case(name));
        match known {
            Some(index) => block.text(KNOWN + index * 16, KNOWN + 8 + index * 16, value),
            None => unknown.push((name.as_bytes(), value)),
        }
    }
    if !unknown.is_empty() {
        const SIZE: usize = 24;
        let table = block.add(&vec![0; unknown.len() * SIZE]);
        let count = u16::try_from(unknown.len()).unwrap_or(u16::MAX);
        block.set(HEADERS, &count.to_le_bytes());
        block.set(HEADERS + 8, &table.to_le_bytes());
        let mut at = usize::try_from(table - base).unwrap_or(0);
        for (name, value) in unknown {
            block.text(at, at + 8, name);
            block.text(at + 2, at + 16, value);
            at += SIZE;
        }
    }
    block.set(808, &(request.body.len() as u64).to_le_bytes());
    block.set(832, &request.connection.to_le_bytes());
    block.bytes
}

/// `HttpReceiveRequestEntityBody(HANDLE, HTTP_REQUEST_ID, ULONG flags, PVOID,
/// ULONG length, PULONG returned, LPOVERLAPPED)`
fn receive_body(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let id = ctx.engine.read_rdx()?;
    let buffer = ctx.engine.read_r9()?;
    let length = usize::try_from(arg(ctx.engine, 4)? & 0xffff_ffff)?;
    let out = arg(ctx.engine, 5)?;
    let overlapped = arg(ctx.engine, 6)?;
    if id == 0 {
        return ctx.finish(ERROR_CONNECTION_INVALID);
    }
    let part = ctx.state.httpapi().server.look(queue, id, |_, request| {
        let rest = request.body.get(request.read..).unwrap_or_default();
        let part = rest.get(..length.min(rest.len())).map(<[u8]>::to_vec);
        let ended = rest.is_empty();
        let part = part.unwrap_or_default();
        request.read += part.len();
        (!ended).then_some(part)
    });
    match part {
        None => ctx.finish(ERROR_CONNECTION_INVALID),
        Some(None) => {
            if out != 0 {
                write_u32(ctx.engine, out, 0)?;
            }
            ctx.finish(ERROR_HANDLE_EOF)
        }
        Some(Some(part)) => {
            write_bytes(ctx.engine, buffer, &part)?;
            succeed(ctx, queue, overlapped, u32::try_from(part.len())?, out)
        }
    }
}

const SEND_DISCONNECT: u64 = 1;
const SEND_MORE_DATA: u64 = 2;

/// `HttpSendHttpResponse(HANDLE, HTTP_REQUEST_ID, ULONG flags, PHTTP_RESPONSE,
/// PHTTP_CACHE_POLICY, PULONG sent, PVOID, ULONG, LPOVERLAPPED, PHTTP_LOG_DATA)`
fn send_response(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const HEADERS: u64 = 24;
    const KNOWN: u64 = HEADERS + 32;
    let queue = ctx.engine.read_rcx()?;
    let id = ctx.engine.read_rdx()?;
    let flags = ctx.engine.read_r8()?;
    let response = ctx.engine.read_r9()?;
    let out = arg(ctx.engine, 5)?;
    let overlapped = arg(ctx.engine, 8)?;
    if response == 0 {
        return ctx.finish(ERROR_INVALID_PARAMETER);
    }
    let engine = &mut *ctx.engine;
    let status = read_u16(engine, response + 8)?;
    let reason = text_at(engine, response + 10, response + 16)?;
    let mut headers = Vec::new();
    let names = GENERAL_HEADERS.iter().chain(&RESPONSE_HEADERS);
    for (name, at) in names.zip((response + KNOWN..).step_by(16)) {
        let value = text_at(engine, at, at + 8)?;
        if !value.is_empty() {
            headers.push(((*name).to_owned(), value));
        }
    }
    let count = read_u16(engine, response + HEADERS)?;
    let table = read_u64(engine, response + HEADERS + 8)?;
    for index in 0..u64::from(count) {
        let at = table.wrapping_add(index * 24);
        let name = text_at(engine, at, at + 8)?;
        let value = text_at(engine, at + 2, at + 16)?;
        headers.push((String::from_utf8_lossy(&name).into_owned(), value));
    }
    let count = read_u16(engine, response + 536)?;
    let chunks = read_u64(engine, response + 544)?;
    let Some(body) = read_chunks(engine, count, chunks)? else {
        return ctx.finish(ERROR_NOT_SUPPORTED);
    };

    let more = flags & SEND_MORE_DATA != 0;
    let disconnect = flags & SEND_DISCONNECT != 0;
    let length = (!more).then_some(body.len());
    let server = &ctx.state.httpapi().server;
    let head = server.look(queue, id, |_, request| {
        let head = response_head(request, status, &reason, &headers, length, disconnect);
        (head, request.method == b"HEAD")
    });
    let Some(((mut bytes, close), bodiless)) = head.filter(|_| id != 0) else {
        return ctx.finish(ERROR_CONNECTION_INVALID);
    };
    if !bodiless {
        bytes.extend_from_slice(&body);
    }
    send(ctx, queue, id, bytes, !more, close, overlapped, out)
}

/// `HttpSendResponseEntityBody(HANDLE, HTTP_REQUEST_ID, ULONG flags, USHORT
/// count, PHTTP_DATA_CHUNK, PULONG sent, PVOID, ULONG, LPOVERLAPPED,
/// PHTTP_LOG_DATA)`
fn send_body(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let queue = ctx.engine.read_rcx()?;
    let id = ctx.engine.read_rdx()?;
    let flags = ctx.engine.read_r8()?;
    let count = ctx.engine.read_r9()? as u16;
    let chunks = arg(ctx.engine, 4)?;
    let out = arg(ctx.engine, 5)?;
    let overlapped = arg(ctx.engine, 8)?;
    let Some(body) = read_chunks(ctx.engine, count, chunks)? else {
        return ctx.finish(ERROR_NOT_SUPPORTED);
    };
    let last = flags & SEND_MORE_DATA == 0;
    let close = flags & SEND_DISCONNECT != 0;
    send(ctx, queue, id, body, last, close, overlapped, out)
}

#[expect(clippy::too_many_arguments, reason = "the ends of two API calls")]
fn send(
    ctx: &mut HandlerContext<'_>,
    queue: u64,
    id: u64,
    bytes: Vec<u8>,
    last: bool,
    close: bool,
    overlapped: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    let sent = u32::try_from(bytes.len())?;
    let server = &ctx.state.httpapi().server;
    if !server.send(queue, id, bytes, last, close) {
        return ctx.finish(ERROR_CONNECTION_INVALID);
    }
    succeed(ctx, queue, overlapped, sent, out)
}

/// The string whose `USHORT` length is at `length_at`, its pointer at
/// `pointer_at`.
fn text_at(engine: &mut dyn CpuEngine, length_at: u64, pointer_at: u64) -> Result<Vec<u8>> {
    let mut text = vec![0; usize::from(read_u16(engine, length_at)?)];
    let pointer = read_u64(engine, pointer_at)?;
    if pointer == 0 || text.is_empty() {
        return Ok(Vec::new());
    }
    read_bytes(engine, pointer, &mut text)?;
    Ok(text)
}

/// The bytes of `count` `HTTP_DATA_CHUNK`s. `None` for too many, or for one that
/// is not in memory.
///
/// shortcut: a chunk of an open file is refused. Read it here when a program
/// sends one.
fn read_chunks(engine: &mut dyn CpuEngine, count: u16, chunks: u64) -> Result<Option<Vec<u8>>> {
    const FROM_MEMORY: u32 = 0;
    let mut all = Vec::new();
    for index in 0..u64::from(count) {
        let chunk = chunks.wrapping_add(index * 32);
        if read_u32(engine, chunk)? != FROM_MEMORY {
            return Ok(None);
        }
        let from = read_u64(engine, chunk + 8)?;
        let length = u64::from(read_u32(engine, chunk + 16)?);
        if length == 0 {
            continue;
        }
        let start = all.len();
        if start as u64 + length > MAX_SEND {
            return Ok(None);
        }
        all.resize(start + usize::try_from(length)?, 0);
        read_bytes(engine, from, all.get_mut(start..).unwrap_or_default())?;
    }
    Ok(Some(all))
}

#[cfg(test)]
mod tests;
