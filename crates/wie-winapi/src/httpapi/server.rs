//! The web server behind `httpapi.dll`: what `http.sys` does on Windows.
//!
//! One thread accepts on each address and one serves each connection. A request
//! is read whole, matched to the request queue whose URL fits it best, and kept
//! until the program takes it. Its connection then writes what the program sends.
//!
//! shortcut: a request body and an unsent response are kept in memory. Stream
//! them when a program moves files that do not fit there.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use foldhash::HashMap;

use crate::pthread::WakeQueue;

/// The most bytes a request line and its headers have together.
const MAX_HEAD: u64 = 64 * 1024;
/// The longest request target, as on Windows. Its lengths are 16 bits there.
const MAX_TARGET: usize = 16 * 1024;
/// The largest request body, which is held in memory.
const MAX_BODY: u64 = 256 * 1024 * 1024;

/// `http://host:port/path/`, as a program registers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Prefix {
    /// Lower case; `+` and `*` stand for every host.
    host: String,
    port: u16,
    /// Lower case, with a `/` at both ends.
    path: String,
}

impl Prefix {
    /// `None` for anything but a plain HTTP URL with a port.
    pub(super) fn parse(url: &str) -> Option<Self> {
        let url = url.to_ascii_lowercase();
        let (authority, path) = url.strip_prefix("http://")?.split_once('/')?;
        let (host, port) = authority.rsplit_once(':')?;
        if host.is_empty() || path.contains(['?', '#']) {
            return None;
        }
        let path = match path.trim_end_matches('/') {
            "" => "/".to_owned(),
            path => format!("/{path}/"),
        };
        Some(Self {
            host: host.to_owned(),
            port: port.parse().ok().filter(|port| *port != 0)?,
            path,
        })
    }

    /// Where to listen for it. A name of this computer alone is not offered to
    /// the network.
    fn addresses(&self) -> [SocketAddr; 2] {
        let host = self.host.trim_matches(['[', ']']);
        let local = host == "localhost"
            || host
                .parse::<IpAddr>()
                .is_ok_and(|address| address.is_loopback());
        let (v4, v6) = if local {
            (Ipv4Addr::LOCALHOST, Ipv6Addr::LOCALHOST)
        } else {
            (Ipv4Addr::UNSPECIFIED, Ipv6Addr::UNSPECIFIED)
        };
        [(v4, self.port).into(), (v6, self.port).into()]
    }

    /// How well it fits a request, `None` for not at all: a `+` before a name
    /// before a `*`, then the longest path.
    fn fit(&self, host: &str, port: u16, path: &str) -> Option<(u8, usize)> {
        let rank = match self.host.as_str() {
            "+" => 2,
            "*" => 0,
            own if own == host => 1,
            _ => return None,
        };
        let folder = self.path.trim_end_matches('/');
        let below = path == folder || path.starts_with(&self.path);
        (self.port == port && below).then_some((rank, self.path.len()))
    }
}

/// A request as the program gets it.
#[derive(Debug)]
pub(super) struct Request {
    pub(super) connection: u64,
    pub(super) context: u64,
    pub(super) method: Vec<u8>,
    pub(super) version: (u16, u16),
    /// The target as it was sent.
    pub(super) raw_url: Vec<u8>,
    /// `host:port`.
    pub(super) host: String,
    /// The path without escapes and dot segments.
    pub(super) path: String,
    /// With its `?`, or empty.
    pub(super) query: String,
    pub(super) headers: Vec<(String, Vec<u8>)>,
    pub(super) body: Vec<u8>,
    /// How much of `body` the program read.
    pub(super) read: usize,
    pub(super) local: SocketAddr,
    pub(super) remote: SocketAddr,
    queue: u64,
    keep_alive: bool,
    /// The response's bytes; an empty part ends it.
    reply: Sender<Vec<u8>>,
    /// Closes the connection after the response.
    closes: Arc<Mutex<bool>>,
}

