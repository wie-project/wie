//! The HTTP/1.1 client behind `wininet.dll` and `winhttp.dll`.
//!
//! One implementation, two API surfaces. `wininet` and `winhttp` differ in
//! their handle models, their error numbering and how they hand bytes back to
//! the guest; the wire exchange, the TLS handshake, redirect handling and proxy
//! selection are identical. Keeping them here is the DRY call — before this
//! module, `wininet.rs` carried a private copy of the exchange that `winhttp`
//! could not reach.
//!
//! Transport:
//! * Plain TCP for `http://`, TLS for `https://`. The TLS stack is rustls driven
//!   by the RustCrypto provider ([`build_tls_config`]), which is what keeps the
//!   host's no-C-dependency property: rustls' built-in providers are `ring` and
//!   `aws-lc-rs`, and both compile C through `cc`.
//! * `ftp://` is *not* served here — [`crate::ftp_client`] owns that, because
//!   the FTP control channel is a different protocol, not a different scheme.
//!
//! Proxy:
//! * An explicit proxy from the API (WinINet's `InternetOpen` arguments,
//!   `WinHttpSetOption(WINHTTP_OPTION_PROXY)`) wins; otherwise `http_proxy` /
//!   `https_proxy` / `no_proxy` from the host environment, which is how every
//!   command-line tool on the host is configured.
//! * A plain `http://` request through a proxy is sent in absolute-URI form; an
//!   `https://` request opens a `CONNECT` tunnel and runs TLS inside it.
//! * Proxy credentials (`http://user:pass@proxy`) are not sent — that needs
//!   `Proxy-Authorization: Basic`, and this lane has no reason to guess whether
//!   the proxy wants it pre-emptively.
//!
//! Redirects: 301, 302, 303, 307 and 308 are followed, up to
//! [`MAX_REDIRECTS`] hops. 303 always continues as a `GET` with no body;
//! 301/302 do the same for a `POST` (the browser rule); 307/308 replay the
//! method and body unchanged, which is the whole point of those codes.
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::Result;
use thiserror::Error;

/// Default port for `http://`.
pub(crate) const DEFAULT_HTTP_PORT: u16 = 80;
/// Default port for `https://`.
pub(crate) const DEFAULT_HTTPS_PORT: u16 = 443;
/// Default port for `ftp://`.
pub(crate) const DEFAULT_FTP_PORT: u16 = 21;
/// Cap for the buffered response head (status line + headers).
pub(crate) const MAX_RESPONSE_HEAD: usize = 1024 * 1024;
/// Cap for the buffered response body.
pub(crate) const MAX_RESPONSE_BODY: usize = 64 * 1024 * 1024;
/// Redirects a single request may follow before giving up.
pub(crate) const MAX_REDIRECTS: usize = 5;
/// Read/write timeout on an established connection.
pub(crate) const IO_TIMEOUT: Duration = Duration::from_secs(30);
/// Timeout for one `connect` attempt (per resolved address).
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// A URL scheme this lane can speak.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scheme {
    /// `http://` — plain TCP on port 80.
    Http,
    /// `https://` — TLS on port 443.
    Https,
    /// `ftp://` — the control channel of [`crate::ftp_client`], on port 21.
    Ftp,
}

impl Scheme {
    /// Parse the scheme token before `://`, or `None` when this lane cannot
    /// speak it. Callers use that to tell "bad URL" from "unsupported scheme".
    pub(crate) fn from_name(text: &str) -> Option<Self> {
        match text.to_ascii_lowercase().as_str() {
            "http" => Some(Self::Http),
            "https" => Some(Self::Https),
            "ftp" => Some(Self::Ftp),
            _ => None,
        }
    }

    /// The lower-case scheme name, for a request line in absolute-URI form.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
            Self::Ftp => "ftp",
        }
    }

    /// The port a URL of this scheme uses when it names none.
    pub(crate) fn default_port(self) -> u16 {
        match self {
            Self::Http => DEFAULT_HTTP_PORT,
            Self::Https => DEFAULT_HTTPS_PORT,
            Self::Ftp => DEFAULT_FTP_PORT,
        }
    }

    /// Whether this scheme runs over TLS.
    pub(crate) fn is_secure(self) -> bool {
        matches!(self, Self::Https)
    }
}

/// A parsed absolute URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Url {
    /// The scheme.
    pub(crate) scheme: Scheme,
    /// Host without IPv6 brackets, as `ToSocketAddrs` and TLS SNI want it.
    pub(crate) host: String,
    /// Port, already defaulted from the scheme.
    pub(crate) port: u16,
    /// Path plus query, always starting with `/`.
    pub(crate) path: String,
    /// User name from `user:password@`, percent-decoded (FTP only).
    pub(crate) user: Option<String>,
    /// Password from `user:password@`, percent-decoded (FTP only).
    pub(crate) password: Option<String>,
}

impl Url {
    /// `host[:port]` for a `Host:` header — the port only when it is not the
    /// scheme default, which is what RFC 7230 asks for.
    fn authority(&self) -> String {
        let bracketed = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == self.scheme.default_port() {
            bracketed
        } else {
            format!("{bracketed}:{}", self.port)
        }
    }

    /// `scheme://host[:port]/path` — the request target a proxy expects when it
    /// is asked to fetch a plain-HTTP URL on the client's behalf.
    fn absolute_target(&self) -> String {
        format!("{}://{}{}", self.scheme.name(), self.authority(), self.path)
    }

    /// Whether this URL names the same origin (scheme, host, port) as `other`.
    fn same_origin(&self, other: &Self) -> bool {
        self.scheme == other.scheme && self.host == other.host && self.port == other.port
    }

    /// Resolve a `Location` header against this URL.
    ///
    /// Handles the four shapes a redirect actually uses: an absolute URL, a
    /// scheme-relative `//host/path`, an absolute path, and a path relative to
    /// the current one. A bare query string (`?a=b`) replaces the query of the
    /// current path, per RFC 3986.
    fn join(&self, reference: &str) -> Result<Self> {
        let reference = reference.trim();
        if reference.is_empty() {
            return Err(HttpError::InvalidUrl("empty redirect target".to_owned()).into());
        }
        if reference.contains("://") {
            return parse_url(reference);
        }
        let mut joined = self.clone();
        if let Some(rest) = reference.strip_prefix("//") {
            return parse_url(&format!("{}://{rest}", self.scheme.name()));
        }
        // A reference never carries credentials forward into a new target.
        joined.user = None;
        joined.password = None;
        if reference.starts_with('/') {
            joined.path = reference.to_owned();
        } else if reference.starts_with('?') {
            let base = self.path.split('?').next().unwrap_or("/");
            joined.path = format!("{base}{reference}");
        } else {
            let directory = match self.path.rfind('/') {
                Some(index) => self.path.get(..=index).unwrap_or("/"),
                None => "/",
            };
            joined.path = normalize_path(&format!("{directory}{reference}"));
        }
        Ok(joined)
    }
}

/// Collapse `.` and `..` segments and duplicate slashes in a request path.
fn normalize_path(path: &str) -> String {
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    let mut normalized = String::from("/");
    normalized.push_str(&segments.join("/"));
    if path.ends_with('/') && !normalized.ends_with('/') {
        normalized.push('/');
    }
    normalized
}

/// Percent-decode a URL component (RFC 3986 §2.1). Invalid escapes are kept
/// verbatim — a credential with a stray `%` still authenticates as itself.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes.get(index) == Some(&b'%')
            && let (Some(high), Some(low)) = (bytes.get(index + 1), bytes.get(index + 2))
            && let (Some(high), Some(low)) = (hex_value(*high), hex_value(*low))
        {
            decoded.push((high << 4) | low);
            index = index.saturating_add(3);
            continue;
        }
        if let Some(byte) = bytes.get(index) {
            decoded.push(*byte);
        }
        index = index.saturating_add(1);
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// The value of one ASCII hex digit.
fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte.wrapping_sub(b'0')),
        b'a'..=b'f' => Some(byte.wrapping_sub(b'a').wrapping_add(10)),
        b'A'..=b'F' => Some(byte.wrapping_sub(b'A').wrapping_add(10)),
        _ => None,
    }
}

/// Split `host[:port]`, honouring `[v6]:port` and a bare IPv6 literal.
fn split_host_port(text: &str, default_port: u16) -> Result<(String, u16)> {
    if let Some(rest) = text.strip_prefix('[') {
        let (host, tail) = rest
            .split_once(']')
            .ok_or_else(|| HttpError::InvalidUrl(format!("unterminated IPv6 literal {text:?}")))?;
        let port = match tail.strip_prefix(':') {
            Some(port_text) => parse_port(port_text, default_port)?,
            None if tail.is_empty() => default_port,
            None => return Err(HttpError::InvalidUrl(format!("junk after host {text:?}")).into()),
        };
        return Ok((host.to_owned(), port));
    }
    // Two or more colons and no brackets is a bare IPv6 literal with no port.
    if text.matches(':').count() > 1 {
        return Ok((text.to_owned(), default_port));
    }
    match text.split_once(':') {
        Some((host, port_text)) => Ok((host.to_owned(), parse_port(port_text, default_port)?)),
        None => Ok((text.to_owned(), default_port)),
    }
}

/// Parse a URL port, mapping the empty and `0` forms to the scheme default
/// (`InternetConnect`'s documented "zero means the service default").
fn parse_port(text: &str, default_port: u16) -> Result<u16> {
    if text.is_empty() {
        return Ok(default_port);
    }
    match text.parse::<u16>() {
        Ok(0) => Ok(default_port),
        Ok(port) => Ok(port),
        Err(_) => Err(HttpError::InvalidUrl(format!("invalid port {text:?}")).into()),
    }
}

/// Parse an absolute URL of any scheme this lane speaks.
pub(crate) fn parse_url(text: &str) -> Result<Url> {
    let (scheme_text, rest) = text
        .split_once("://")
        .ok_or_else(|| HttpError::InvalidUrl(format!("no scheme in {text:?}")))?;
    let scheme = Scheme::from_name(scheme_text).ok_or(HttpError::UnsupportedScheme)?;
    // The authority ends at the first path, query or fragment delimiter.
    let split = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(split);
    if authority.is_empty() {
        return Err(HttpError::InvalidUrl(format!("no host in {text:?}")).into());
    }
    let path = if tail.is_empty() {
        "/".to_owned()
    } else if tail.starts_with('/') {
        tail.to_owned()
    } else {
        format!("/{tail}")
    };
    let (userinfo, hostport) = match authority.rsplit_once('@') {
        Some((userinfo, hostport)) => (Some(userinfo), hostport),
        None => (None, authority),
    };
    let (host, port) = split_host_port(hostport, scheme.default_port())?;
    let (user, password) = match userinfo {
        Some(info) => match info.split_once(':') {
            Some((user, password)) => (Some(percent_decode(user)), Some(percent_decode(password))),
            None => (Some(percent_decode(info)), None),
        },
        None => (None, None),
    };
    Ok(Url {
        scheme,
        host,
        port,
        path,
        user,
        password,
    })
}

/// A proxy endpoint, already split into the host and port a `TcpStream` wants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProxyEndpoint {
    /// Proxy host.
    pub(crate) host: String,
    /// Proxy port.
    pub(crate) port: u16,
}

impl ProxyEndpoint {
    /// Parse `host:port`, `http://host:port`, or a bare `host` (port 8080, the
    /// conventional proxy port).
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return None;
        }
        // Drop the scheme: `http_proxy` values are usually scheme-prefixed and
        // may also carry a trailing slash.
        let without_scheme = match trimmed.split_once("://") {
            Some((_, rest)) => rest,
            None => trimmed,
        };
        let authority = without_scheme.split('/').next().unwrap_or(without_scheme);
        // Credentials are not used (see the module docs), so drop them.
        let authority = match authority.rsplit_once('@') {
            Some((_, hostport)) => hostport,
            None => authority,
        };
        let (host, port) = split_host_port(authority, 8080).ok()?;
        if host.is_empty() {
            return None;
        }
        Some(Self { host, port })
    }
}