fn header<'a>(headers: &'a [(String, Vec<u8>)], name: &str) -> Option<&'a [u8]> {
    let found = headers
        .iter()
        .find(|(known, _)| known.eq_ignore_ascii_case(name));
    found.map(|(_, value)| value.as_slice())
}

/// Whether the header `name` lists `word`.
fn lists(headers: &[(String, Vec<u8>)], name: &str, word: &str) -> bool {
    header(headers, name).is_some_and(|value| {
        String::from_utf8_lossy(value)
            .split(',')
            .any(|item| item.trim().eq_ignore_ascii_case(word))
    })
}

struct Route {
    prefix: Prefix,
    group: u64,
    context: u64,
}

struct Queue {
    waiting: VecDeque<u64>,
    /// Who looks when a request arrives.
    wakes: Vec<Arc<WakeQueue>>,
}

#[derive(Default)]
struct Inner {
    routes: Vec<Route>,
    /// The request queue of each URL group.
    bindings: HashMap<u64, u64>,
    queues: HashMap<u64, Queue>,
    requests: HashMap<u64, Request>,
    listening: Vec<SocketAddr>,
    connections: HashMap<u64, TcpStream>,
    last_id: u64,
    ended: bool,
}

impl Inner {
    fn next_id(&mut self) -> u64 {
        self.last_id += 1;
        self.last_id
    }

    /// The queue and URL context for a request, or the status that refuses it.
    fn route(&self, host: &str, port: u16, path: &str) -> Result<(u64, u64), &'static str> {
        let path = path.to_ascii_lowercase();
        let fits = |route: &&Route| route.prefix.fit(host, port, &path);
        let best = self
            .routes
            .iter()
            .filter(|route| fits(route).is_some())
            .max_by_key(fits);
        let route = best.ok_or("404 Not Found")?;
        let queue = self.bindings.get(&route.group);
        let queue = queue.filter(|queue| self.queues.contains_key(queue));
        Ok((*queue.ok_or("503 Service Unavailable")?, route.context))
    }
}

/// Why a URL cannot be added.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Refused {
    Taken,
    /// Another program listens there.
    InUse,
}

/// The server of one guest process. Dropping it closes everything.
#[derive(Default)]
pub(super) struct Server(Arc<Mutex<Inner>>);

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server").finish_non_exhaustive()
    }
}

fn lock(inner: &Mutex<Inner>) -> MutexGuard<'_, Inner> {
    inner.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Drop for Server {
    fn drop(&mut self) {
        let mut inner = lock(&self.0);
        inner.ended = true;
        for connection in inner.connections.values() {
            let _gone = connection.shutdown(Shutdown::Both);
        }
        inner.requests.clear();
        let listening = std::mem::take(&mut inner.listening);
        drop(inner);
        wake_accepts(listening);
    }
}

/// Have the threads that accept on `addresses` see that they are to end.
fn wake_accepts(addresses: Vec<SocketAddr>) {
    for mut address in addresses {
        if address.ip().is_unspecified() {
            address.set_ip(match address {
                SocketAddr::V4(_) => Ipv4Addr::LOCALHOST.into(),
                SocketAddr::V6(_) => Ipv6Addr::LOCALHOST.into(),
            });
        }
        drop(TcpStream::connect(address));
    }
}

impl Server {
    pub(super) fn add_queue(&self, queue: u64) {
        let empty = Queue {
            waiting: VecDeque::new(),
            wakes: vec![WakeQueue::new()],
        };
        drop(lock(&self.0).queues.insert(queue, empty));
    }

    /// Drop the queue with its requests, whose connections close.
    pub(super) fn remove_queue(&self, queue: u64) {
        let mut inner = lock(&self.0);
        if let Some(queue) = inner.queues.remove(&queue) {
            queue.wakes.iter().for_each(|wake| wake.wake());
        }
        inner.requests.retain(|_, request| request.queue != queue);
        inner.bindings.retain(|_, bound| *bound != queue);
    }

    /// The queue's own wake queue, which hears of every request.
    pub(super) fn wake_queue(&self, queue: u64) -> Option<Arc<WakeQueue>> {
        lock(&self.0).queues.get(&queue)?.wakes.first().cloned()
    }

    /// Have `wake` hear of the requests for `queue` too.
    pub(super) fn tell(&self, queue: u64, wake: &Arc<WakeQueue>) {
        if let Some(queue) = lock(&self.0).queues.get_mut(&queue)
            && !queue.wakes.iter().any(|known| Arc::ptr_eq(known, wake))
        {
            queue.wakes.push(Arc::clone(wake));
        }
    }

    /// Send the requests for the URLs of `group` to `queue`.
    pub(super) fn bind(&self, group: u64, queue: Option<u64>) {
        let mut inner = lock(&self.0);
        let _before = match queue {
            Some(queue) => inner.bindings.insert(group, queue),
            None => inner.bindings.remove(&group),
        };
    }

    pub(super) fn add_url(&self, group: u64, prefix: Prefix, context: u64) -> Result<(), Refused> {
        let mut inner = lock(&self.0);
        if inner.routes.iter().any(|route| route.prefix == prefix) {
            return Err(Refused::Taken);
        }
        // One address family is enough.
        let mut heard = false;
        for address in prefix.addresses() {
            if inner.listening.contains(&address) {
                heard = true;
                continue;
            }
            let started = TcpListener::bind(address).and_then(|listener| {
                let server = Arc::clone(&self.0);
                std::thread::Builder::new()
                    .name("wie-http".to_owned())
                    .spawn(move || accept(&server, &listener, address))
            });
            match started {
                Ok(_detached) => {
                    inner.listening.push(address);
                    heard = true;
                }
                Err(error) => tracing::debug!(%address, %error, "httpapi: cannot listen"),
            }
        }
        if !heard {
            return Err(Refused::InUse);
        }
        inner.routes.push(Route {
            prefix,
            group,
            context,
        });
        Ok(())
    }

    /// Take back the URL of `group`, or all of its URLs. Whether there was one.
    pub(super) fn remove_urls(&self, group: u64, one: Option<&Prefix>) -> bool {
        let mut inner = lock(&self.0);
        let before = inner.routes.len();
        inner
            .routes
            .retain(|it| it.group != group || one.is_some_and(|one| *one != it.prefix));
        let found = inner.routes.len() != before;
        let used: Vec<_> = inner
            .routes
            .iter()
            .flat_map(|route| route.prefix.addresses())
            .collect();
        let unused = inner
            .listening
            .extract_if(.., |address| !used.contains(address))
            .collect();
        drop(inner);
        wake_accepts(unused);
        found
    }

    /// Look at the request `id`, or at the next one of `queue` for 0. It stays
    /// next until [`Self::take`].
    pub(super) fn look<T>(
        &self,
        queue: u64,
        id: u64,
        look: impl FnOnce(u64, &mut Request) -> T,
    ) -> Option<T> {
        let mut inner = lock(&self.0);
        let id = match id {
            0 => *inner.queues.get(&queue)?.waiting.front()?,
            id => id,
        };
        let request = inner.requests.get_mut(&id)?;
        (request.queue == queue).then(|| look(id, request))
    }

    /// The program has seen the request `id`: nobody else gets it.
    pub(super) fn take(&self, id: u64) {
        let mut inner = lock(&self.0);
        let Some(queue) = inner.requests.get(&id).map(|request| request.queue) else {
            return;
        };
        if let Some(queue) = inner.queues.get_mut(&queue) {
            queue.waiting.retain(|waiting| *waiting != id);
        }
    }