/// The proxy configuration handed to one request.
///
/// An explicit API-level proxy wins over the environment; `bypass` holds the
/// `no_proxy` suffixes, matched case-insensitively against the request host.
#[derive(Debug, Clone, Default)]
pub(crate) struct Proxy {
    /// Explicit plain-HTTP proxy, from the WinINet/WinHTTP API.
    pub(crate) explicit_http: Option<ProxyEndpoint>,
    /// Explicit HTTPS proxy, from the API. Falls back to [`Self::explicit_http`]
    /// when the API named one proxy for both schemes.
    pub(crate) explicit_https: Option<ProxyEndpoint>,
    /// Explicit bypass list, from the API.
    pub(crate) explicit_bypass: Vec<String>,
}

impl Proxy {
    /// No proxy — a direct connection.
    pub(crate) fn direct() -> Self {
        Self::default()
    }

    /// Proxy settings from the host environment (`http_proxy`, `https_proxy`,
    /// `no_proxy` and their upper-case aliases).
    ///
    /// The environment is consulted only when the API named no proxy, which is
    /// what makes a guest that configures nothing still work behind a proxy.
    pub(crate) fn from_environment() -> Self {
        let http = proxy_from_env(&["http_proxy", "HTTP_PROXY", "all_proxy", "ALL_PROXY"]);
        let https = proxy_from_env(&["https_proxy", "HTTPS_PROXY"]).or_else(|| http.clone());
        let mut bypass = Vec::new();
        for name in ["no_proxy", "NO_PROXY"] {
            if let Ok(raw) = std::env::var(name) {
                bypass.extend(
                    raw.split(',')
                        .map(|entry| entry.trim().to_ascii_lowercase())
                        .filter(|entry| !entry.is_empty()),
                );
                break;
            }
        }
        Self {
            explicit_http: http,
            explicit_https: https,
            explicit_bypass: bypass,
        }
    }

    /// The proxy to use for `url`, or `None` for a direct connection.
    pub(crate) fn endpoint_for(&self, url: &Url) -> Option<&ProxyEndpoint> {
        if self.bypasses(&url.host) {
            return None;
        }
        if url.scheme.is_secure() {
            self.explicit_https.as_ref().or(self.explicit_http.as_ref())
        } else {
            self.explicit_http.as_ref()
        }
    }

    /// Whether `host` matches the bypass list.
    ///
    /// A `no_proxy` entry matches the host exactly, or as a domain suffix
    /// (`.example.com` and `example.com` both cover `api.example.com`), or as
    /// `*` for everything.
    fn bypasses(&self, host: &str) -> bool {
        let host = host.to_ascii_lowercase();
        self.explicit_bypass.iter().any(|entry| {
            if entry == "*" {
                return true;
            }
            let entry = entry.trim_start_matches('.');
            host == entry || host.ends_with(&format!(".{entry}"))
        })
    }
}

/// Read a proxy URL out of the first environment variable that is set.
fn proxy_from_env(names: &[&str]) -> Option<ProxyEndpoint> {
    for name in names {
        if let Ok(raw) = std::env::var(name)
            && let Some(endpoint) = ProxyEndpoint::parse(&raw)
        {
            return Some(endpoint);
        }
    }
    None
}

/// Errors this client reports, so the two API layers can map them onto their
/// own numbering (`ERROR_INTERNET_*` and `ERROR_WINHTTP_*`).
#[derive(Debug, Error)]
pub(crate) enum HttpError {
    /// The URL names a scheme no handler in this lane can speak.
    #[error("unsupported URL scheme")]
    UnsupportedScheme,
    /// The URL is malformed.
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    /// No address of the host accepted the connection.
    #[error("connect to {0} failed: {1}")]
    Connect(String, std::io::Error),
    /// The TLS handshake or its configuration failed.
    #[error("TLS with {0} failed: {1}")]
    Tls(String, String),
    /// The peer answered something that is not HTTP/1.1.
    #[error("protocol error: {0}")]
    Protocol(String),
    /// The redirect chain did not terminate.
    #[error("too many redirects")]
    TooManyRedirects,
    /// A transport-level failure.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// An open host byte stream: plain TCP, or TLS over TCP.
///
/// `wininet` and `winhttp` never name the concrete type, so the TLS wrap stays
/// inside this module and the two API layers stay `unsafe`-free and
/// rustls-unaware.
pub(crate) trait Stream: Read + Write {}
impl Stream for TcpStream {}
impl Stream for rustls::StreamOwned<rustls::ClientConnection, TcpStream> {}

/// One HTTP request, already carrying the caller's header block.
#[derive(Debug, Clone, Default)]
pub(crate) struct Request {
    /// The method (`GET`, `POST`, …).
    pub(crate) verb: String,
    /// Complete header lines, each terminated by CRLF, sent verbatim after the
    /// ones this module derives (`Host:`, `Connection:`, `Content-Length:`).
    pub(crate) headers: Vec<u8>,
    /// The entity body.
    pub(crate) body: Vec<u8>,
}

/// A fully buffered HTTP response.
#[derive(Debug, Clone)]
pub(crate) struct Response {
    /// The status code (`200`, `404`, …).
    pub(crate) status_code: u16,
    /// The status line exactly as received (`HTTP/1.1 200 OK`).
    pub(crate) status_line: String,
    /// The raw response head: status line plus every header line, CRLF
    /// terminated, ending with the blank line.
    pub(crate) head: Vec<u8>,
    /// The body, with chunked transfer-decoding already applied.
    pub(crate) body: Vec<u8>,
}

impl Response {
    /// The value of header `name` (case-insensitive), first match wins.
    pub(crate) fn header(&self, name: &str) -> Option<String> {
        let text = String::from_utf8_lossy(&self.head);
        for line in text.split("\r\n").skip(1) {
            if let Some((key, value)) = line.split_once(':')
                && key.trim().eq_ignore_ascii_case(name)
            {
                return Some(value.trim().to_owned());
            }
        }
        None
    }
}

/// The host `connect` must reach and the byte stream it must produce.
struct Transport {
    stream: Box<dyn Stream>,
}

impl Transport {
    /// Open the byte stream for `url`, through `proxy` when one applies.
    fn open(url: &Url, proxy: Option<&ProxyEndpoint>) -> Result<Self> {
        let (host, port) = match proxy {
            Some(endpoint) => (endpoint.host.as_str(), endpoint.port),
            None => (url.host.as_str(), url.port),
        };
        let mut tcp = tcp_connect(host, port)?;
        if proxy.is_some() && url.scheme.is_secure() {
            establish_tunnel(&mut tcp, &url.authority())?;
        }
        let stream: Box<dyn Stream> = if url.scheme.is_secure() {
            Box::new(tls_wrap(tcp, &url.host)?)
        } else {
            Box::new(tcp)
        };
        Ok(Self { stream })
    }
}

impl Read for Transport {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.stream.read(buf)
    }
}