    /// Send `bytes` as part of the response to `id`, its end with `last`.
    /// `false` when there is no such request, or its connection is gone.
    pub(super) fn send(
        &self,
        queue: u64,
        id: u64,
        bytes: Vec<u8>,
        last: bool,
        close: bool,
    ) -> bool {
        let mut inner = lock(&self.0);
        let Some(request) = inner.requests.get(&id).filter(|it| it.queue == queue) else {
            return false;
        };
        if close {
            *request
                .closes
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = true;
        }
        let mut sent = bytes.is_empty() || request.reply.send(bytes).is_ok();
        if last {
            sent &= request.reply.send(Vec::new()).is_ok();
            drop(inner.requests.remove(&id));
        }
        sent
    }

    /// Give up on the request `id`; its connection closes.
    pub(super) fn cancel(&self, queue: u64, id: u64) -> bool {
        let mut inner = lock(&self.0);
        let known = inner
            .requests
            .get(&id)
            .is_some_and(|request| request.queue == queue);
        if known {
            if let Some(queue) = inner.queues.get_mut(&queue) {
                queue.waiting.retain(|waiting| *waiting != id);
            }
            drop(inner.requests.remove(&id));
        }
        known
    }
}

fn accept(server: &Arc<Mutex<Inner>>, listener: &TcpListener, address: SocketAddr) {
    while let Ok((stream, remote)) = listener.accept() {
        let mut inner = lock(server);
        if inner.ended || !inner.listening.contains(&address) {
            return;
        }
        let id = inner.next_id();
        let (Ok(second), Ok(local)) = (stream.try_clone(), stream.local_addr()) else {
            continue;
        };
        inner.connections.insert(id, second);
        drop(inner);
        let own = Arc::clone(server);
        let started = std::thread::Builder::new()
            .name("wie-http-connection".to_owned())
            .spawn(move || {
                let ended = serve(&own, id, &stream, local, remote);
                if let Err(error) = ended {
                    tracing::debug!(%error, "httpapi: connection ended");
                }
                let _gone = stream.shutdown(Shutdown::Both);
                drop(lock(&own).connections.remove(&id));
            });
        if started.is_err() {
            drop(lock(server).connections.remove(&id));
        }
    }
}

/// Answer the requests of one connection in turn.
fn serve(
    server: &Mutex<Inner>,
    connection: u64,
    stream: &TcpStream,
    local: SocketAddr,
    remote: SocketAddr,
) -> std::io::Result<()> {
    let _slow = stream.set_nodelay(true);
    let mut reader = BufReader::new(stream);
    let mut writer = stream;
    loop {
        let read = match read_request(&mut reader, &mut writer, local.port())? {
            Ok(Some(read)) => read,
            Ok(None) => return Ok(()),
            Err(status) => return refuse(writer, status, true),
        };
        let keep_alive = read.keep_alive();
        let host = host_name(&read.host).to_ascii_lowercase();
        let (reply, response) = channel();
        let closes = Arc::new(Mutex::new(false));
        let mut inner = lock(server);
        let (queue, context) = match inner.route(&host, local.port(), &read.path) {
            Ok(found) => found,
            Err(status) => {
                drop(inner);
                refuse(writer, status, !keep_alive)?;
                if keep_alive {
                    continue;
                }
                return Ok(());
            }
        };
        let id = inner.next_id();
        let request = Request {
            connection,
            context,
            method: read.method,
            version: read.version,
            raw_url: read.raw_url,
            host: read.host,
            path: read.path,
            query: read.query,
            headers: read.headers,
            body: read.body,
            read: 0,
            local,
            remote,
            queue,
            keep_alive,
            reply,
            closes: Arc::clone(&closes),
        };
        inner.requests.insert(id, request);
        if let Some(queue) = inner.queues.get_mut(&queue) {
            queue.waiting.push_back(id);
            queue.wakes.iter().for_each(|wake| wake.wake());
        }
        drop(inner);
        if !write_response(writer, &response)? {
            return Ok(());
        }
        if *closes.lock().unwrap_or_else(PoisonError::into_inner) {
            return Ok(());
        }
    }
}

/// Write the parts of a response as they come. `false` when the program gave up
/// on it.
fn write_response(mut writer: &TcpStream, response: &Receiver<Vec<u8>>) -> std::io::Result<bool> {
    while let Ok(part) = response.recv() {
        if part.is_empty() {
            return Ok(true);
        }
        writer.write_all(&part)?;
    }
    Ok(false)
}

fn refuse(mut writer: &TcpStream, status: &str, close: bool) -> std::io::Result<()> {
    let connection = if close { "Connection: close\r\n" } else { "" };
    let date = date();
    let head =
        format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n{connection}Date: {date}\r\n\r\n");
    writer.write_all(head.as_bytes())
}

/// What a connection reads before it is matched to a queue.
#[derive(Debug)]
struct Incoming {
    method: Vec<u8>,
    version: (u16, u16),
    raw_url: Vec<u8>,
    host: String,
    path: String,
    query: String,
    headers: Vec<(String, Vec<u8>)>,
    body: Vec<u8>,
}

impl Incoming {
    fn keep_alive(&self) -> bool {
        if self.version >= (1, 1) {
            !lists(&self.headers, "Connection", "close")
        } else {
            lists(&self.headers, "Connection", "keep-alive")
        }
    }
}

const BAD: &str = "400 Bad Request";

/// Read one request. `None` at the end of the connection; the inner error is the
/// status that refuses it, after which the connection cannot go on.
fn read_request(
    reader: &mut impl BufRead,
    writer: &mut impl Write,
    port: u16,
) -> std::io::Result<Result<Option<Incoming>, &'static str>> {
    let mut head = reader.take(MAX_HEAD);
    let mut line = Vec::new();
    // Empty lines before a request are allowed.
    while line.is_empty() {
        if head.read_until(b'\n', &mut line)? == 0 {
            return Ok(Ok(None));
        }
        trim_line(&mut line);
    }
    let mut parts = line.split(|byte| *byte == b' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Ok(Err(BAD));
    };
    let version = match version {
        b"HTTP/1.1" => (1, 1),
        b"HTTP/1.0" => (1, 0),
        _ => return Ok(Err("505 HTTP Version Not Supported")),
    };
    if method.is_empty() || !method.iter().copied().all(is_token) {
        return Ok(Err(BAD));
    }
    if target.len() > MAX_TARGET {
        return Ok(Err("414 URI Too Long"));
    }
    let mut headers: Vec<(String, Vec<u8>)> = Vec::new();
    loop {
        let mut field = Vec::new();
        if head.read_until(b'\n', &mut field)? == 0 {
            return Ok(Err(if head.limit() == 0 {
                "431 Request Header Fields Too Large"
            } else {
                BAD
            }));
        }
        trim_line(&mut field);
        if field.is_empty() {
            break;
        }
        let Some(colon) = field.iter().position(|byte| *byte == b':') else {
            return Ok(Err(BAD));
        };
        let (name, value) = field.split_at(colon);
        if name.is_empty() || !name.iter().copied().all(is_token) {
            return Ok(Err(BAD));
        }
        let name = String::from_utf8_lossy(name).into_owned();
        let value = value.get(1..).unwrap_or_default().trim_ascii().to_vec();
        let known = headers
            .iter_mut()
            .find(|(known, _)| known.eq_ignore_ascii_case(&name));
        match known {
            // Two of these would leave open where the request ends or goes.
            Some(_) if is_single(&name) => return Ok(Err(BAD)),
            Some((_, all)) => {
                let between: &[u8] = if name.eq_ignore_ascii_case("cookie") {
                    b"; "
                } else {
                    b", "
                };
                all.extend_from_slice(between);
                all.extend_from_slice(&value);
            }
            None => headers.push((name, value)),
        }
    }

    let target = String::from_utf8_lossy(target).into_owned();
    let asked = header(&headers, "Host").map(|host| String::from_utf8_lossy(host).into_owned());
    // A target can name the host itself.
    let (host, target_path) = match target.strip_prefix("http://") {
        Some(rest) => {
            let at = rest.find('/').unwrap_or(rest.len());
            let (host, path) = rest.split_at(at);
            (Some(host.to_owned()), path.to_owned())
        }
        None => (asked, target.clone()),
    };
    let host = match host {
        Some(host) if host_name(&host).is_empty() => return Ok(Err(BAD)),
        Some(host) => host,
        None if version == (1, 0) => format!("localhost:{port}"),
        None => return Ok(Err(BAD)),
    };
    let host = if host_name(&host).len() == host.len() {
        format!("{host}:{port}")
    } else {
        host
    };
    let (path, query) = match target_path.find('?') {
        Some(at) => target_path.split_at(at),
        None => (target_path.as_str(), ""),
    };
    let Some(path) = plain_path(path) else {
        return Ok(Err(BAD));
    };

    let chunked = match header(&headers, "Transfer-Encoding") {
        None => false,
        // Both lengths are how requests are smuggled past a proxy.
        Some(coding)
            if coding.eq_ignore_ascii_case(b"chunked")
                && header(&headers, "Content-Length").is_none() =>
        {
            true
        }
        Some(_) => return Ok(Err(BAD)),
    };
    let length = match header(&headers, "Content-Length") {
        None => 0,
        Some(value) => {
            let digits = !value.is_empty() && value.iter().all(u8::is_ascii_digit);
            match std::str::from_utf8(value).ok().filter(|_| digits) {
                Some(value) => value.parse().unwrap_or(u64::MAX),
                None => return Ok(Err(BAD)),
            }
        }
    };
    if length > MAX_BODY {
        return Ok(Err("413 Content Too Large"));
    }
    if (chunked || length != 0) && lists(&headers, "Expect", "100-continue") {
        writer.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
    }
    let body = if chunked {
        match read_chunks(reader)? {
            Ok(body) => body,
            Err(status) => return Ok(Err(status)),
        }
    } else {
        let mut body = Vec::new();
        let _read = reader.take(length).read_to_end(&mut body)?;
        if body.len() as u64 != length {
            return Ok(Ok(None));
        }
        body
    };
    Ok(Ok(Some(Incoming {
        method: method.to_vec(),
        version,
        raw_url: target.clone().into_bytes(),
        host,
        path,
        query: query.to_owned(),
        headers,
        body,
    })))
}