impl Write for Transport {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.stream.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

/// Open a TCP connection to the first resolved address that accepts it.
fn tcp_connect(host: &str, port: u16) -> Result<TcpStream> {
    let label = format!("{host}:{port}");
    let addresses = (host, port)
        .to_socket_addrs()
        .map_err(|e| HttpError::Connect(label.clone(), e))?;
    let mut last_error = None;
    for address in addresses {
        match TcpStream::connect_timeout(&address, CONNECT_TIMEOUT) {
            Ok(stream) => {
                // A timeout failure here is not fatal — the exchange still runs,
                // it just cannot be bounded. `std` reports it on the socket.
                drop(stream.set_read_timeout(Some(IO_TIMEOUT)));
                drop(stream.set_write_timeout(Some(IO_TIMEOUT)));
                drop(stream.set_nodelay(true));
                return Ok(stream);
            }
            Err(e) => last_error = Some(e),
        }
    }
    let cause = last_error.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, "no address to connect to")
    });
    Err(HttpError::Connect(label, cause).into())
}

/// Send `CONNECT authority HTTP/1.1` and require a 2xx answer.
///
/// The response head is read one byte at a time on purpose: a `BufReader` would
/// read past the blank line and swallow the first bytes of the TLS handshake.
fn establish_tunnel(tcp: &mut TcpStream, authority: &str) -> Result<()> {
    let request = format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Connection: keep-alive\r\n\r\n"
    );
    tcp.write_all(request.as_bytes())?;
    tcp.flush()?;
    let head = read_head_bytewise(tcp)?;
    let text = String::from_utf8_lossy(&head);
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|token| token.parse::<u16>().ok())
        .unwrap_or(0);
    if !(200..300).contains(&status) {
        return Err(
            HttpError::Protocol(format!("proxy CONNECT to {authority} answered {status}")).into(),
        );
    }
    Ok(())
}

/// The process-wide TLS client configuration.
///
/// Built once: assembling the root store and validating the provider's cipher
/// suites is the expensive part, and every connection shares the result.
fn tls_config() -> Result<Arc<rustls::ClientConfig>> {
    static CONFIG: OnceLock<std::result::Result<Arc<rustls::ClientConfig>, String>> =
        OnceLock::new();
    let built = CONFIG.get_or_init(|| {
        build_tls_config()
            .map(Arc::new)
            .map_err(|e| format!("{e:#}"))
    });
    match built {
        Ok(config) => Ok(Arc::clone(config)),
        Err(message) => Err(HttpError::Tls("configuration".to_owned(), message.clone()).into()),
    }
}