fn read_chunks(reader: &mut impl BufRead) -> std::io::Result<Result<Vec<u8>, &'static str>> {
    let mut body = Vec::new();
    loop {
        let mut line = Vec::new();
        let _read = reader.take(1024).read_until(b'\n', &mut line)?;
        if line.pop() != Some(b'\n') {
            return Ok(Err(BAD));
        }
        let text = String::from_utf8_lossy(&line);
        let digits = text.split(';').next().unwrap_or_default().trim();
        let plain = !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_hexdigit());
        let Some(size) = u64::from_str_radix(digits, 16).ok().filter(|_| plain) else {
            return Ok(Err(BAD));
        };
        if size == 0 {
            break;
        }
        if size > MAX_BODY - body.len() as u64 {
            return Ok(Err("413 Content Too Large"));
        }
        let before = body.len() as u64;
        let _read = reader.take(size).read_to_end(&mut body)?;
        let mut end = [0; 2];
        reader.read_exact(&mut end)?;
        if body.len() as u64 != before + size || end != *b"\r\n" {
            return Ok(Err(BAD));
        }
    }
    // The trailers, which no program here asks for.
    let mut rest = reader.take(MAX_HEAD);
    loop {
        let mut line = Vec::new();
        if rest.read_until(b'\n', &mut line)? == 0 {
            return Ok(Err(BAD));
        }
        trim_line(&mut line);
        if line.is_empty() {
            return Ok(Ok(body));
        }
    }
}