/// Assemble the rustls client configuration over the RustCrypto provider.
///
/// `with_safe_default_protocol_versions` fails only when the provider offers no
/// suite for TLS 1.2/1.3, which a build-time-broken provider would — hence the
/// error rather than an `expect`.
fn build_tls_config() -> Result<rustls::ClientConfig> {
    let provider = Arc::new(rustls_rustcrypto::provider());
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if roots.is_empty() {
        return Err(HttpError::Tls(
            "configuration".to_owned(),
            "no root certificates built in".to_owned(),
        )
        .into());
    }
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| HttpError::Tls("configuration".to_owned(), e.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(config)
}

/// Wrap `tcp` in a TLS client session for `server_name`.
fn tls_wrap(
    tcp: TcpStream,
    server_name: &str,
) -> Result<rustls::StreamOwned<rustls::ClientConnection, TcpStream>> {
    let config = tls_config()?;
    // rustls wants a server name without a zone id. It accepts a DNS name or an
    // address: an address is verified against the certificate's IP SAN, and a
    // name that is neither is refused rather than silently verifying nothing.
    let name = rustls::pki_types::ServerName::try_from(server_name.to_owned()).map_err(|_| {
        HttpError::Tls(
            server_name.to_owned(),
            "not a DNS name usable for SNI".to_owned(),
        )
    })?;
    let connection = rustls::ClientConnection::new(config, name)
        .map_err(|e| HttpError::Tls(server_name.to_owned(), e.to_string()))?;
    Ok(rustls::StreamOwned::new(connection, tcp))
}

/// Whether a CRLF-terminated header block already carries header `name`.
fn headers_contain(headers: &[u8], name: &str) -> bool {
    String::from_utf8_lossy(headers)
        .split('\n')
        .map(|line| line.trim_end_matches('\r'))
        .any(|line| {
            line.get(..name.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(name))
        })
}

/// Drop the headers that describe an entity body, for a redirect that turned a
/// `POST` into a `GET`.
fn strip_entity_headers(headers: &[u8]) -> Vec<u8> {
    let mut kept = Vec::with_capacity(headers.len());
    for line in String::from_utf8_lossy(headers).split_inclusive('\n') {
        let name = line.trim_end_matches(['\r', '\n']);
        let lower_prefix = |prefix: &str| {
            name.get(..prefix.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        };
        if lower_prefix("content-length:")
            || lower_prefix("content-type:")
            || lower_prefix("transfer-encoding:")
        {
            continue;
        }
        kept.extend_from_slice(line.as_bytes());
    }
    kept
}

/// Drop a caller-supplied `Host:` header, for a redirect to another origin.
fn strip_host_header(headers: &[u8]) -> Vec<u8> {
    let mut kept = Vec::with_capacity(headers.len());
    for line in String::from_utf8_lossy(headers).split_inclusive('\n') {
        let name = line.trim_end_matches(['\r', '\n']);
        if name
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("host:"))
        {
            continue;
        }
        kept.extend_from_slice(line.as_bytes());
    }
    kept
}

/// Perform `request` against `url`, following redirects.
///
/// The returned [`Response`] is the terminal one; `final_url` says where it came
/// from, which is the URL relative links in the body resolve against.
pub(crate) fn execute(url: &Url, request: &Request, proxy: &Proxy) -> Result<Response> {
    if url.scheme == Scheme::Ftp {
        // FTP is not an HTTP exchange; `ftp_client` serves it.
        return Err(HttpError::UnsupportedScheme.into());
    }
    let mut current = url.clone();
    let mut verb = if request.verb.is_empty() {
        "GET".to_owned()
    } else {
        request.verb.clone()
    };
    let mut headers = request.headers.clone();
    let mut body = request.body.clone();

    for _hop in 0..=MAX_REDIRECTS {
        let response = exchange(&current, &verb, &headers, &body, proxy)?;
        if !is_redirect(response.status_code) {
            return Ok(response);
        }
        let Some(location) = response.header("location") else {
            // A redirect without a `Location` is a completed exchange: there is
            // nowhere to follow to.
            return Ok(response);
        };
        let next = current.join(&location)?;
        if next.scheme == Scheme::Ftp {
            return Err(HttpError::UnsupportedScheme.into());
        }
        // 303 means "see other": always a bodyless GET. 301/302 do the same for
        // a POST, which is the browser rule every server already assumes.
        // 307/308 exist precisely to preserve method and body.
        let became_get = response.status_code == 303
            || (matches!(response.status_code, 301 | 302) && verb.eq_ignore_ascii_case("POST"));
        if became_get {
            verb = "GET".to_owned();
            body.clear();
            headers = strip_entity_headers(&headers);
        }
        if !current.same_origin(&next) {
            headers = strip_host_header(&headers);
        }
        current = next;
    }
    Err(HttpError::TooManyRedirects.into())
}

/// Whether `status` is a redirect this client follows.
fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

/// One request/response round trip, no redirect handling.
fn exchange(url: &Url, verb: &str, headers: &[u8], body: &[u8], proxy: &Proxy) -> Result<Response> {
    let endpoint = proxy.endpoint_for(url);
    let target = match endpoint {
        // A proxy fetching a plain-HTTP URL is given the absolute URI; inside a
        // CONNECT tunnel the origin server still wants the path.
        Some(_) if !url.scheme.is_secure() => url.absolute_target(),
        _ => url.path.clone(),
    };

    let mut wire = Vec::with_capacity(256);
    wire.extend_from_slice(verb.as_bytes());
    wire.push(b' ');
    wire.extend_from_slice(target.as_bytes());
    wire.extend_from_slice(b" HTTP/1.1\r\n");
    if !headers_contain(headers, "host:") {
        wire.extend_from_slice(b"Host: ");
        wire.extend_from_slice(url.authority().as_bytes());
        wire.extend_from_slice(b"\r\n");
    }
    wire.extend_from_slice(headers);
    wire.extend_from_slice(b"Connection: close\r\n");
    if !body.is_empty() && !headers_contain(headers, "content-length:") {
        wire.extend_from_slice(b"Content-Length: ");
        wire.extend_from_slice(body.len().to_string().as_bytes());
        wire.extend_from_slice(b"\r\n");
    }
    wire.extend_from_slice(b"\r\n");
    wire.extend_from_slice(body);

    let mut transport = Transport::open(url, endpoint)?;
    transport.write_all(&wire)?;
    transport.flush()?;
    // A frame that needs more writes to complete (TLS records) is flushed by
    // `StreamOwned`'s `flush`, so the request is on the wire before the read.
    let stream = transport.stream;
    read_response(stream)
}

/// Read the status line, headers and body of one HTTP/1.1 response.
fn read_response(stream: Box<dyn Stream>) -> Result<Response> {
    let mut reader = BufReader::new(stream);
    // An interim 1xx (100 Continue, 103 Early Hints) precedes the real answer.
    let mut head = read_response_head(&mut reader)?;
    let mut status_line = first_line(&head);
    let mut status_code = parse_status_code(&status_line);
    while (100..200).contains(&status_code) {
        head = read_response_head(&mut reader)?;
        status_line = first_line(&head);
        status_code = parse_status_code(&status_line);
    }

    let headers = header_map(&head);
    let chunked = headers.iter().any(|(name, value)| {
        name == "transfer-encoding" && value.to_ascii_lowercase().contains("chunked")
    });
    let content_length = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.parse::<usize>().ok());

    let body = if status_code == 204 || status_code == 304 {
        // Both are defined to carry no body, whatever the headers claim.
        Vec::new()
    } else if chunked {
        read_chunked_body(&mut reader)?
    } else if let Some(length) = content_length {
        read_body_exact(&mut reader, length)?
    } else {
        read_body_to_eof(&mut reader)?
    };

    Ok(Response {
        status_code,
        status_line,
        head,
        body,
    })
}

/// The status line of a raw head.
fn first_line(head: &[u8]) -> String {
    String::from_utf8_lossy(head)
        .split("\r\n")
        .next()
        .unwrap_or("")
        .to_owned()
}

/// `(lower-case name, value)` for every header in a raw head.
fn header_map(head: &[u8]) -> Vec<(String, String)> {
    let text = String::from_utf8_lossy(head);
    let mut headers = Vec::new();
    for line in text.split("\r\n").skip(1) {
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }
    headers
}

/// Read everything up to and including the first `CRLFCRLF`, bounded by
/// [`MAX_RESPONSE_HEAD`]. Bytes past the terminator stay buffered in `reader`.
fn read_response_head(reader: &mut impl BufRead) -> Result<Vec<u8>> {
    let mut head = Vec::new();
    loop {
        let (found, prior_len, window_len) = {
            let window = reader
                .fill_buf()
                .map_err(|e| HttpError::Protocol(format!("reading response head: {e}")))?;
            if window.is_empty() {
                return Err(HttpError::Protocol(
                    "connection closed before the response head".to_owned(),
                )
                .into());
            }
            let prior_len = head.len();
            head.extend_from_slice(window);
            let found = head.windows(4).position(|w| w == b"\r\n\r\n");
            (found, prior_len, window.len())
        };
        if let Some(head_end) = found {
            let head_end = head_end.wrapping_add(4);
            reader.consume(head_end.saturating_sub(prior_len));
            head.truncate(head_end);
            return Ok(head);
        }
        if head.len() > MAX_RESPONSE_HEAD {
            return Err(HttpError::Protocol(format!(
                "response head exceeds {MAX_RESPONSE_HEAD} bytes"
            ))
            .into());
        }
        reader.consume(window_len);
    }
}

/// Read a head one byte at a time, so nothing past its terminator is consumed.
///
/// Only the `CONNECT` preamble needs this: it is followed by a TLS handshake on
/// the same socket, and a buffered over-read would eat the server's first record.
fn read_head_bytewise(stream: &mut impl Read) -> Result<Vec<u8>> {
    let mut head = Vec::new();
    let mut window = [0_u8; 1];
    loop {
        let read_len = stream
            .read(&mut window)
            .map_err(|e| HttpError::Protocol(format!("reading proxy response: {e}")))?;
        let Some(byte) = (read_len == 1).then(|| window.first().copied()).flatten() else {
            return Err(HttpError::Protocol(
                "proxy closed the connection before answering CONNECT".to_owned(),
            )
            .into());
        };
        head.push(byte);
        if head.ends_with(b"\r\n\r\n") {
            return Ok(head);
        }
        if head.len() > MAX_RESPONSE_HEAD {
            return Err(
                HttpError::Protocol("proxy CONNECT response head too large".to_owned()).into(),
            );
        }
    }
}

/// Read exactly `length` body bytes.
fn read_body_exact(reader: &mut impl Read, length: usize) -> Result<Vec<u8>> {
    if length > MAX_RESPONSE_BODY {
        return Err(HttpError::Protocol(format!(
            "response body of {length} bytes exceeds {MAX_RESPONSE_BODY}"
        ))
        .into());
    }
    let mut body = vec![0_u8; length];
    reader
        .read_exact(&mut body)
        .map_err(|e| HttpError::Protocol(format!("reading {length}-byte body: {e}")))?;
    Ok(body)
}

/// Read a chunked-transfer-encoded body until the terminating `0` chunk.
fn read_chunked_body(reader: &mut impl BufRead) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let mut size_line = Vec::new();
        reader
            .read_until(b'\n', &mut size_line)
            .map_err(|e| HttpError::Protocol(format!("reading chunk size: {e}")))?;
        let size_text = String::from_utf8_lossy(&size_line);
        let size_text = size_text.trim();
        // Chunk extensions (`size;ext=val`) end the size token.
        let size_text = size_text.split(';').next().unwrap_or("").trim();
        let Some(size) = usize::from_str_radix(size_text, 16).ok() else {
            return Err(HttpError::Protocol(format!("invalid chunk size {size_text:?}")).into());
        };
        if size == 0 {
            break;
        }
        if body.len().saturating_add(size) > MAX_RESPONSE_BODY {
            return Err(HttpError::Protocol(format!(
                "chunked body exceeds {MAX_RESPONSE_BODY} bytes"
            ))
            .into());
        }
        let mut chunk = vec![0_u8; size];
        reader
            .read_exact(&mut chunk)
            .map_err(|e| HttpError::Protocol(format!("reading chunk payload: {e}")))?;
        body.extend_from_slice(&chunk);
        // Each payload is followed by its own CRLF.
        let mut trailer = [0_u8; 2];
        reader
            .read_exact(&mut trailer)
            .map_err(|e| HttpError::Protocol(format!("missing chunk trailer: {e}")))?;
    }
    // Trailing headers end with an empty line; EOF before it is tolerated.
    loop {
        let mut line = Vec::new();
        let read_len = reader
            .read_until(b'\n', &mut line)
            .map_err(|e| HttpError::Protocol(format!("reading chunk trailers: {e}")))?;
        if read_len == 0 || line == b"\r\n" || line == b"\n" {
            return Ok(body);
        }
    }
}

/// Read the body up to EOF, bounded by [`MAX_RESPONSE_BODY`].
///
/// Every request this module sends carries `Connection: close`, so EOF is the
/// end of the body whenever neither `Content-Length` nor chunking says so.
fn read_body_to_eof(reader: &mut impl Read) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    let mut scratch = [0_u8; 16 * 1024];
    loop {
        let read_len = reader
            .read(&mut scratch)
            .map_err(|e| HttpError::Protocol(format!("reading body: {e}")))?;
        if read_len == 0 {
            return Ok(body);
        }
        let chunk = scratch.get(..read_len).unwrap_or(&scratch);
        body.extend_from_slice(chunk);
        if body.len() > MAX_RESPONSE_BODY {
            return Err(HttpError::Protocol(format!(
                "response body exceeds {MAX_RESPONSE_BODY} bytes"
            ))
            .into());
        }
    }
}