fn trim_line(line: &mut Vec<u8>) {
    if line.last() == Some(&b'\n') {
        line.pop();
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
}

fn is_token(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

fn is_single(name: &str) -> bool {
    ["host", "content-length", "transfer-encoding"]
        .iter()
        .any(|single| name.eq_ignore_ascii_case(single))
}

/// `host:port` without the port.
fn host_name(host: &str) -> &str {
    match host.rsplit_once(':') {
        Some((name, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => name,
        _ => host,
    }
}

/// A path without escapes and dot segments, so no request reaches past the
/// folder a program registered. `None` if it cannot be one.
fn plain_path(path: &str) -> Option<String> {
    let mut bytes = Vec::new();
    let mut rest = path.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        if byte != b'%' {
            bytes.push(byte);
            rest = tail;
            continue;
        }
        let digits = std::str::from_utf8(tail.get(..2)?).ok()?;
        if !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        bytes.push(u8::from_str_radix(digits, 16).ok()?);
        rest = tail.get(2..)?;
    }
    let text = String::from_utf8(bytes).ok()?.replace('\\', "/");
    let inner = text.strip_prefix('/')?;
    if text.contains('\0') {
        return None;
    }
    let mut segments: Vec<&str> = Vec::new();
    for segment in inner.split('/') {
        match segment {
            "." => {}
            ".." => {
                segments.pop();
            }
            segment => segments.push(segment),
        }
    }
    // A last segment that was removed leaves its folder.
    if matches!(inner.rsplit('/').next(), Some("." | "..")) {
        segments.push("");
    }
    Some(format!("/{}", segments.join("/")))
}

/// The head of a response. `body` is its length when that is known already; the
/// second part of the answer is whether the connection closes afterwards.
pub(super) fn response_head(
    request: &Request,
    status: u16,
    reason: &[u8],
    headers: &[(String, Vec<u8>)],
    body: Option<usize>,
    close: bool,
) -> (Vec<u8>, bool) {
    let has = |name| header(headers, name).is_some();
    let sized = has("Content-Length") || has("Transfer-Encoding");
    let bodiless = matches!(status, 100..=199 | 204 | 304);
    let mut head = format!("HTTP/1.1 {status} ").into_bytes();
    head.extend_from_slice(reason);
    head.extend_from_slice(b"\r\n");
    for (name, value) in headers {
        head.extend_from_slice(name.as_bytes());
        head.extend_from_slice(b": ");
        // A line break in a value would start another header.
        head.extend(value.iter().filter(|byte| !matches!(byte, b'\r' | b'\n')));
        head.extend_from_slice(b"\r\n");
    }
    let mut add = |name: &str, value: &str| {
        head.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    };
    if let (Some(length), false, false) = (body, sized, bodiless) {
        add("Content-Length", &length.to_string());
    }
    let closes = close
        || !request.keep_alive
        || lists(headers, "Connection", "close")
        // Only its end says how long such a body is.
        || (body.is_none() && !sized && !bodiless);
    if closes && !has("Connection") {
        add("Connection", "close");
    }
    if !has("Server") {
        add("Server", "Microsoft-HTTPAPI/2.0");
    }
    if !has("Date") {
        add("Date", &date());
    }
    head.extend_from_slice(b"\r\n");
    (head, closes)
}

fn date() -> String {
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let now = crate::kernel32::system_time_filetime();
    let now = crate::kernel32::misc::filetime_to_system_time(now).unwrap_or_default();
    let [year, month, week_day, day, hour, minute, second, _] = now;
    let week_day = DAYS.get(usize::from(week_day)).unwrap_or(&"Sun");
    let month = MONTHS.get(usize::from(month).saturating_sub(1));
    let month = month.unwrap_or(&"Jan");
    format!("{week_day}, {day:02} {month} {year} {hour:02}:{minute:02}:{second:02} GMT")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Result<Option<Incoming>, &'static str> {
        read_request(&mut text.as_bytes(), &mut Vec::new(), 80).expect("no socket is involved")
    }

    #[test]
    fn a_request_is_read_with_its_body_and_plain_path() {
        let request = read(
            "POST /a/%62/../c%20d?x=%20 HTTP/1.1\r\nHost: localhost:80\r\nContent-Length: 5\r\nA: 1\r\na: 2\r\n\r\nhello",
        )
        .expect("a good request")
        .expect("one request");
        assert_eq!(request.path, "/a/c d");
        assert_eq!(request.query, "?x=%20");
        assert_eq!(request.body, b"hello");
        assert_eq!(header(&request.headers, "A"), Some(&b"1, 2"[..]));
        assert!(request.keep_alive());

        let request = read("PUT / HTTP/1.1\r\nHost: h\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n2;x\r\nde\r\n0\r\n\r\n")
            .expect("a good request")
            .expect("one request");
        assert_eq!(request.body, b"abcde");
        assert_eq!(request.host, "h:80");
        assert!(!request.keep_alive());
        assert!(read("").expect("the end").is_none());
    }

    #[test]
    fn an_unclear_request_is_refused() {
        for text in [
            "GET / HTTP/1.1\r\n\r\n",
            "GET /%zz HTTP/1.1\r\nHost: h\r\n\r\n",
            "GET / HTTP/1.1\r\nHost: h\r\nHost: i\r\n\r\n",
            "GET / HTTP/1.1\r\nHost: h\r\nA : b\r\n\r\n",
            "POST / HTTP/1.1\r\nHost: h\r\nContent-Length: +1\r\n\r\na",
            "POST / HTTP/1.1\r\nHost: h\r\nContent-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
            "POST / HTTP/1.1\r\nHost: h\r\nTransfer-Encoding: chunked\r\n\r\n+1\r\na\r\n0\r\n\r\n",
        ] {
            assert_eq!(read(text).err(), Some(BAD), "{text:?}");
        }
        let long = format!("GET / HTTP/1.1\r\nHost: h\r\nA: {}", "a".repeat(70_000));
        assert_eq!(
            read(&long).err(),
            Some("431 Request Header Fields Too Large")
        );
    }

    #[test]
    fn the_best_url_gets_the_request() {
        let prefix = |url| Prefix::parse(url).expect("a URL");
        let mut inner = Inner::default();
        let urls = [
            "http://localhost:80/",
            "http://localhost:80/Encode/",
            "http://*:80/",
        ];
        for (group, url) in (1..).zip(urls) {
            inner.routes.push(Route {
                prefix: prefix(url),
                group,
                context: group,
            });
            inner.bindings.insert(group, 9);
        }
        assert_eq!(
            inner.route("localhost", 80, "/x"),
            Err("503 Service Unavailable")
        );
        let empty = Queue {
            waiting: VecDeque::new(),
            wakes: Vec::new(),
        };
        inner.queues.insert(9, empty);
        assert_eq!(inner.route("localhost", 80, "/encode"), Ok((9, 2)));
        assert_eq!(inner.route("localhost", 80, "/encoder"), Ok((9, 1)));
        assert_eq!(inner.route("other", 80, "/encode/x"), Ok((9, 3)));
        assert_eq!(inner.route("other", 81, "/"), Err("404 Not Found"));
        assert_eq!(Prefix::parse("https://localhost:80/"), None);
        assert_eq!(Prefix::parse("http://localhost/"), None);
    }

    #[test]
    fn a_name_of_this_computer_is_not_offered_to_the_network() {
        for (url, local) in [
            ("http://localhost:80/", true),
            ("http://127.0.0.1:80/", true),
            ("http://+:80/", false),
        ] {
            let addresses = Prefix::parse(url).expect("a URL").addresses();
            assert!(
                addresses
                    .iter()
                    .all(|address| address.ip().is_loopback() == local),
                "{url}"
            );
        }
    }
}