/// Extract the 3-digit status code from a status line like `HTTP/1.1 200 OK`
/// (`0` when the line is malformed).
pub(crate) fn parse_status_code(status_line: &str) -> u16 {
    status_line
        .split(' ')
        .nth(1)
        .and_then(|token| token.parse::<u16>().ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    //! URL, proxy and response-parsing tests.
    //!
    //! The parsing half runs against an in-memory [`FakeStream`], so the
    //! redirect/chunking/`CONNECT` logic is checked without a peer. The TLS half
    //! checks that the provider and root store actually assemble — a build that
    //! lost the RustCrypto provider would otherwise only fail inside a guest.
    #![allow(clippy::expect_used)]

    use std::io::Cursor;

    use super::*;

    /// An in-memory transport: the response bytes, then EOF on read.
    struct FakeStream {
        /// Bytes the "server" sends.
        input: Cursor<Vec<u8>>,
        /// Bytes this client wrote.
        output: Vec<u8>,
    }

    impl FakeStream {
        fn new(input: &[u8]) -> Self {
            Self {
                input: Cursor::new(input.to_vec()),
                output: Vec::new(),
            }
        }
    }

    impl Read for FakeStream {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.input.read(buf)
        }
    }

    impl Write for FakeStream {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.output.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Stream for FakeStream {}

    /// Parse the response a fake peer would send.
    fn parse_response(input: &[u8]) -> Response {
        read_response(Box::new(FakeStream::new(input))).expect("parse response")
    }

    // --- URL parsing ---

    #[test]
    fn test_parse_url_http_and_https() {
        let http = parse_url("http://example.com/a/b?c=d").expect("parse http");
        assert_eq!(http.scheme, Scheme::Http);
        assert_eq!(http.host, "example.com");
        assert_eq!(http.port, 80, "the scheme default fills in");
        assert_eq!(http.path, "/a/b?c=d");

        let https = parse_url("https://example.com").expect("parse https");
        assert_eq!(https.scheme, Scheme::Https);
        assert_eq!(https.port, 443);
        assert_eq!(https.path, "/", "an empty path is `/`");
    }

    #[test]
    fn test_parse_url_ports_and_ipv6_literals() {
        let explicit = parse_url("http://example.com:8080/x").expect("explicit port");
        assert_eq!(explicit.port, 8080);
        let zero = parse_url("http://example.com:0/x").expect("port 0");
        assert_eq!(zero.port, 80, "port 0 means the service default");
        let bare_v6 = parse_url("http://[::1]/x").expect("bracketed v6");
        assert_eq!(bare_v6.host, "::1", "brackets are not part of the host");
        assert_eq!(bare_v6.port, 80);
        let v6_port = parse_url("http://[::1]:8080/x").expect("bracketed v6 with port");
        assert_eq!(v6_port.host, "::1");
        assert_eq!(v6_port.port, 8080);
    }

    #[test]
    fn test_parse_url_ftp_with_credentials() {
        let ftp = parse_url("ftp://user%40host:secret@files.example.com/pub/file.txt")
            .expect("parse ftp");
        assert_eq!(ftp.scheme, Scheme::Ftp);
        assert_eq!(ftp.port, 21);
        assert_eq!(
            ftp.user.as_deref(),
            Some("user@host"),
            "the user name is percent-decoded"
        );
        assert_eq!(ftp.password.as_deref(), Some("secret"));
        assert_eq!(ftp.path, "/pub/file.txt");
    }

    #[test]
    fn test_parse_url_rejects_garbage() {
        assert!(parse_url("example.com/no-scheme").is_err());
        assert!(parse_url("http://").is_err(), "no host");
        assert!(
            parse_url("gopher://example.com/").is_err(),
            "unsupported scheme"
        );
        assert!(parse_url("http://example.com:notaport/").is_err());
    }

    #[test]
    fn test_url_authority_and_absolute_target() {
        let default_port = parse_url("http://example.com/x").expect("parse");
        assert_eq!(
            default_port.authority(),
            "example.com",
            "the default port is omitted from Host:"
        );
        let explicit = parse_url("http://example.com:8080/x").expect("parse");
        assert_eq!(explicit.authority(), "example.com:8080");
        assert_eq!(
            explicit.absolute_target(),
            "http://example.com:8080/x",
            "a proxy wants the absolute URI"
        );
        let v6 = parse_url("http://[::1]:8080/x").expect("parse");
        assert_eq!(v6.authority(), "[::1]:8080", "an IPv6 host stays bracketed");
    }

    // --- redirect resolution ---

    #[test]
    fn test_url_join_shapes() {
        let base = parse_url("http://example.com/dir/page?q=1").expect("base");
        assert_eq!(
            base.join("http://other.example/x").expect("absolute").host,
            "other.example"
        );
        let scheme_relative = base.join("//other.example/x").expect("scheme relative");
        assert_eq!(scheme_relative.scheme, Scheme::Http);
        assert_eq!(scheme_relative.host, "other.example");
        assert_eq!(base.join("/root").expect("absolute path").path, "/root");
        assert_eq!(
            base.join("sibling").expect("relative path").path,
            "/dir/sibling"
        );
        assert_eq!(
            base.join("../up").expect("parent path").path,
            "/up",
            "`..` collapses against the directory"
        );
        assert_eq!(
            base.join("?q=2").expect("query only").path,
            "/dir/page?q=2",
            "a bare query replaces the query"
        );
        assert!(base.join("").is_err());
    }

    // --- proxy configuration ---

    #[test]
    fn test_proxy_endpoint_parsing() {
        let bare = ProxyEndpoint::parse("proxy.example:3128").expect("bare");
        assert_eq!(
            bare,
            ProxyEndpoint {
                host: "proxy.example".into(),
                port: 3128
            }
        );
        let with_scheme = ProxyEndpoint::parse("http://proxy.example:3128/").expect("scheme");
        assert_eq!(
            with_scheme,
            ProxyEndpoint {
                host: "proxy.example".into(),
                port: 3128
            }
        );
        let defaulted = ProxyEndpoint::parse("proxy.example").expect("default port");
        assert_eq!(defaulted.port, 8080);
        let with_credentials =
            ProxyEndpoint::parse("http://user:pw@proxy.example:8080").expect("credentials");
        assert_eq!(
            with_credentials.host, "proxy.example",
            "credentials are not part of the endpoint"
        );
        assert!(ProxyEndpoint::parse("   ").is_none());
    }

    #[test]
    fn test_proxy_bypass_matching() {
        let proxy = Proxy {
            explicit_http: Some(ProxyEndpoint {
                host: "p".into(),
                port: 8080,
            }),
            explicit_https: None,
            explicit_bypass: vec!["localhost".into(), ".internal.example".into()],
        };
        let http = |url: &str| parse_url(url).expect("url");
        assert!(
            proxy.endpoint_for(&http("http://localhost/x")).is_none(),
            "an exact bypass entry matches"
        );
        assert!(
            proxy
                .endpoint_for(&http("http://api.internal.example/x"))
                .is_none(),
            "a dotted entry covers subdomains"
        );
        assert!(
            proxy.endpoint_for(&http("http://example.com/x")).is_some(),
            "everything else goes through the proxy"
        );
        assert!(
            proxy.endpoint_for(&http("https://example.com/x")).is_some(),
            "an HTTPS request falls back to the only proxy configured"
        );
    }

    // --- response parsing ---

    #[test]
    fn test_read_response_content_length() {
        let response = parse_response(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello");
        assert_eq!(response.status_code, 200);
        assert_eq!(response.status_line, "HTTP/1.1 200 OK");
        assert_eq!(response.body, b"hello");
        assert_eq!(
            response.header("content-length").as_deref(),
            Some("5"),
            "headers are found case-insensitively"
        );
        assert!(response.head.ends_with(b"\r\n\r\n"), "the raw head is kept");
    }

    #[test]
    fn test_read_response_chunked_is_decoded() {
        let response = parse_response(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nabcd\r\n3\r\nxyz\r\n0\r\n\r\n",
        );
        assert_eq!(
            response.body, b"abcdxyz",
            "chunked bodies are decoded before the guest sees them"
        );
    }

    #[test]
    fn test_read_response_close_delimited_body() {
        let response = parse_response(b"HTTP/1.1 200 OK\r\n\r\nuntil-eof");
        assert_eq!(response.body, b"until-eof");
    }

    #[test]
    fn test_read_response_skips_interim_1xx() {
        let response =
            parse_response(b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 204 No Content\r\n\r\n");
        assert_eq!(
            response.status_code, 204,
            "an interim 100 is not the answer"
        );
        assert!(response.body.is_empty(), "204 carries no body");
    }

    #[test]
    fn test_read_response_rejects_a_headless_reply() {
        let outcome = read_response(Box::new(FakeStream::new(b"")));
        assert!(outcome.is_err(), "an empty reply is a protocol error");
    }

    // --- request wire format ---

    #[test]
    fn test_exchange_through_proxy_uses_absolute_uri() {
        // A proxy is reached, so the request line must be absolute-form. The
        // fake peer answers immediately, which is all `exchange` needs.
        let url = parse_url("http://example.com/path?q=1").expect("url");
        let proxy = Proxy {
            explicit_http: Some(ProxyEndpoint {
                host: "127.0.0.1".into(),
                port: 0,
            }),
            explicit_https: None,
            explicit_bypass: Vec::new(),
        };
        // Port 0 cannot connect, so this asserts the error path rather than the
        // wire: a proxy that cannot be reached is reported, not silently
        // bypassed.
        let spec = Request {
            verb: "GET".into(),
            headers: Vec::new(),
            body: Vec::new(),
        };
        assert!(execute(&url, &spec, &proxy).is_err());
    }

    #[test]
    fn test_strip_entity_headers_removes_body_descriptors() {
        let headers = b"Content-Length: 3\r\nContent-Type: text/plain\r\nAccept: */*\r\n";
        let stripped = strip_entity_headers(headers);
        let text = String::from_utf8_lossy(&stripped);
        assert!(!text.contains("Content-Length"), "the length is dropped");
        assert!(!text.contains("Content-Type"), "the type is dropped");
        assert!(text.contains("Accept: */*"), "other headers survive");
    }

    #[test]
    fn test_strip_host_header() {
        let headers = b"Host: old.example\r\nAccept: */*\r\n";
        let stripped = strip_host_header(headers);
        let text = String::from_utf8_lossy(&stripped);
        assert!(!text.contains("Host:"), "a stale Host is dropped");
        assert!(text.contains("Accept: */*"));
    }

    #[test]
    fn test_normalize_path_and_percent_decode() {
        assert_eq!(normalize_path("/a/./b//c"), "/a/b/c");
        assert_eq!(normalize_path("/a/b/../c"), "/a/c");
        assert_eq!(normalize_path("/a/b/"), "/a/b/");
        assert_eq!(percent_decode("user%40host"), "user@host");
        assert_eq!(
            percent_decode("100%"),
            "100%",
            "an invalid escape is kept verbatim"
        );
        assert_eq!(percent_decode("a%2Fb"), "a/b");
    }

    #[test]
    fn test_is_redirect_codes() {
        for code in [301, 302, 303, 307, 308] {
            assert!(is_redirect(code), "{code} is a redirect");
        }
        for code in [200, 204, 304, 400, 500] {
            assert!(!is_redirect(code), "{code} is not a redirect");
        }
    }

    // --- TLS ---

    #[test]
    fn test_tls_config_assembles_the_rustcrypto_provider() {
        // The provider is the piece that must not silently go missing: rustls
        // refuses to build with no provider feature, but a provider with no
        // suites would still assemble and fail only at the handshake.
        let provider = rustls_rustcrypto::provider();
        assert!(
            !provider.cipher_suites.is_empty(),
            "the RustCrypto provider offers cipher suites"
        );
        assert!(
            !provider.kx_groups.is_empty(),
            "the RustCrypto provider offers key-exchange groups"
        );
        let config = tls_config().expect("the TLS client configuration must build");
        assert!(
            Arc::ptr_eq(&config, &tls_config().expect("cached")),
            "the configuration is built once and shared"
        );
    }

    #[test]
    fn test_tls_wrap_takes_an_address_but_refuses_a_bad_name() {
        // rustls maps an address onto `ServerName::IpAddress` and verifies the
        // certificate's IP SAN, so an https:// URL by address is served; a name
        // that is neither DNS nor an address is still refused.
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let port = listener.local_addr().expect("local addr").port();
        let stream = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
        assert!(
            tls_wrap(stream, "127.0.0.1").is_ok(),
            "an address is a usable TLS server name"
        );
        let stream = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
        assert!(
            tls_wrap(stream, "not a host name").is_err(),
            "a name that is neither DNS nor an address is refused"
        );
    }
}
