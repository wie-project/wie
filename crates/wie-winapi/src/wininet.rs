//! Handles `WININET.dll` — Internet / HTTP / FTP surface (string dispatch).
//!
//! Host strategy: the shared HTTP/1.1 client in [`crate::http_client`] (TLS,
//! redirects, proxy) and the FTP control channel in [`crate::ftp_client`]. No
//! FFI — `unsafe` is denied in this crate. [`WininetState`] owns the guest
//! `HINTERNET` handle tables (sessions / connections / requests) and lives in a
//! `DllStateMap` slot, heap-allocated on first load.
//!
//! Blocking semantics: the exchange in `HttpSendRequest` (and the implicit one
//! in `InternetOpenUrl`) runs synchronously on the guest thread while holding
//! the WinAPI mutex — a blocked request blocks the guest thread exactly like a
//! parked wait, the same model `ws2_32` uses for `recv`.
//!
//! Protocol surface:
//! * `http://` and `https://`. HTTPS runs on rustls driven by the RustCrypto
//!   provider, which is what keeps the host's no-C-dependency property.
//!   `INTERNET_FLAG_SECURE` on a `HttpOpenRequest` upgrades a connection whose
//!   `InternetConnect` port is the HTTPS default.
//! * `ftp://` for download: `InternetOpenUrl` on an FTP URL retrieves the file,
//!   and `InternetConnect(…, INTERNET_SERVICE_FTP, …)` exposes the directory and
//!   file verbs through [`crate::ftp_client`].
//! * Redirects (301/302/303/307/308) are followed by `http_client::execute`.
//!   `HttpSendRequest` reports the *terminal* status code, and the bytes
//!   `InternetReadFile` serves are the terminal response's.
//! * A proxy from `InternetOpen` (`INTERNET_OPEN_TYPE_PROXY`) is used for both
//!   schemes; otherwise `http_proxy`/`https_proxy`/`no_proxy` from the host
//!   environment. `INTERNET_OPEN_TYPE_DIRECT` disables both.
//!
//! Documented limits (never fake success):
//! * The response (head + body, chunked transfer-decoding applied) is fully
//!   buffered on the host before `InternetReadFile` serves it. Response head
//!   capped at 1 MiB, body at 64 MiB (a `Result` error beyond that).
//! * `InternetReadFile` serves head + body as one byte stream (the raw response
//!   head is not stripped) and returns FALSE once the buffer is exhausted — the
//!   exhaustion contract of this lane. The Windows contract returns TRUE with a
//!   zero byte count instead; real apps that loop on `read > 0` are unaffected.
//! * `InternetQueryOptionW/A` always fails with `ERROR_INVALID_PARAMETER` — no
//!   option data is faked.
//! * `FtpGetFile`/`FtpPutFile` move a whole file between the server and the
//!   guest filesystem (bottle volume or session-virtual file, the same routing
//!   `CopyFile` uses). Both always transfer in binary: the session is fixed to
//!   `TYPE I`, so `FTP_TRANSFER_TYPE_ASCII` does not rewrite line endings.
//! * `FtpFindFirstFile` is not implemented: it enumerates into a
//!   `WIN32_FIND_DATA` the guest walks with `InternetFindNextFile`.
use anyhow::{Context, Result};
use foldhash::HashMapExt;

use crate::capability::LastErrorAccess;
use crate::ftp_client::FtpSession;
use crate::guest_memory::write_u32;
use crate::http_client::{self, Proxy, ProxyEndpoint};
use crate::kernel32::{
    guest_path_exists, low_u32, read_ansi_string_from_cpu, read_wide_string_from_cpu,
    resolve_full_windows_path, resolve_guest_file_bytes, write_guest_file_bytes,
};
use crate::state::handle_newtype;
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult, WinApiState};

/// Fake `HINTERNET` handle base — clear of every other handle namespace
/// (`ws2_32` uses `0x5000_0000`, console `0x6000_0010`).
const HINTERNET_HANDLE_BASE: u64 = 0x5100_0000;
/// Cap for a guest URL string.
const MAX_URL_LEN: usize = 4096;
/// Cap for a guest header string.
const MAX_HEADER_LEN: usize = 64 * 1024;
/// `INTERNET_SERVICE_HTTP` (wininet.h).
const INTERNET_SERVICE_HTTP: u32 = 3;
/// `INTERNET_SERVICE_FTP` (wininet.h).
const INTERNET_SERVICE_FTP: u32 = 1;
/// `INTERNET_OPEN_TYPE_DIRECT` (wininet.h) — never use a proxy.
const INTERNET_OPEN_TYPE_DIRECT: u32 = 1;
/// `INTERNET_OPEN_TYPE_PROXY` (wininet.h) — always use `lpszProxyName`.
const INTERNET_OPEN_TYPE_PROXY: u32 = 3;
/// `INTERNET_CONNECTION_LAN` (wininet.h).
const INTERNET_CONNECTION_LAN: u32 = 0x2;
/// `INTERNET_FLAG_SECURE` (wininet.h) — the request runs over TLS.
const INTERNET_FLAG_SECURE: u32 = 0x0080_0000;
/// `GENERIC_READ` — `FtpOpenFile` retrieves.
const GENERIC_READ: u32 = 0x8000_0000;

// Error codes (winerror.h / wininet.h).
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_INVALID_HANDLE: u32 = 6;
const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_PATH_NOT_FOUND: u32 = 3;
const ERROR_FILE_EXISTS: u32 = 80;
const ERROR_INTERNET_CANNOT_CONNECT: u32 = 12029;
const ERROR_INTERNET_TIMEOUT: u32 = 12002;
const ERROR_INTERNET_INVALID_URL: u32 = 12005;
const ERROR_INTERNET_UNRECOGNIZED_SCHEME: u32 = 12006;
const ERROR_INTERNET_INCORRECT_HANDLE_TYPE: u32 = 12018;
const ERROR_INTERNET_EXTENDED_ERROR: u32 = 12003;

handle_newtype! {
    /// A session `HINTERNET` (`InternetOpen`).
    SessionHandle

    /// A connection `HINTERNET` (`InternetConnect`).
    ConnectionHandle

    /// A request `HINTERNET` (`InternetOpenUrl` / `HttpOpenRequest`).
    RequestHandle
}

/// Guest `HINTERNET` handle tables, owned by this module.
#[derive(Debug)]
pub struct WininetState {
    /// Live session handles (`InternetOpen`).
    sessions: foldhash::HashMap<SessionHandle, WininetSession>,
    /// Live connection handles (`InternetConnect`).
    connections: foldhash::HashMap<ConnectionHandle, WininetConnection>,
    /// Live request handles (`InternetOpenUrl` / `HttpOpenRequest`).
    requests: foldhash::HashMap<RequestHandle, WininetRequest>,
    /// Monotonic fake-`HINTERNET` allocator.
    next_handle: u64,
}

impl Default for WininetState {
    fn default() -> Self {
        Self {
            sessions: foldhash::HashMap::new(),
            connections: foldhash::HashMap::new(),
            requests: foldhash::HashMap::new(),
            next_handle: HINTERNET_HANDLE_BASE,
        }
    }
}

impl WininetState {
    /// Allocate the next fake `HINTERNET` value.
    fn alloc_handle(&mut self) -> u64 {
        let handle = self.next_handle;
        self.next_handle = handle.wrapping_add(1);
        handle
    }
}

/// A session handle's host-side identity: the user-agent string and the proxy
/// policy `InternetOpen` asked for.
#[derive(Debug, Default)]
struct WininetSession {
    agent: String,
    proxy: Proxy,
}

/// What an FTP connection needs in order to sign in on its first verb.
#[derive(Debug)]
struct FtpTarget {
    user: Option<String>,
    password: Option<String>,
}

/// A connection handle's host-side identity.
#[derive(Debug)]
struct WininetConnection {
    host: String,
    port: u16,
    /// `true` for `INTERNET_SERVICE_FTP`, `false` for `INTERNET_SERVICE_HTTP`.
    ftp: bool,
    /// Whether the connection speaks TLS (`https`), decided by the port.
    secure: bool,
    agent: String,
    proxy: Proxy,
    /// FTP login details, kept so the control session can be opened lazily.
    ftp_target: Option<FtpTarget>,
    /// The FTP control session, opened on the first FTP verb.
    ftp_session: Option<Box<FtpSession>>,
}

impl WininetConnection {
    /// The control session, connecting on first use.
    fn session(&mut self) -> Result<&mut FtpSession> {
        if self.ftp_session.is_none() {
            let (user, password) = match &self.ftp_target {
                Some(target) => (target.user.as_deref(), target.password.as_deref()),
                None => (None, None),
            };
            let session = FtpSession::connect(&self.host, self.port, user, password)?;
            self.ftp_session = Some(Box::new(session));
        }
        self.ftp_session
            .as_deref_mut()
            .context("wininet: FTP session vanished after connecting")
    }
}

/// A request handle: the request description plus the buffered response.
#[derive(Debug)]
struct WininetRequest {
    verb: String,
    path: String,
    host: String,
    port: u16,
    /// Whether the request runs over TLS.
    secure: bool,
    version: String,
    /// Extra headers merged from `HttpOpenRequest` + `HttpSendRequest`
    /// (raw bytes, sent verbatim after the request line).
    headers: Vec<u8>,
    /// The proxy policy the request was created under.
    proxy: Proxy,
    /// The FTP session an upload writes back to on close, when this handle was
    /// opened for writing with `FtpOpenFile`.
    upload: Option<(ConnectionHandle, String)>,
    /// Filled by the perform step (`HttpSendRequest` / `InternetOpenUrl`).
    status_code: u16,
    status_line: String,
    /// Buffered response: raw head bytes followed by the (chunked-decoded)
    /// body. `consumed` marks how much `InternetReadFile` has served.
    data: Vec<u8>,
    consumed: usize,
}

impl WininetRequest {
    fn unperformed(verb: String, path: String, host: String, port: u16) -> Self {
        Self {
            verb,
            path,
            host,
            port,
            secure: false,
            version: "HTTP/1.1".to_owned(),
            headers: Vec::new(),
            proxy: Proxy::direct(),
            upload: None,
            status_code: 0,
            status_line: String::new(),
            data: Vec::new(),
            consumed: 0,
        }
    }
}

/// Canonical handler tail (mirrors `ws2_32::finish`).
fn finish(engine: &mut dyn wie_cpu::CpuEngine, value: u64) -> Result<WinApiHandlerResult> {
    let return_address = engine
        .return_from_win64_api(value)
        .context("wininet return")?;
    Ok(WinApiHandlerResult {
        return_address,
        return_value: value,
    })
}

/// Finish with the process last-error recorded and `FALSE` returned.
fn finish_false(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut dyn LastErrorAccess,
    code: u32,
) -> Result<WinApiHandlerResult> {
    state.set_process_last_error(code);
    finish(engine, 0)
}

/// Dispatch a `wininet.dll` export by name (case-insensitive).
pub fn dispatch_wininet(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    dispatch_export(ctx, WININET_EXPORTS, name)
}

/// Census oracle: which `wininet.dll` exports are implemented.
pub fn is_export(name: &str) -> bool {
    export_listed(WININET_EXPORTS, name)
}

/// One implemented export of a string-dispatched DLL: the census name
/// (lowercase) plus its handler.
type ExportHandler = fn(&mut HandlerContext<'_>) -> Result<WinApiHandlerResult>;

/// Every implemented `wininet.dll` export — the single source shared by
/// [`dispatch_wininet`] and the census oracle [`is_export`].
pub(crate) const WININET_EXPORTS: &[(&str, ExportHandler)] = &[
    ("internetopenw", handle_internet_open_w),
    ("internetopena", handle_internet_open_a),
    ("internetclosehandle", handle_internet_close_handle),
    ("internetconnectw", handle_internet_connect_w),
    ("internetconnecta", handle_internet_connect_a),
    ("internetopenurlw", handle_internet_open_url_w),
    ("internetopenurla", handle_internet_open_url_a),
    ("httpopenrequestw", handle_http_open_request_w),
    ("httpopenrequesta", handle_http_open_request_a),
    ("httpaddrequestheadersw", handle_http_add_request_headers_w),
    ("httpaddrequestheadersa", handle_http_add_request_headers_a),
    ("httpqueryinfow", handle_http_query_info_w),
    ("httpqueryinfoa", handle_http_query_info_a),
    ("internetcrackurlw", handle_internet_crack_url_w),
    ("internetcrackurla", handle_internet_crack_url_a),
    ("httpsendrequestw", handle_http_send_request_w),
    ("httpsendrequesta", handle_http_send_request_a),
    ("internetreadfile", handle_internet_read_file),
    ("internetwritefile", handle_internet_write_file),
    (
        "internetquerydataavailable",
        handle_internet_query_data_available,
    ),
    ("internetsetoptionw", handle_internet_set_option_w),
    ("internetsetoptiona", handle_internet_set_option_a),
    (
        "internetsetstatuscallbackw",
        handle_internet_set_status_callback,
    ),
    (
        "internetsetstatuscallbacka",
        handle_internet_set_status_callback,
    ),
    (
        "internetgetconnectedstate",
        handle_internet_get_connected_state,
    ),
    ("internetqueryoptionw", handle_internet_query_option_w),
    ("internetqueryoptiona", handle_internet_query_option_a),
    // FTP.
    ("ftpopenfilew", handle_ftp_open_file_w),
    ("ftpopenfilea", handle_ftp_open_file_a),
    ("ftpgetfilew", handle_ftp_get_file_w),
    ("ftpgetfilea", handle_ftp_get_file_a),
    ("ftpputfilew", handle_ftp_put_file_w),
    ("ftpputfilea", handle_ftp_put_file_a),
    (
        "ftpsetcurrentdirectoryw",
        handle_ftp_set_current_directory_w,
    ),
    (
        "ftpsetcurrentdirectorya",
        handle_ftp_set_current_directory_a,
    ),
    (
        "ftpgetcurrentdirectoryw",
        handle_ftp_get_current_directory_w,
    ),
    (
        "ftpgetcurrentdirectorya",
        handle_ftp_get_current_directory_a,
    ),
    ("ftpcreatedirectoryw", handle_ftp_create_directory_w),
    ("ftpcreatedirectorya", handle_ftp_create_directory_a),
    ("ftpremovedirectoryw", handle_ftp_remove_directory_w),
    ("ftpremovedirectorya", handle_ftp_remove_directory_a),
    ("ftpdeletefilew", handle_ftp_delete_file_w),
    ("ftpdeletefilea", handle_ftp_delete_file_a),
    ("ftprenamefilew", handle_ftp_rename_file_w),
    ("ftprenamefilea", handle_ftp_rename_file_a),
    ("ftpgetfilesize", handle_ftp_get_file_size),
    ("ftpcommandw", handle_ftp_command_w),
    ("ftpcommanda", handle_ftp_command_a),
];

/// Route `name` through an export table; `None` when it is not implemented.
fn dispatch_export(
    ctx: &mut HandlerContext<'_>,
    exports: &[(&str, ExportHandler)],
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    let wanted = name.to_ascii_lowercase();
    let Some((_, handler)) = exports
        .iter()
        .find(|(export, _)| *export == wanted.as_str())
    else {
        return Ok(None);
    };
    handler(ctx).map(Some)
}

/// Whether a lowercased `name` appears in an export table.
fn export_listed(exports: &[(&str, ExportHandler)], name: &str) -> bool {
    let wanted = name.to_ascii_lowercase();
    exports.iter().any(|(export, _)| *export == wanted.as_str())
}

/// Which character encoding a WinInet A/W pair uses for its string
/// parameters.
#[derive(Debug, Clone, Copy)]
enum StringEncoding {
    /// UTF-16LE (`…W` exports).
    Wide,
    /// The ANSI code page (`…A` exports).
    Ansi,
}

impl StringEncoding {
    /// Read a NUL-terminated guest string of this encoding, capped at `max`
    /// units.
    fn read_string(
        self,
        engine: &mut dyn wie_cpu::CpuEngine,
        va: u64,
        max: usize,
    ) -> Result<String> {
        if va == 0 {
            return Ok(String::new());
        }
        match self {
            Self::Wide => read_wide_string_from_cpu(engine, va, max),
            Self::Ansi => read_ansi_string_from_cpu(engine, va, max),
        }
    }

    /// Read a header string of this encoding from guest memory as raw wire
    /// bytes (CP1252, the ACP — the format headers are sent in).
    fn read_header_bytes(self, engine: &mut dyn wie_cpu::CpuEngine, va: u64) -> Result<Vec<u8>> {
        if va == 0 {
            return Ok(Vec::new());
        }
        let text = self.read_string(engine, va, MAX_HEADER_LEN)?;
        Ok(crate::guest_string::encode_cp1252(&text))
    }

    /// Write `text` into a guest buffer of `capacity` units, returning the
    /// content length in those units.
    fn write_string(
        self,
        engine: &mut dyn wie_cpu::CpuEngine,
        va: u64,
        capacity: u64,
        text: &str,
    ) -> Result<u64> {
        crate::guest_string::write_out_string(engine, va, capacity, text, self.is_wide())
    }

    /// Whether this encoding is UTF-16.
    fn is_wide(self) -> bool {
        matches!(self, Self::Wide)
    }
}

/// Map a request-perform failure to a graceful `FALSE` + last error.
fn finish_perform_failure(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    cause: &anyhow::Error,
) -> Result<WinApiHandlerResult> {
    tracing::debug!("wininet request failed: {cause:#}");
    finish_false(engine, state, perform_error_code(cause))
}

/// The `ERROR_INTERNET_*` code a perform failure maps onto.
fn perform_error_code(cause: &anyhow::Error) -> u32 {
    if let Some(http_error) = cause.downcast_ref::<http_client::HttpError>() {
        return match http_error {
            http_client::HttpError::Connect(_, io) | http_client::HttpError::Io(io) => {
                if io.kind() == std::io::ErrorKind::TimedOut {
                    ERROR_INTERNET_TIMEOUT
                } else {
                    ERROR_INTERNET_CANNOT_CONNECT
                }
            }
            http_client::HttpError::Tls(_, _) => ERROR_INTERNET_CANNOT_CONNECT,
            http_client::HttpError::UnsupportedScheme => ERROR_INTERNET_UNRECOGNIZED_SCHEME,
            http_client::HttpError::InvalidUrl(_) => ERROR_INTERNET_INVALID_URL,
            http_client::HttpError::Protocol(_) | http_client::HttpError::TooManyRedirects => {
                ERROR_INTERNET_CANNOT_CONNECT
            }
        };
    }
    if let Some(ftp_error) = cause.downcast_ref::<crate::ftp_client::FtpError>() {
        return match ftp_error {
            crate::ftp_client::FtpError::LoginRefused(_, _) => ERROR_INTERNET_CANNOT_CONNECT,
            _ => ERROR_INTERNET_EXTENDED_ERROR,
        };
    }
    ERROR_INTERNET_CANNOT_CONNECT
}

/// Build the proxy policy `InternetOpen` asked for.
fn proxy_for_open(
    access_type: u32,
    proxy_name: Option<String>,
    proxy_bypass: Option<String>,
) -> Proxy {
    match access_type {
        INTERNET_OPEN_TYPE_DIRECT => Proxy::direct(),
        INTERNET_OPEN_TYPE_PROXY => {
            let endpoint = proxy_name
                .as_deref()
                .and_then(ProxyEndpoint::parse)
                // An explicit proxy with no parseable name is a client error,
                // but a *failed* request is a worse answer than a direct one:
                // fall through to the environment instead.
                .or_else(|| Proxy::from_environment().explicit_http);
            let bypass = proxy_bypass
                .map(|raw| {
                    raw.split(';')
                        .chain(raw.split(','))
                        .map(|entry| entry.trim().to_ascii_lowercase())
                        .filter(|entry| !entry.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            Proxy {
                explicit_http: endpoint.clone(),
                explicit_https: endpoint,
                explicit_bypass: bypass,
            }
        }
        // PRECONFIG (0), PRECONFIG_WITH_NO_AUTOPROXY (4) and anything unknown:
        // the host's own proxy configuration is the best available answer.
        _ => Proxy::from_environment(),
    }
}

/// `HINTERNET InternetOpenW(LPCWSTR lpszAgent, DWORD dwAccessType,
///                          LPCWSTR lpszProxyName, LPCWSTR lpszProxyBypass,
///                          DWORD dwFlags)` shared body.
///
/// Creates a session handle carrying the user agent and the proxy policy every
/// connection it spawns inherits.
fn handle_internet_open(
    ctx: &mut HandlerContext<'_>,
    encoding: StringEncoding,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let agent_va = engine.read_rcx()?;
    let access_type = low_u32(engine.read_rdx()?, "InternetOpen access type")?;
    let proxy_va = engine.read_r8()?;
    let bypass_va = engine.read_r9()?;
    let _flags = arg(engine, 4)?;
    let agent = encoding.read_string(engine, agent_va, 256)?;
    let proxy_name = if proxy_va == 0 {
        None
    } else {
        Some(encoding.read_string(engine, proxy_va, MAX_URL_LEN)?)
    };
    let proxy_bypass = if bypass_va == 0 {
        None
    } else {
        Some(encoding.read_string(engine, bypass_va, MAX_URL_LEN)?)
    };
    let proxy = proxy_for_open(access_type, proxy_name, proxy_bypass);
    let handle = {
        let wininet = state.wininet();
        let handle = SessionHandle::from(wininet.alloc_handle());
        wininet
            .sessions
            .insert(handle, WininetSession { agent, proxy });
        handle
    };
    finish(engine, handle.as_u64())
}

/// `HINTERNET InternetOpenW(...)` — the wide variant.
fn handle_internet_open_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_internet_open(ctx, StringEncoding::Wide)
}

/// `HINTERNET InternetOpenA(LPCSTR lpszAgent, ...)` — ANSI variant.
fn handle_internet_open_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_internet_open(ctx, StringEncoding::Ansi)
}

/// `BOOL InternetCloseHandle(HINTERNET hInternet)` — frees any session /
/// connection / request handle.
///
/// A `FtpOpenFile(GENERIC_WRITE)` handle is uploaded (`STOR`) first, because
/// closing the handle is the only point at which the guest has finished
/// writing. A failed upload still frees the handle and returns FALSE: leaking
/// the handle would make the failure unrecoverable.
fn handle_internet_close_handle(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let internet_handle = engine.read_rcx()?;
    let request_handle = RequestHandle::from(internet_handle);

    let upload = {
        let wininet = state.wininet();
        wininet.requests.get(&request_handle).and_then(|request| {
            request
                .upload
                .clone()
                .map(|(connection, path)| (connection, path, request.data.clone()))
        })
    };
    let mut upload_error = None;
    if let Some((connection, path, body)) = upload
        && let Err(code) =
            with_ftp_session(state, connection, |session| session.store(&path, &body))
    {
        upload_error = Some(code);
    }

    let removed = {
        let wininet = state.wininet();
        wininet
            .sessions
            .remove(&SessionHandle::from(internet_handle))
            .is_some()
            || wininet
                .connections
                .remove(&ConnectionHandle::from(internet_handle))
                .is_some()
            || wininet.requests.remove(&request_handle).is_some()
    };
    if let Some(code) = upload_error {
        return finish_false(engine, state, code);
    }
    finish(engine, u64::from(removed))
}

/// `HINTERNET InternetConnect*` shared body.
fn handle_internet_connect(
    ctx: &mut HandlerContext<'_>,
    encoding: StringEncoding,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let session_handle = SessionHandle::from(engine.read_rcx()?);
    let server_va = engine.read_rdx()?;
    let port_raw = low_u32(engine.read_r8()?, &format!("{api_name} port"))?;
    let user_va = engine.read_r9()?;
    let password_va = arg(engine, 4)?;
    let service = low_u32(arg(engine, 5)?, &format!("{api_name} service"))?;
    let _flags = arg(engine, 6)?;
    let _context = arg(engine, 7)?;
    let (agent, proxy) = {
        let wininet = state.wininet();
        match wininet.sessions.get(&session_handle) {
            Some(session) => (session.agent.clone(), session.proxy.clone()),
            None => return finish_false(engine, state, ERROR_INVALID_HANDLE),
        }
    };
    // HTTP and FTP only; anything else fails honestly instead of being served
    // as HTTP.
    let ftp = match service {
        INTERNET_SERVICE_FTP => true,
        INTERNET_SERVICE_HTTP | 0 => false,
        _ => return finish_false(engine, state, ERROR_INVALID_PARAMETER),
    };
    let server = encoding.read_string(engine, server_va, 1024)?;
    // A zero port means "the service default".
    let default_port = if ftp {
        http_client::DEFAULT_FTP_PORT
    } else {
        http_client::DEFAULT_HTTP_PORT
    };
    let port = if port_raw == 0 {
        default_port
    } else {
        u16::try_from(port_raw & 0xffff).unwrap_or(default_port)
    };
    let user = if user_va == 0 {
        None
    } else {
        Some(encoding.read_string(engine, user_va, 256)?)
    };
    let password = if password_va == 0 {
        None
    } else {
        Some(encoding.read_string(engine, password_va, 256)?)
    };
    // HTTPS is inferred from the port: `InternetConnect` has no flag for it, and
    // 443 is how WinINet itself decides.
    let secure = !ftp && port == http_client::DEFAULT_HTTPS_PORT;
    let handle = {
        let wininet = state.wininet();
        let handle = ConnectionHandle::from(wininet.alloc_handle());
        wininet.connections.insert(
            handle,
            WininetConnection {
                host: server,
                port,
                ftp,
                secure,
                agent,
                proxy: proxy.clone(),
                ftp_target: ftp.then_some(FtpTarget { user, password }),
                ftp_session: None,
            },
        );
        handle
    };
    finish(engine, handle.as_u64())
}

/// `HINTERNET InternetConnectW(HINTERNET hInternet, LPCWSTR lpszServerName,
///                             INTERNET_PORT nServerPort, LPCWSTR lpszUserName,
///                             LPCWSTR lpszPassword, DWORD dwService,
///                             DWORD dwFlags, DWORD_PTR dwContext)`
fn handle_internet_connect_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_internet_connect(ctx, StringEncoding::Wide, "InternetConnectW")
}

/// `HINTERNET InternetConnectA(...)` — ANSI variant.
fn handle_internet_connect_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_internet_connect(ctx, StringEncoding::Ansi, "InternetConnectA")
}

/// Perform one request through the shared client and buffer its response.
///
/// The bytes served by `InternetReadFile` are the raw head followed by the body
/// — the status line stays visible in the data stream (the micro suite scans it
/// for the status code).
fn perform_and_store(request: &mut WininetRequest, body: &[u8]) -> Result<()> {
    let url = http_client::parse_url(&format!(
        "{}://{}:{}{}",
        if request.secure { "https" } else { "http" },
        host_for_url(&request.host),
        request.port,
        request.path
    ))?;
    let spec = http_client::Request {
        verb: request.verb.clone(),
        headers: request.headers.clone(),
        body: body.to_vec(),
    };
    let response = http_client::execute(&url, &spec, &request.proxy)?;
    request.status_code = response.status_code;
    request.status_line = response.status_line;
    let mut data = response.head;
    data.extend_from_slice(&response.body);
    request.data = data;
    request.consumed = 0;
    Ok(())
}

/// Wrap a host in brackets when it is an IPv6 literal, for URL assembly.
fn host_for_url(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    }
}

/// Perform an `ftp://` retrieval for `InternetOpenUrl`.
///
/// No proxy support: routing FTP through an HTTP proxy needs the `USER`/`PASS`
/// exchange tunnelled in a request body, which is a different feature. The
/// connection is direct.
fn perform_ftp_retrieve(request: &mut WininetRequest) -> Result<()> {
    let mut session = FtpSession::connect(&request.host, request.port, None, None)?;
    let body = session.retrieve(&request.path)?;
    request.status_code = 226;
    request.status_line = "FTP 226 Transfer complete".to_owned();
    request.data = body;
    request.consumed = 0;
    Ok(())
}

/// `HINTERNET InternetOpenUrl*` shared body: create a request handle and
/// perform the implicit `GET` (or FTP retrieval) immediately.
fn handle_internet_open_url(
    ctx: &mut HandlerContext<'_>,
    encoding: StringEncoding,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let session_handle = SessionHandle::from(engine.read_rcx()?);
    let url_va = engine.read_rdx()?;
    let headers_va = engine.read_r8()?;
    let _headers_len = engine.read_r9()?;
    let _flags = arg(engine, 4)?;
    let _context = arg(engine, 5)?;
    let (agent, proxy) = {
        let wininet = state.wininet();
        match wininet.sessions.get(&session_handle) {
            Some(session) => (session.agent.clone(), session.proxy.clone()),
            None => return finish_false(engine, state, ERROR_INVALID_HANDLE),
        }
    };
    let url_text = encoding.read_string(engine, url_va, MAX_URL_LEN)?;
    let parsed = match http_client::parse_url(&url_text) {
        Ok(parsed) => parsed,
        Err(err) => {
            tracing::debug!(%url_text, "{api_name} URL parse failed: {err:#}");
            // A scheme this lane cannot speak is a different failure from a
            // malformed URL, and WinINet reports them differently.
            let code = match url_text.split_once("://") {
                Some((scheme, _)) if http_client::Scheme::from_name(scheme).is_none() => {
                    ERROR_INTERNET_UNRECOGNIZED_SCHEME
                }
                Some(_) => ERROR_INTERNET_INVALID_URL,
                None => ERROR_INTERNET_UNRECOGNIZED_SCHEME,
            };
            return finish_false(engine, state, code);
        }
    };
    let headers = encoding.read_header_bytes(engine, headers_va)?;
    let handle = {
        let wininet = state.wininet();
        let handle = RequestHandle::from(wininet.alloc_handle());
        let mut request = WininetRequest::unperformed(
            "GET".to_owned(),
            parsed.path.clone(),
            parsed.host.clone(),
            parsed.port,
        );
        request.secure = parsed.scheme.is_secure();
        request.proxy = proxy.clone();
        request.headers = headers;
        apply_user_agent(&mut request.headers, &agent);
        wininet.requests.insert(handle, request);
        handle
    };
    if parsed.scheme == http_client::Scheme::Ftp {
        let outcome = {
            let wininet = state.wininet();
            match wininet.requests.get_mut(&handle) {
                Some(request) => perform_ftp_retrieve(request),
                None => anyhow::bail!("wininet: request handle vanished"),
            }
        };
        return match outcome {
            Ok(()) => finish(engine, handle.as_u64()),
            Err(err) => finish_perform_failure(engine, state, &err),
        };
    }
    let outcome = {
        let wininet = state.wininet();
        match wininet.requests.get_mut(&handle) {
            Some(request) => perform_and_store(request, &[]),
            None => anyhow::bail!("wininet: request handle vanished"),
        }
    };
    match outcome {
        Ok(()) => finish(engine, handle.as_u64()),
        Err(err) => finish_perform_failure(engine, state, &err),
    }
}

/// `HINTERNET InternetOpenUrlW(HINTERNET hInternet, LPCWSTR lpszUrl,
///                             LPCWSTR lpszHeaders, DWORD dwHeadersLength,
///                             DWORD dwFlags, DWORD_PTR dwContext)`
fn handle_internet_open_url_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_internet_open_url(ctx, StringEncoding::Wide, "InternetOpenUrlW")
}

/// `HINTERNET InternetOpenUrlA(...)` — ANSI variant.
fn handle_internet_open_url_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_internet_open_url(ctx, StringEncoding::Ansi, "InternetOpenUrlA")
}

/// Prepend `User-Agent: <agent>` unless the headers already carry one.
///
/// The agent string from `InternetOpen` is what WinInet sends as the
/// `User-Agent` header; a caller-supplied header wins over it.
fn apply_user_agent(headers: &mut Vec<u8>, agent: &str) {
    if agent.is_empty() || headers_contain_named(headers, "user-agent:") {
        return;
    }
    let mut with_agent =
        Vec::with_capacity(headers.len().saturating_add(agent.len()).saturating_add(24));
    with_agent.extend_from_slice(b"User-Agent: ");
    with_agent.extend_from_slice(agent.as_bytes());
    with_agent.extend_from_slice(b"\r\n");
    with_agent.extend_from_slice(headers);
    *headers = with_agent;
}

/// Whether `headers` already contains a line whose name (the part before
/// `:`) equals `name` (case-insensitive).
fn headers_contain_named(headers: &[u8], name: &str) -> bool {
    String::from_utf8_lossy(headers)
        .split('\n')
        .map(|line| line.trim_end_matches('\r'))
        .any(|line| {
            line.get(..name.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(name))
        })
}

/// `HINTERNET HttpOpenRequest*` shared body.
fn handle_http_open_request(
    ctx: &mut HandlerContext<'_>,
    encoding: StringEncoding,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let conn_handle = ConnectionHandle::from(engine.read_rcx()?);
    let verb_va = engine.read_rdx()?;
    let object_va = engine.read_r8()?;
    let version_va = engine.read_r9()?;
    let _referrer_va = arg(engine, 4)?;
    let _accept_types_va = arg(engine, 5)?;
    let flags = low_u32(arg(engine, 6)?, "HttpOpenRequest flags")?;
    let _context = arg(engine, 7)?;
    let (host, port, mut secure, proxy, agent, is_ftp) = {
        let wininet = state.wininet();
        match wininet.connections.get(&conn_handle) {
            Some(conn) => (
                conn.host.clone(),
                conn.port,
                conn.secure,
                conn.proxy.clone(),
                conn.agent.clone(),
                conn.ftp,
            ),
            None => return finish_false(engine, state, ERROR_INVALID_HANDLE),
        }
    };
    if is_ftp {
        // An FTP connection has no HTTP request objects.
        return finish_false(engine, state, ERROR_INTERNET_INCORRECT_HANDLE_TYPE);
    }
    // `INTERNET_FLAG_SECURE` upgrades the request to TLS. Together with the
    // 443 port inference in `InternetConnect` this covers both ways an app asks
    // for HTTPS.
    secure = secure || (flags & INTERNET_FLAG_SECURE) != 0;
    // A NULL verb defaults to GET (WinInet semantics).
    let verb = if verb_va == 0 {
        "GET".to_owned()
    } else {
        encoding.read_string(engine, verb_va, 64)?
    };
    let path = encoding.read_string(engine, object_va, MAX_URL_LEN)?;
    let version = if version_va == 0 {
        "HTTP/1.1".to_owned()
    } else {
        encoding.read_string(engine, version_va, 32)?
    };
    let handle = {
        let wininet = state.wininet();
        let handle = RequestHandle::from(wininet.alloc_handle());
        let mut request = WininetRequest::unperformed(
            verb,
            if path.is_empty() {
                "/".to_owned()
            } else {
                path
            },
            host,
            port,
        );
        request.secure = secure;
        request.version = version;
        request.proxy = proxy;
        apply_user_agent(&mut request.headers, &agent);
        wininet.requests.insert(handle, request);
        handle
    };
    finish(engine, handle.as_u64())
}

/// `HINTERNET HttpOpenRequestW(HINTERNET hConnect, LPCWSTR lpszVerb,
///                             LPCWSTR lpszObjectName, LPCWSTR lpszVersion,
///                             LPCWSTR lpszReferrer, LPCWSTR *lplpszAcceptTypes,
///                             DWORD dwFlags, DWORD_PTR dwContext)`
fn handle_http_open_request_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_http_open_request(ctx, StringEncoding::Wide)
}

/// `HINTERNET HttpOpenRequestA(...)` — ANSI variant.
fn handle_http_open_request_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_http_open_request(ctx, StringEncoding::Ansi)
}

/// `BOOL HttpSendRequest*` shared body.
///
/// Performs the exchange through the shared client: the send-time headers are
/// merged into the request and `lpOptional` becomes the request body.
fn handle_http_send_request(
    ctx: &mut HandlerContext<'_>,
    encoding: StringEncoding,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let req_handle = RequestHandle::from(engine.read_rcx()?);
    let headers_va = engine.read_rdx()?;
    let _headers_len = engine.read_r8()?;
    let optional_va = engine.read_r9()?;
    let optional_len = low_u32(arg(engine, 4)?, &format!("{api_name} optional length"))?;
    let send_headers = encoding.read_header_bytes(engine, headers_va)?;
    let body_len = usize::try_from(optional_len).context("optional length does not fit usize")?;
    if body_len > http_client::MAX_RESPONSE_BODY {
        return finish_false(engine, state, ERROR_INVALID_PARAMETER);
    }
    let mut body = vec![0_u8; body_len];
    if optional_va != 0 && !body.is_empty() {
        engine.mem_read(optional_va, &mut body)?;
    }
    let outcome = {
        let wininet = state.wininet();
        match wininet.requests.get_mut(&req_handle) {
            Some(request) => {
                request.headers.extend_from_slice(&send_headers);
                perform_and_store(request, &body)
            }
            None => anyhow::bail!("wininet: request handle not found"),
        }
    };
    match outcome {
        Ok(()) => finish(engine, 1),
        Err(err) => finish_perform_failure(engine, state, &err),
    }
}

/// `BOOL HttpSendRequestW(HINTERNET hRequest, LPCWSTR lpszHeaders,
///                        DWORD dwHeadersLength, LPVOID lpOptional,
///                        DWORD dwOptionalLength)`
fn handle_http_send_request_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_http_send_request(ctx, StringEncoding::Wide, "HttpSendRequestW")
}

/// `BOOL HttpSendRequestA(...)` — ANSI variant.
fn handle_http_send_request_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_http_send_request(ctx, StringEncoding::Ansi, "HttpSendRequestA")
}

/// `BOOL InternetReadFile(HINTERNET hFile, LPVOID lpBuffer,
///                        DWORD dwNumberOfBytesToRead,
///                        LPDWORD lpdwNumberOfBytesRead)`
///
/// Serves the buffered response (head + body). Returns TRUE while bytes remain
/// to be served; FALSE once the buffer is exhausted, with the byte count written
/// as zero — the exhaustion contract of this lane.
fn handle_internet_read_file(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let request_handle = RequestHandle::from(engine.read_rcx()?);
    let buffer_va = engine.read_rdx()?;
    let bytes_to_read = low_u32(engine.read_r8()?, "InternetReadFile size")?;
    let bytes_read_va = engine.read_r9()?;
    let outcome: Result<(usize, bool), anyhow::Error> = {
        let wininet = state.wininet();
        match wininet.requests.get_mut(&request_handle) {
            Some(request) => {
                let available = request.data.len().saturating_sub(request.consumed);
                let want = usize::try_from(bytes_to_read).unwrap_or(0).min(available);
                if want > 0 {
                    let end = request.consumed.wrapping_add(want);
                    let slice = request
                        .data
                        .get(request.consumed..end)
                        .context("wininet: read slice out of range")?;
                    engine.mem_write(buffer_va, slice)?;
                    request.consumed = end;
                }
                // TRUE while data remains (a zero-length read is not the
                // end); FALSE only once the buffer is fully consumed.
                Ok((want, available > 0))
            }
            None => anyhow::bail!("wininet: request handle not found"),
        }
    };
    match outcome {
        Ok((copied, more)) => {
            if bytes_read_va != 0 {
                write_u32(engine, bytes_read_va, u32::try_from(copied).unwrap_or(0))?;
            }
            finish(engine, u64::from(more))
        }
        Err(err) => {
            tracing::debug!("InternetReadFile failed: {err:#}");
            finish_false(engine, state, ERROR_INVALID_HANDLE)
        }
    }
}

/// `BOOL InternetWriteFile(HINTERNET hFile, LPCVOID lpBuffer,
///                         DWORD dwNumberOfBytesToWrite,
///                         LPDWORD lpdwNumberOfBytesWritten)`
///
/// Appends to the handle's buffer. For a `FtpOpenFile(GENERIC_WRITE)` handle the
/// accumulated bytes are `STOR`ed when the handle closes — the write-back point
/// real WinInet uses too.
fn handle_internet_write_file(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let request_handle = RequestHandle::from(engine.read_rcx()?);
    let buffer_va = engine.read_rdx()?;
    let to_write = low_u32(engine.read_r8()?, "InternetWriteFile size")?;
    let written_va = engine.read_r9()?;
    let want = usize::try_from(to_write).context("InternetWriteFile size")?;
    if want > http_client::MAX_RESPONSE_BODY {
        return finish_false(engine, state, ERROR_INVALID_PARAMETER);
    }
    let mut bytes = vec![0_u8; want];
    if buffer_va != 0 && want != 0 {
        engine.mem_read(buffer_va, &mut bytes)?;
    }
    let outcome: Result<usize, anyhow::Error> = {
        let wininet = state.wininet();
        match wininet.requests.get_mut(&request_handle) {
            Some(request) => {
                request.data.extend_from_slice(&bytes);
                Ok(bytes.len())
            }
            None => anyhow::bail!("wininet: request handle not found"),
        }
    };
    match outcome {
        Ok(copied) => {
            if written_va != 0 {
                write_u32(engine, written_va, u32::try_from(copied).unwrap_or(0))?;
            }
            finish(engine, 1)
        }
        Err(err) => {
            tracing::debug!("InternetWriteFile failed: {err:#}");
            finish_false(engine, state, ERROR_INVALID_HANDLE)
        }
    }
}

/// `BOOL InternetQueryDataAvailable(HINTERNET hFile, LPDWORD lpdwNumberOfBytesAvailable,
///                                  DWORD dwFlags, DWORD_PTR dwContext)`
fn handle_internet_query_data_available(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let request_handle = RequestHandle::from(engine.read_rcx()?);
    let available_va = engine.read_rdx()?;
    let available = {
        let wininet = state.wininet();
        match wininet.requests.get(&request_handle) {
            Some(request) => request.data.len().saturating_sub(request.consumed),
            None => return finish_false(engine, state, ERROR_INVALID_HANDLE),
        }
    };
    if available_va != 0 {
        write_u32(
            engine,
            available_va,
            u32::try_from(available).unwrap_or(u32::MAX),
        )?;
    }
    finish(engine, 1)
}

/// Whether `option` is a `InternetSetOption` option this lane accepts and
/// ignores. These are the tuning knobs whose effects are not observable in
/// the single-process model (timeouts, buffer sizes, keep alive, …).
fn is_ignored_option(option: u32) -> bool {
    matches!(
        option,
        2  // INTERNET_OPTION_CONNECT_TIMEOUT
        | 5  // INTERNET_OPTION_SEND_TIMEOUT
        | 6  // INTERNET_OPTION_RECEIVE_TIMEOUT
        | 7  // INTERNET_OPTION_DATA_SEND_TIMEOUT
        | 8  // INTERNET_OPTION_DATA_RECEIVE_TIMEOUT
        | 11 // INTERNET_OPTION_CONNECT_RETRIES
        | 31 // INTERNET_OPTION_SECURITY_FLAGS
        | 32 // INTERNET_OPTION_KEEP_CONNECTION
        | 33 // INTERNET_OPTION_DISABLE_COOKIES
        | 37 // INTERNET_OPTION_REFRESH
        | 39 // INTERNET_OPTION_SETTINGS_CHANGED
        | 41 // INTERNET_OPTION_USER_AGENT
        | 43 // INTERNET_OPTION_READ_BUFFER_SIZE
        | 44 // INTERNET_OPTION_WRITE_BUFFER_SIZE
        | 48 // INTERNET_OPTION_HTTP_VERSION
        | 70 // INTERNET_OPTION_DISABLE_AUTODIAL
    )
}

/// `BOOL InternetSetOptionW(HINTERNET hInternet, DWORD dwOption,
///                          LPVOID lpBuffer, DWORD dwBufferLength)`
///
/// Accepts-and-ignores the common tuning options; unknown options fail with
/// `ERROR_INVALID_PARAMETER` instead of faking success. The option values are
/// encoding-independent, so the ANSI variant delegates here.
fn handle_internet_set_option_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _h = ctx.engine.read_rcx()?;
    let option = low_u32(ctx.engine.read_rdx()?, "InternetSetOptionW option")?;
    let _buffer_va = ctx.engine.read_r8()?;
    let _buffer_len = ctx.engine.read_r9()?;
    if is_ignored_option(option) {
        finish(&mut *ctx.engine, 1)
    } else {
        finish_false(&mut *ctx.engine, &mut *ctx.state, ERROR_INVALID_PARAMETER)
    }
}

/// `BOOL InternetSetOptionA(...)` — ANSI variant (same option values).
fn handle_internet_set_option_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_internet_set_option_w(ctx)
}

/// `BOOL InternetGetConnectedState(LPDWORD lpdwFlags, DWORD dwReserved)`
///
/// Reports a LAN connection (this lane reaches the network directly).
fn handle_internet_get_connected_state(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let flags_va = engine.read_rcx()?;
    let _reserved = engine.read_rdx()?;
    if flags_va != 0 {
        write_u32(engine, flags_va, INTERNET_CONNECTION_LAN)?;
    }
    finish(engine, 1)
}

/// `BOOL InternetQueryOptionW(HINTERNET hInternet, DWORD dwOption,
///                            LPVOID lpBuffer, LPDWORD lpdwBufferLength)`
///
/// Always fails with `ERROR_INVALID_PARAMETER` — no option data is faked.
fn handle_internet_query_option_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _h = ctx.engine.read_rcx()?;
    let _option = ctx.engine.read_rdx()?;
    let _buffer_va = ctx.engine.read_r8()?;
    let _buffer_len_va = ctx.engine.read_r9()?;
    finish_false(&mut *ctx.engine, &mut *ctx.state, ERROR_INVALID_PARAMETER)
}

/// `BOOL InternetQueryOptionA(...)` — ANSI variant.
fn handle_internet_query_option_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_internet_query_option_w(ctx)
}

/// Run one FTP verb against the connection's control session.
///
/// The session lives on the connection handle, opened on the first verb, so a
/// caller that opens a connection and never uses it never dials out — and one
/// that runs ten verbs pays for one login.
fn with_ftp_session<T>(
    state: &mut WinApiState,
    connection: ConnectionHandle,
    verb: impl FnOnce(&mut FtpSession) -> Result<T>,
) -> std::result::Result<T, u32> {
    let wininet = state.wininet();
    let Some(conn) = wininet.connections.get_mut(&connection) else {
        return Err(ERROR_INVALID_HANDLE);
    };
    if !conn.ftp {
        return Err(ERROR_INTERNET_INCORRECT_HANDLE_TYPE);
    }
    let session = match conn.session() {
        Ok(session) => session,
        Err(err) => {
            tracing::debug!("wininet FTP connect failed: {err:#}");
            return Err(ERROR_INTERNET_CANNOT_CONNECT);
        }
    };
    verb(session).map_err(|err| {
        tracing::debug!("wininet FTP verb failed: {err:#}");
        perform_error_code(&err)
    })
}

/// Shared body of the `Ftp*` verbs that take one path string.
fn ftp_path_verb(
    ctx: &mut HandlerContext<'_>,
    encoding: StringEncoding,
    verb_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let connection = ConnectionHandle::from(engine.read_rcx()?);
    let path_va = engine.read_rdx()?;
    let path = encoding.read_string(engine, path_va, MAX_URL_LEN)?;
    let outcome = with_ftp_session(state, connection, |session| match verb_name {
        "RMD" => session.remove_directory(&path),
        "DELE" => session.remove_file(&path),
        "CWD" => session.change_directory(&path),
        _ => session.make_directory(&path),
    });
    match outcome {
        Ok(()) => finish(engine, 1),
        Err(code) => finish_false(engine, state, code),
    }
}

/// `BOOL FtpSetCurrentDirectoryW(HINTERNET hConnect, LPCWSTR lpszDirectory)`
fn handle_ftp_set_current_directory_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ftp_path_verb(ctx, StringEncoding::Wide, "CWD")
}

/// `BOOL FtpSetCurrentDirectoryA(...)` — ANSI variant.
fn handle_ftp_set_current_directory_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ftp_path_verb(ctx, StringEncoding::Ansi, "CWD")
}

/// `BOOL FtpCreateDirectoryW(HINTERNET hConnect, LPCWSTR lpszDirectory)`
fn handle_ftp_create_directory_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ftp_path_verb(ctx, StringEncoding::Wide, "MKD")
}

/// `BOOL FtpCreateDirectoryA(...)` — ANSI variant.
fn handle_ftp_create_directory_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ftp_path_verb(ctx, StringEncoding::Ansi, "MKD")
}

/// `BOOL FtpRemoveDirectoryW(HINTERNET hConnect, LPCWSTR lpszDirectory)`
fn handle_ftp_remove_directory_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ftp_path_verb(ctx, StringEncoding::Wide, "RMD")
}

/// `BOOL FtpRemoveDirectoryA(...)` — ANSI variant.
fn handle_ftp_remove_directory_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ftp_path_verb(ctx, StringEncoding::Ansi, "RMD")
}

/// `BOOL FtpDeleteFileW(HINTERNET hConnect, LPCWSTR lpszFileName)`
fn handle_ftp_delete_file_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ftp_path_verb(ctx, StringEncoding::Wide, "DELE")
}

/// `BOOL FtpDeleteFileA(...)` — ANSI variant.
fn handle_ftp_delete_file_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ftp_path_verb(ctx, StringEncoding::Ansi, "DELE")
}

/// `BOOL FtpGetCurrentDirectory*` shared body: `PWD` into the caller's buffer.
fn handle_ftp_get_current_directory(
    ctx: &mut HandlerContext<'_>,
    encoding: StringEncoding,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let connection = ConnectionHandle::from(engine.read_rcx()?);
    let buffer_va = engine.read_rdx()?;
    let length_va = engine.read_r8()?;
    let capacity = if length_va == 0 {
        MAX_URL_LEN as u64
    } else {
        u64::from(crate::guest_memory::read_u32(engine, length_va)?)
    };
    if buffer_va == 0 || capacity == 0 {
        return finish_false(engine, state, ERROR_INVALID_PARAMETER);
    }
    let outcome = with_ftp_session(state, connection, |session| session.working_directory());
    match outcome {
        Ok(directory) => {
            let written = encoding.write_string(engine, buffer_va, capacity, &directory)?;
            if length_va != 0 {
                write_u32(
                    engine,
                    length_va,
                    u32::try_from(written).unwrap_or(u32::MAX),
                )?;
            }
            finish(engine, 1)
        }
        Err(code) => finish_false(engine, state, code),
    }
}

/// `BOOL FtpGetCurrentDirectoryW(HINTERNET hConnect, LPWSTR lpszCurrentDirectory,
///                               LPDWORD lpdwCurrentDirectory)`
fn handle_ftp_get_current_directory_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_ftp_get_current_directory(ctx, StringEncoding::Wide)
}

/// `BOOL FtpGetCurrentDirectoryA(...)` — ANSI variant.
fn handle_ftp_get_current_directory_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_ftp_get_current_directory(ctx, StringEncoding::Ansi)
}

/// `BOOL FtpRenameFile*` shared body: `RNFR` + `RNTO`.
fn handle_ftp_rename_file(
    ctx: &mut HandlerContext<'_>,
    encoding: StringEncoding,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let connection = ConnectionHandle::from(engine.read_rcx()?);
    let from_va = engine.read_rdx()?;
    let to_va = engine.read_r8()?;
    let from = encoding.read_string(engine, from_va, MAX_URL_LEN)?;
    let to = encoding.read_string(engine, to_va, MAX_URL_LEN)?;
    let outcome = with_ftp_session(state, connection, |session| session.rename(&from, &to));
    match outcome {
        Ok(()) => finish(engine, 1),
        Err(code) => finish_false(engine, state, code),
    }
}

/// `BOOL FtpRenameFileW(HINTERNET hConnect, LPCWSTR lpszExisting, LPCWSTR lpszNew)`
fn handle_ftp_rename_file_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_ftp_rename_file(ctx, StringEncoding::Wide)
}

/// `BOOL FtpRenameFileA(...)` — ANSI variant.
fn handle_ftp_rename_file_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_ftp_rename_file(ctx, StringEncoding::Ansi)
}

/// `DWORD FtpGetFileSize(HINTERNET hFile, LPDWORD lpdwFileSizeHigh)`
///
/// The low 32 bits of the buffered file's size; `INVALID_FILE_SIZE` only when
/// the handle is unknown.
fn handle_ftp_get_file_size(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let request_handle = RequestHandle::from(engine.read_rcx()?);
    let size_high_va = engine.read_rdx()?;
    let size = {
        let wininet = state.wininet();
        match wininet.requests.get(&request_handle) {
            Some(request) => request.data.len(),
            None => return finish_false(engine, state, ERROR_INVALID_HANDLE),
        }
    };
    let size = u32::try_from(size).unwrap_or(u32::MAX);
    if size_high_va != 0 {
        write_u32(engine, size_high_va, 0)?;
    }
    finish(engine, u64::from(size))
}

/// `BOOL FtpCommand*` shared body: one raw control-channel command.
fn handle_ftp_command(
    ctx: &mut HandlerContext<'_>,
    encoding: StringEncoding,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let connection = ConnectionHandle::from(engine.read_rcx()?);
    let _expect_response = engine.read_rdx()?;
    let _flags = engine.read_r8()?;
    let command_va = engine.read_r9()?;
    let _context = arg(engine, 4)?;
    let response_va = arg(engine, 5)?;
    let command = encoding.read_string(engine, command_va, MAX_URL_LEN)?;
    let outcome = with_ftp_session(state, connection, |session| session.raw_command(&command));
    match outcome {
        Ok(reply) => {
            // A caller that asked for the reply text gets it; the code is only
            // reported through the boolean, which is the WinINet contract.
            if response_va != 0 {
                // The reply text is best-effort: a caller that supplied a
                // buffer gets it truncated to that buffer, and the boolean
                // below is what the API contract reports.
                let _written = encoding.write_string(
                    engine,
                    response_va,
                    u64::try_from(MAX_URL_LEN).unwrap_or(0),
                    &reply.text,
                )?;
            }
            finish(engine, u64::from(reply.code / 100 == 2))
        }
        Err(code) => finish_false(engine, state, code),
    }
}

/// `BOOL FtpCommandW(HINTERNET hConnect, BOOL fExpectResponse, DWORD dwFlags,
///                   LPCWSTR lpszCommand, DWORD_PTR dwContext, HINTERNET *phFtpCommand)`
fn handle_ftp_command_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_ftp_command(ctx, StringEncoding::Wide)
}

/// `BOOL FtpCommandA(...)` — ANSI variant.
fn handle_ftp_command_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_ftp_command(ctx, StringEncoding::Ansi)
}

/// `HINTERNET FtpOpenFile*` shared body.
///
/// `GENERIC_READ` retrieves the file immediately, so
/// `InternetReadFile`/`InternetQueryDataAvailable` serve it. `GENERIC_WRITE`
/// returns an empty buffer that `InternetWriteFile` fills and
/// `InternetCloseHandle` uploads with `STOR`.
fn handle_ftp_open_file(
    ctx: &mut HandlerContext<'_>,
    encoding: StringEncoding,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let connection = ConnectionHandle::from(engine.read_rcx()?);
    let file_va = engine.read_rdx()?;
    let access = low_u32(engine.read_r8()?, "FtpOpenFile access")?;
    let _flags = engine.read_r9()?;
    let _context = arg(engine, 4)?;
    let path = encoding.read_string(engine, file_va, MAX_URL_LEN)?;
    if path.is_empty() {
        return finish_false(engine, state, ERROR_INVALID_PARAMETER);
    }
    let writing = (access & GENERIC_READ) == 0;
    // The connection's shape is copied out before the handle table is touched:
    // allocating the request needs the table mutably.
    let (host, port, is_ftp) = {
        let wininet = state.wininet();
        match wininet.connections.get(&connection) {
            Some(conn) => (conn.host.clone(), conn.port, conn.ftp),
            None => return finish_false(engine, state, ERROR_INVALID_HANDLE),
        }
    };
    if !is_ftp {
        return finish_false(engine, state, ERROR_INTERNET_INCORRECT_HANDLE_TYPE);
    }
    let handle = {
        let wininet = state.wininet();
        let handle = RequestHandle::from(wininet.alloc_handle());
        let mut request = WininetRequest::unperformed("RETR".to_owned(), path.clone(), host, port);
        request.upload = writing.then(|| (connection, path.clone()));
        wininet.requests.insert(handle, request);
        handle
    };
    if writing {
        // Nothing to fetch: the buffer fills as the guest writes.
        return finish(engine, handle.as_u64());
    }
    let outcome = with_ftp_session(state, connection, |session| session.retrieve(&path));
    match outcome {
        Ok(body) => {
            let wininet = state.wininet();
            if let Some(request) = wininet.requests.get_mut(&handle) {
                request.status_code = 226;
                request.status_line = "FTP 226 Transfer complete".to_owned();
                request.data = body;
                request.consumed = 0;
            }
            finish(engine, handle.as_u64())
        }
        Err(code) => {
            let wininet = state.wininet();
            wininet.requests.remove(&handle);
            finish_false(engine, state, code)
        }
    }
}

/// `HINTERNET FtpOpenFileW(HINTERNET hConnect, LPCWSTR lpszFileName, DWORD dwAccess,
///                         DWORD dwFlags, DWORD_PTR dwContext)`
fn handle_ftp_open_file_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_ftp_open_file(ctx, StringEncoding::Wide)
}

/// `HINTERNET FtpOpenFileA(...)` — ANSI variant.
fn handle_ftp_open_file_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_ftp_open_file(ctx, StringEncoding::Ansi)
}

/// Shared body of `FtpGetFileW/A`: `RETR` the remote file into a guest file.
///
/// `fFailIfExists` is checked before the transfer, so a refused call never
/// touches the network. `dwFlagsAndAttributes` and `dwFlags` (transfer type,
/// caching) are accepted: the transfer is always binary.
fn handle_ftp_get_file(
    ctx: &mut HandlerContext<'_>,
    encoding: StringEncoding,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let connection = ConnectionHandle::from(engine.read_rcx()?);
    let remote_va = engine.read_rdx()?;
    let local_va = engine.read_r8()?;
    let fail_if_exists = low_u32(engine.read_r9()?, "FtpGetFile fFailIfExists")? != 0;
    let remote = encoding.read_string(engine, remote_va, MAX_URL_LEN)?;
    let local = encoding.read_string(engine, local_va, MAX_URL_LEN)?;
    if remote.is_empty() || local.is_empty() {
        return finish_false(engine, state, ERROR_INVALID_PARAMETER);
    }
    state.file_io.sync_volumes();
    let full_local = resolve_full_windows_path(&state.file_io.cwd_utf8(), &local);
    if fail_if_exists && guest_path_exists(state, &full_local) {
        return finish_false(engine, state, ERROR_FILE_EXISTS);
    }
    match with_ftp_session(state, connection, |session| session.retrieve(&remote)) {
        Ok(body) => {
            if write_guest_file_bytes(state, full_local, body) {
                state.process.last_error = 0;
                finish(engine, 1)
            } else {
                finish_false(engine, state, ERROR_PATH_NOT_FOUND)
            }
        }
        Err(code) => finish_false(engine, state, code),
    }
}

/// `BOOL FtpGetFileW(HINTERNET hConnect, LPCWSTR lpszRemoteFile, LPCWSTR lpszNewFile,
///                   BOOL fFailIfExists, DWORD dwFlagsAndAttributes, DWORD dwFlags,
///                   DWORD_PTR dwContext)`
fn handle_ftp_get_file_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_ftp_get_file(ctx, StringEncoding::Wide)
}

/// `BOOL FtpGetFileA(...)` — ANSI variant.
fn handle_ftp_get_file_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_ftp_get_file(ctx, StringEncoding::Ansi)
}

/// Shared body of `FtpPutFileW/A`: `STOR` a guest file to the server.
///
/// The local file resolves exactly as `CreateFile` would see it (main module,
/// host mounts, virtual files, bottle volumes). `dwFlags` is accepted: the
/// transfer is always binary.
fn handle_ftp_put_file(
    ctx: &mut HandlerContext<'_>,
    encoding: StringEncoding,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let connection = ConnectionHandle::from(engine.read_rcx()?);
    let local_va = engine.read_rdx()?;
    let remote_va = engine.read_r8()?;
    let local = encoding.read_string(engine, local_va, MAX_URL_LEN)?;
    let remote = encoding.read_string(engine, remote_va, MAX_URL_LEN)?;
    if remote.is_empty() || local.is_empty() {
        return finish_false(engine, state, ERROR_INVALID_PARAMETER);
    }
    state.file_io.sync_volumes();
    let full_local = resolve_full_windows_path(&state.file_io.cwd_utf8(), &local);
    let Ok(bytes) = resolve_guest_file_bytes(state, &full_local) else {
        return finish_false(engine, state, ERROR_FILE_NOT_FOUND);
    };
    match with_ftp_session(state, connection, |session| session.store(&remote, &bytes)) {
        Ok(()) => {
            state.process.last_error = 0;
            finish(engine, 1)
        }
        Err(code) => finish_false(engine, state, code),
    }
}

/// `BOOL FtpPutFileW(HINTERNET hConnect, LPCWSTR lpszLocalFile, LPCWSTR lpszNewRemoteFile,
///                   DWORD dwFlags, DWORD_PTR dwContext)`
fn handle_ftp_put_file_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_ftp_put_file(ctx, StringEncoding::Wide)
}

/// `BOOL FtpPutFileA(...)` — ANSI variant.
fn handle_ftp_put_file_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_ftp_put_file(ctx, StringEncoding::Ansi)
}

/// `BOOL HttpAddRequestHeaders{W,A}(HINTERNET hRequest, LPCTSTR lpszHeaders, DWORD dwHeadersLength, DWORD dwModifiers)`.
fn handle_http_add_request_headers(
    ctx: &mut HandlerContext<'_>,
    encoding: StringEncoding,
) -> Result<WinApiHandlerResult> {
    let handle = RequestHandle::from(ctx.engine.read_rcx()?);
    let headers_va = ctx.engine.read_rdx()?;
    let _len = ctx.engine.read_r8()?;
    let _modifiers = ctx.engine.read_r9()?;
    if headers_va == 0 {
        return finish_false(&mut *ctx.engine, ctx.state, ERROR_INVALID_PARAMETER);
    }
    let text = encoding.read_string(&mut *ctx.engine, headers_va, 4096)?;
    let Some(req) = ctx.state.wininet().requests.get_mut(&handle) else {
        return finish_false(&mut *ctx.engine, ctx.state, ERROR_INVALID_HANDLE);
    };
    req.headers.extend_from_slice(text.as_bytes());
    if !text.ends_with("\r\n") {
        req.headers.extend_from_slice(b"\r\n");
    }
    ctx.state.process.last_error = 0;
    finish(&mut *ctx.engine, 1)
}

fn handle_http_add_request_headers_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_http_add_request_headers(ctx, StringEncoding::Wide)
}

fn handle_http_add_request_headers_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_http_add_request_headers(ctx, StringEncoding::Ansi)
}

/// `BOOL HttpQueryInfo{W,A}(HINTERNET hRequest, DWORD dwInfoLevel, LPVOID lpBuffer, LPDWORD lpdwBufferLength, LPDWORD lpdwIndex)`.
fn handle_http_query_info(
    ctx: &mut HandlerContext<'_>,
    encoding: StringEncoding,
) -> Result<WinApiHandlerResult> {
    const HTTP_QUERY_CONTENT_LENGTH: u32 = 5;
    const HTTP_QUERY_STATUS_CODE: u32 = 19;
    const HTTP_QUERY_STATUS_TEXT: u32 = 20;
    const HTTP_QUERY_RAW_HEADERS_CRLF: u32 = 22;
    const HTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    const ERROR_HTTP_HEADER_NOT_FOUND: u32 = 12150;

    let handle = RequestHandle::from(ctx.engine.read_rcx()?);
    let info_level = u32::try_from(ctx.engine.read_rdx()? & 0xFFFF_FFFF).unwrap_or(0);
    let buf_va = ctx.engine.read_r8()?;
    let len_va = ctx.engine.read_r9()?;
    if len_va == 0 {
        return finish_false(&mut *ctx.engine, ctx.state, ERROR_INVALID_PARAMETER);
    }
    let Some(req) = ctx.state.wininet().requests.get(&handle) else {
        return finish_false(&mut *ctx.engine, ctx.state, ERROR_INVALID_HANDLE);
    };
    let status_code = req.status_code;
    let status_line = req.status_line.clone();
    let body_len = req.data.len();

    let as_number = (info_level & HTTP_QUERY_FLAG_NUMBER) != 0;
    let base_level = info_level & 0xFFFF;
    let cap = crate::guest_memory::read_u32(&mut *ctx.engine, len_va)?;

    if as_number {
        let num = match base_level {
            HTTP_QUERY_STATUS_CODE => u32::from(status_code),
            HTTP_QUERY_CONTENT_LENGTH => u32::try_from(body_len).unwrap_or(u32::MAX),
            _ => return finish_false(&mut *ctx.engine, ctx.state, ERROR_HTTP_HEADER_NOT_FOUND),
        };
        if buf_va == 0 || cap < 4 {
            crate::guest_memory::write_u32(&mut *ctx.engine, len_va, 4)?;
            return finish_false(&mut *ctx.engine, ctx.state, ERROR_INSUFFICIENT_BUFFER);
        }
        crate::guest_memory::write_u32(&mut *ctx.engine, buf_va, num)?;
        crate::guest_memory::write_u32(&mut *ctx.engine, len_va, 4)?;
        ctx.state.process.last_error = 0;
        return finish(&mut *ctx.engine, 1);
    }

    let text = match base_level {
        HTTP_QUERY_STATUS_CODE => status_code.to_string(),
        HTTP_QUERY_STATUS_TEXT => status_line,
        HTTP_QUERY_CONTENT_LENGTH => body_len.to_string(),
        HTTP_QUERY_RAW_HEADERS_CRLF => format!("{status_line}\r\n\r\n"),
        _ => return finish_false(&mut *ctx.engine, ctx.state, ERROR_HTTP_HEADER_NOT_FOUND),
    };
    let bytes: Vec<u8> = match encoding {
        StringEncoding::Wide => text
            .encode_utf16()
            .chain(std::iter::once(0))
            .flat_map(u16::to_le_bytes)
            .collect(),
        StringEncoding::Ansi => text
            .as_bytes()
            .iter()
            .copied()
            .chain(std::iter::once(0))
            .collect(),
    };
    let needed = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
    if buf_va == 0 || cap < needed {
        crate::guest_memory::write_u32(&mut *ctx.engine, len_va, needed)?;
        return finish_false(&mut *ctx.engine, ctx.state, ERROR_INSUFFICIENT_BUFFER);
    }
    ctx.engine.mem_write(buf_va, &bytes)?;
    let nul_bytes = match encoding {
        StringEncoding::Wide => 2_u32,
        StringEncoding::Ansi => 1_u32,
    };
    crate::guest_memory::write_u32(&mut *ctx.engine, len_va, needed.saturating_sub(nul_bytes))?;
    ctx.state.process.last_error = 0;
    finish(&mut *ctx.engine, 1)
}

fn handle_http_query_info_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_http_query_info(ctx, StringEncoding::Wide)
}

fn handle_http_query_info_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_http_query_info(ctx, StringEncoding::Ansi)
}

/// `BOOL InternetCrackUrl{W,A}(LPCTSTR lpszUrl, DWORD dwUrlLength, DWORD dwFlags, LPURL_COMPONENTS lpUrlComponents)`.
fn handle_internet_crack_url(
    ctx: &mut HandlerContext<'_>,
    encoding: StringEncoding,
) -> Result<WinApiHandlerResult> {
    let url_va = ctx.engine.read_rcx()?;
    let _url_len = ctx.engine.read_rdx()?;
    let _flags = ctx.engine.read_r8()?;
    let comp_va = ctx.engine.read_r9()?;
    if url_va == 0 || comp_va == 0 {
        return finish_false(&mut *ctx.engine, ctx.state, ERROR_INVALID_PARAMETER);
    }
    let url = encoding.read_string(&mut *ctx.engine, url_va, 4096)?;
    let Some((scheme, rest)) = url.split_once("://") else {
        return finish_false(&mut *ctx.engine, ctx.state, ERROR_INTERNET_INVALID_URL);
    };
    let n_scheme: u32 = if scheme.eq_ignore_ascii_case("https") {
        4 // INTERNET_SCHEME_HTTPS
    } else if scheme.eq_ignore_ascii_case("http") {
        3 // INTERNET_SCHEME_HTTP
    } else if scheme.eq_ignore_ascii_case("ftp") {
        1 // INTERNET_SCHEME_FTP
    } else {
        0
    };
    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => rest.split_at_checked(idx).unwrap_or((rest, "/")),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => match p.parse::<u16>() {
            Ok(port) => (h, port),
            Err(_) => (authority, if n_scheme == 4 { 443 } else { 80 }),
        },
        None => (authority, if n_scheme == 4 { 443 } else { 80 }),
    };
    let (url_path, extra_info) = match path_and_query.find(['?', '#']) {
        Some(idx) => path_and_query
            .split_at_checked(idx)
            .unwrap_or((path_and_query, "")),
        None => (path_and_query, ""),
    };

    // URL_COMPONENTS x64 layout (104 bytes):
    // +0x00 dwStructSize (u32), +0x08 lpszScheme (u64), +0x10 dwSchemeLength (u32),
    // +0x14 nScheme (u32), +0x18 lpszHostName (u64), +0x20 dwHostNameLength (u32),
    // +0x24 nPort (u16), +0x28 lpszUserName (u64), +0x30 dwUserNameLength (u32),
    // +0x38 lpszPassword (u64), +0x40 dwPasswordLength (u32),
    // +0x48 lpszUrlPath (u64), +0x50 dwUrlPathLength (u32),
    // +0x58 lpszExtraInfo (u64), +0x60 dwExtraInfoLength (u32).
    crate::guest_memory::write_u32(&mut *ctx.engine, comp_va.saturating_add(0x14), n_scheme)?;
    crate::guest_memory::write_u16(&mut *ctx.engine, comp_va.saturating_add(0x24), port)?;

    let write_part = |engine: &mut dyn wie_cpu::CpuEngine,
                      ptr_off: u64,
                      len_off: u64,
                      val: &str|
     -> Result<()> {
        let buf = crate::guest_memory::read_u64(engine, comp_va.saturating_add(ptr_off))?;
        let cap = crate::guest_memory::read_u32(engine, comp_va.saturating_add(len_off))?;
        if buf != 0 && cap > 0 {
            let max_chars = usize::try_from(cap.saturating_sub(1)).unwrap_or(0);
            match encoding {
                StringEncoding::Wide => {
                    let units: Vec<u16> = val.encode_utf16().take(max_chars).collect();
                    let mut bytes = Vec::with_capacity((units.len() + 1) * 2);
                    for u in &units {
                        bytes.extend_from_slice(&u.to_le_bytes());
                    }
                    bytes.extend_from_slice(&0u16.to_le_bytes());
                    engine.mem_write(buf, &bytes)?;
                    crate::guest_memory::write_u32(
                        engine,
                        comp_va.saturating_add(len_off),
                        u32::try_from(units.len()).unwrap_or(0),
                    )?;
                }
                StringEncoding::Ansi => {
                    let slice = val
                        .as_bytes()
                        .get(..val.len().min(max_chars))
                        .unwrap_or(&[]);
                    let mut bytes = Vec::with_capacity(slice.len() + 1);
                    bytes.extend_from_slice(slice);
                    bytes.push(0);
                    engine.mem_write(buf, &bytes)?;
                    crate::guest_memory::write_u32(
                        engine,
                        comp_va.saturating_add(len_off),
                        u32::try_from(slice.len()).unwrap_or(0),
                    )?;
                }
            }
        }
        Ok(())
    };

    write_part(&mut *ctx.engine, 0x08, 0x10, scheme)?;
    write_part(&mut *ctx.engine, 0x18, 0x20, host)?;
    write_part(&mut *ctx.engine, 0x48, 0x50, url_path)?;
    write_part(&mut *ctx.engine, 0x58, 0x60, extra_info)?;
    ctx.state.process.last_error = 0;
    finish(&mut *ctx.engine, 1)
}

fn handle_internet_crack_url_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_internet_crack_url(ctx, StringEncoding::Wide)
}

fn handle_internet_crack_url_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_internet_crack_url(ctx, StringEncoding::Ansi)
}

/// `INTERNET_STATUS_CALLBACK InternetSetStatusCallback{W,A}(...)`: no previous callback.
fn handle_internet_set_status_callback(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    finish(&mut *ctx.engine, 0)
}

#[cfg(test)]
mod tests {
    //! `wininet.dll` handler tests: the HTTP round trip against a canned
    //! loopback server (including redirects and chunked bodies), the handle
    //! failures, and the exhaustion contract of `InternetReadFile`.
    #![allow(clippy::expect_used)]

    use wie_cpu::{CpuEngine, IcedCpu};

    use super::*;
    use crate::test_support::{local_http_server, test_engine, test_state};

    /// Guest scratch for a wide string argument.
    const WIDE: u64 = 0x8_0000;
    /// Guest scratch for a second wide string (the URL, say).
    const WIDE_ALT: u64 = 0x8_1000;
    /// Guest scratch for an I/O buffer or a length cell.
    const BUFFER: u64 = 0x8_2000;

    /// Dispatch one `wininet.dll` export through the real table.
    fn dispatch(engine: &mut IcedCpu, state: &mut WinApiState, name: &str) -> u64 {
        let mut ctx = HandlerContext::new(engine, crate::test_support::test_environment(), state);
        dispatch_wininet(&mut ctx, name)
            .expect("dispatch must succeed")
            .expect("export must be implemented")
            .return_value
    }

    /// Set the four register arguments for the next dispatch.
    fn write_args(engine: &mut IcedCpu, args: [u64; 4]) {
        drop(engine.write_rcx(args[0]));
        drop(engine.write_rdx(args[1]));
        drop(engine.write_r8(args[2]));
        drop(engine.write_r9(args[3]));
    }

    /// Write the Win64 arguments from index 4 up into the shadow space.
    fn write_stack_args(engine: &mut IcedCpu, extra: &[u64]) {
        let rsp = engine.read_rsp().expect("rsp for stack arguments");
        for (offset, value) in extra.iter().enumerate() {
            let slot = 0x28 + u64::try_from(offset).expect("slot index") * 8;
            drop(crate::guest_memory::write_u64(
                engine,
                rsp.wrapping_add(slot),
                *value,
            ));
        }
    }

    /// Write a NUL-terminated UTF-16 string into guest memory.
    fn write_wide(engine: &mut IcedCpu, va: u64, text: &str) {
        let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let mut bytes = Vec::with_capacity(units.len() * 2);
        for unit in units {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        engine.mem_write(va, &bytes).expect("write wide string");
    }

    /// `InternetOpenW` with a direct connection (never the host's proxy).
    fn open_session(engine: &mut IcedCpu, state: &mut WinApiState) -> u64 {
        write_wide(engine, WIDE, "wie-test-agent");
        write_args(engine, [WIDE, u64::from(INTERNET_OPEN_TYPE_DIRECT), 0, 0]);
        let session = dispatch(engine, state, "internetopenw");
        assert_ne!(session, 0, "InternetOpen must yield a handle");
        session
    }

    /// `InternetConnectW(session, "127.0.0.1", port, NULL, NULL, HTTP, 0, 0)`.
    fn connect_http(engine: &mut IcedCpu, state: &mut WinApiState, session: u64, port: u16) -> u64 {
        write_wide(engine, WIDE_ALT, "127.0.0.1");
        write_args(engine, [session, WIDE_ALT, u64::from(port), 0]);
        write_stack_args(engine, &[0, u64::from(INTERNET_SERVICE_HTTP), 0, 0]);
        let connection = dispatch(engine, state, "internetconnectw");
        assert_ne!(connection, 0, "InternetConnect must yield a handle");
        connection
    }

    /// Drain a request handle with `InternetReadFile` into a byte vector.
    fn read_all(engine: &mut IcedCpu, state: &mut WinApiState, request: u64) -> Vec<u8> {
        let mut collected = Vec::new();
        loop {
            drop(crate::guest_memory::write_u32(engine, BUFFER + 4096, 0));
            write_args(engine, [request, BUFFER, 4096, BUFFER + 4096]);
            let more = dispatch(engine, state, "internetreadfile");
            let copied = crate::guest_memory::read_u32(engine, BUFFER + 4096).expect("bytes read");
            if copied > 0 {
                let mut chunk = vec![0_u8; usize::try_from(copied).expect("count")];
                engine.mem_read(BUFFER, &mut chunk).expect("read buffer");
                collected.extend_from_slice(&chunk);
            }
            if more == 0 {
                return collected;
            }
        }
    }

    #[test]
    fn test_internet_open_url_follows_a_redirect() {
        let (port, server) = local_http_server(vec![
            b"HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\n\r\n".to_vec(),
            b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\ndone".to_vec(),
        ]);
        let mut engine = test_engine();
        let mut state = test_state();
        let session = open_session(&mut engine, &mut state);
        write_wide(
            &mut engine,
            WIDE_ALT,
            &format!("http://127.0.0.1:{port}/start"),
        );
        write_args(&mut engine, [session, WIDE_ALT, 0, 0]);
        write_stack_args(&mut engine, &[0, 0]);
        let request = dispatch(&mut engine, &mut state, "internetopenurlw");
        assert_ne!(request, 0, "InternetOpenUrl must yield a request handle");

        let data = read_all(&mut engine, &mut state, request);
        let text = String::from_utf8_lossy(&data);
        assert!(
            text.contains("200 OK"),
            "the terminal status line is what the guest sees: {text:?}"
        );
        assert!(
            text.contains("done"),
            "the redirect target's body: {text:?}"
        );

        let heads = server.join().expect("fixture thread");
        assert_eq!(heads.len(), 2, "one hop plus the redirect target");
        let first = heads.first().expect("first request");
        assert!(
            first.starts_with("GET /start HTTP/1.1"),
            "first request: {first:?}"
        );
        let second = heads.get(1).expect("second request");
        assert!(
            second.starts_with("GET /final HTTP/1.1"),
            "the redirect is followed to its Location: {second:?}"
        );
        assert!(
            second.contains("Host: 127.0.0.1"),
            "the Host header is derived from the URL: {second:?}"
        );
    }

    #[test]
    fn test_http_send_request_decodes_a_chunked_body() {
        let (port, server) = local_http_server(vec![
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nabcd\r\n2\r\nef\r\n0\r\n\r\n"
                .to_vec(),
        ]);
        let mut engine = test_engine();
        let mut state = test_state();
        let session = open_session(&mut engine, &mut state);
        let connection = connect_http(&mut engine, &mut state, session, port);
        write_wide(&mut engine, WIDE, "GET");
        write_wide(&mut engine, WIDE_ALT, "/chunked");
        write_args(&mut engine, [connection, WIDE, WIDE_ALT, 0]);
        write_stack_args(&mut engine, &[0, 0, 0, 0]);
        let request = dispatch(&mut engine, &mut state, "httpopenrequestw");
        assert_ne!(request, 0, "HttpOpenRequest must yield a handle");

        write_args(&mut engine, [request, 0, 0, 0]);
        write_stack_args(&mut engine, &[0]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "httpsendrequestw"),
            1,
            "HttpSendRequest must succeed"
        );
        let data = read_all(&mut engine, &mut state, request);
        let text = String::from_utf8_lossy(&data);
        assert!(text.contains("200 OK"), "status line kept in the stream");
        assert!(
            text.contains("abcdef"),
            "the chunk payload is decoded and concatenated: {text:?}"
        );
        assert!(
            text.ends_with("abcdef"),
            "the decoded body is the tail of the stream: {text:?}"
        );
        assert!(
            !text.contains("\r\n4\r\nabcd"),
            "no chunk framing survives into the body: {text:?}"
        );
        drop(server.join().expect("fixture thread"));
    }

    #[test]
    fn test_internet_open_url_rejects_an_unsupported_scheme() {
        let mut engine = test_engine();
        let mut state = test_state();
        let session = open_session(&mut engine, &mut state);
        write_wide(&mut engine, WIDE_ALT, "gopher://example.com/1");
        write_args(&mut engine, [session, WIDE_ALT, 0, 0]);
        write_stack_args(&mut engine, &[0, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "internetopenurlw"), 0);
        assert_eq!(
            state.process.last_error, ERROR_INTERNET_UNRECOGNIZED_SCHEME,
            "an unsupported scheme is not a malformed URL"
        );
    }

    #[test]
    fn test_internet_open_url_rejects_an_unreachable_host() {
        let mut engine = test_engine();
        let mut state = test_state();
        let session = open_session(&mut engine, &mut state);
        // Port 1 on loopback: nothing listens, and the connect is refused.
        write_wide(&mut engine, WIDE_ALT, "http://127.0.0.1:1/");
        write_args(&mut engine, [session, WIDE_ALT, 0, 0]);
        write_stack_args(&mut engine, &[0, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "internetopenurlw"), 0);
        assert_eq!(state.process.last_error, ERROR_INTERNET_CANNOT_CONNECT);
    }

    #[test]
    fn test_internet_connect_rejects_an_unknown_session() {
        let mut engine = test_engine();
        let mut state = test_state();
        write_wide(&mut engine, WIDE_ALT, "127.0.0.1");
        write_args(&mut engine, [0x5100_FFFF, WIDE_ALT, 80, 0]);
        write_stack_args(&mut engine, &[0, u64::from(INTERNET_SERVICE_HTTP), 0, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "internetconnectw"), 0);
        assert_eq!(state.process.last_error, ERROR_INVALID_HANDLE);
    }

    #[test]
    fn test_ftp_verbs_reject_an_http_connection() {
        let mut engine = test_engine();
        let mut state = test_state();
        let session = open_session(&mut engine, &mut state);
        let connection = connect_http(&mut engine, &mut state, session, 80);
        write_wide(&mut engine, WIDE_ALT, "file.txt");
        write_args(
            &mut engine,
            [connection, WIDE_ALT, u64::from(GENERIC_READ), 0],
        );
        write_stack_args(&mut engine, &[0]);
        assert_eq!(dispatch(&mut engine, &mut state, "ftpopenfilew"), 0);
        assert_eq!(
            state.process.last_error, ERROR_INTERNET_INCORRECT_HANDLE_TYPE,
            "an FTP verb on an HTTP connection is a handle-type error"
        );
    }

    #[test]
    fn test_internet_get_connected_state_reports_lan() {
        let mut engine = test_engine();
        let mut state = test_state();
        write_args(&mut engine, [BUFFER, 0, 0, 0]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "internetgetconnectedstate"),
            1
        );
        assert_eq!(
            crate::guest_memory::read_u32(&mut engine, BUFFER).expect("flags"),
            INTERNET_CONNECTION_LAN
        );
    }

    #[test]
    fn test_internet_read_file_reports_exhaustion() {
        let (port, server) = local_http_server(vec![
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec(),
        ]);
        let mut engine = test_engine();
        let mut state = test_state();
        let session = open_session(&mut engine, &mut state);
        write_wide(&mut engine, WIDE_ALT, &format!("http://127.0.0.1:{port}/"));
        write_args(&mut engine, [session, WIDE_ALT, 0, 0]);
        write_stack_args(&mut engine, &[0, 0]);
        let request = dispatch(&mut engine, &mut state, "internetopenurlw");
        assert_ne!(request, 0);

        drop(crate::guest_memory::write_u32(
            &mut engine,
            BUFFER + 4096,
            0,
        ));
        write_args(&mut engine, [request, BUFFER, 4096, BUFFER + 4096]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "internetreadfile"),
            1,
            "the buffered response is served"
        );
        // Second read: the buffer is exhausted, so FALSE with a zero count.
        drop(crate::guest_memory::write_u32(
            &mut engine,
            BUFFER + 4096,
            0xdead,
        ));
        write_args(&mut engine, [request, BUFFER, 4096, BUFFER + 4096]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "internetreadfile"),
            0,
            "an exhausted handle reports FALSE"
        );
        assert_eq!(
            crate::guest_memory::read_u32(&mut engine, BUFFER + 4096).expect("count"),
            0,
            "the byte count is zero on exhaustion"
        );
        drop(server.join().expect("fixture thread"));
    }

    #[test]
    fn test_internet_query_option_never_fakes_data() {
        let mut engine = test_engine();
        let mut state = test_state();
        write_args(&mut engine, [0, 0, 0, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "internetqueryoptionw"), 0);
        assert_eq!(state.process.last_error, ERROR_INVALID_PARAMETER);
    }

    /// A one-connection loopback FTP server: anonymous login, `PASV`, and a
    /// single remote file. `RETR` serves `remote_body`; every `STOR` payload is
    /// sent down the returned channel. The thread ends when the control
    /// connection closes.
    fn ftp_server(remote_body: &'static [u8]) -> (u16, std::sync::mpsc::Receiver<Vec<u8>>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind control");
        let port = listener.local_addr().expect("control addr").port();
        let (stored_tx, stored_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let Ok((control, _)) = listener.accept() else {
                return;
            };
            let mut writer = control.try_clone().expect("clone control");
            let mut reader = BufReader::new(control);
            let mut data_listener = None;
            drop(writer.write_all(b"220 wie test ftp\r\n"));
            let mut line = String::new();
            while reader.read_line(&mut line).map(|n| n > 0).unwrap_or(false) {
                let verb = line
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_uppercase();
                let reply: &[u8] = match verb.as_str() {
                    "USER" | "PASS" => b"230 logged in\r\n",
                    "PASV" => {
                        let data = std::net::TcpListener::bind("127.0.0.1:0").expect("bind data");
                        let data_port = data.local_addr().expect("data addr").port();
                        data_listener = Some(data);
                        let text = format!(
                            "227 Entering Passive Mode (127,0,0,1,{},{})\r\n",
                            data_port >> 8,
                            data_port & 0xFF
                        );
                        drop(writer.write_all(text.as_bytes()));
                        line.clear();
                        continue;
                    }
                    "RETR" | "STOR" => {
                        let (mut data, _) = data_listener
                            .take()
                            .expect("PASV before transfer")
                            .accept()
                            .expect("data accept");
                        drop(writer.write_all(b"150 opening data connection\r\n"));
                        if verb == "RETR" {
                            drop(data.write_all(remote_body));
                        } else {
                            let mut stored = Vec::new();
                            drop(data.read_to_end(&mut stored));
                            drop(stored_tx.send(stored));
                        }
                        drop(data);
                        b"226 transfer complete\r\n"
                    }
                    "QUIT" => b"221 bye\r\n",
                    _ => b"200 ok\r\n",
                };
                drop(writer.write_all(reply));
                line.clear();
            }
        });
        (port, stored_rx)
    }

    /// `InternetConnectW(session, "127.0.0.1", port, NULL, NULL, FTP, 0, 0)`.
    fn connect_ftp(engine: &mut IcedCpu, state: &mut WinApiState, session: u64, port: u16) -> u64 {
        write_wide(engine, WIDE_ALT, "127.0.0.1");
        write_args(engine, [session, WIDE_ALT, u64::from(port), 0]);
        write_stack_args(engine, &[0, u64::from(INTERNET_SERVICE_FTP), 0, 0]);
        let connection = dispatch(engine, state, "internetconnectw");
        assert_ne!(connection, 0, "InternetConnect must yield a handle");
        connection
    }

    /// A temp bottle with `drive_c`, wired into both `bottle_root` and
    /// `volumes` (`sync_volumes` copies the former over the latter).
    fn ftp_bottle(state: &mut WinApiState, tag: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("wie-ftp-{tag}-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&root));
        std::fs::create_dir_all(root.join("drive_c")).expect("create bottle");
        state.file_io.bottle_root = Some(root.clone());
        state.file_io.volumes = crate::vfs::VolumeConfig {
            bottle_root: Some(root.clone()),
            drive_d_root: None,
        };
        root
    }

    /// Guest scratch for the third string argument.
    const WIDE_LOCAL: u64 = 0x8_3000;

    #[test]
    fn test_ftp_get_file_writes_the_guest_file() {
        let (port, _stored) = ftp_server(b"remote payload");
        let mut engine = test_engine();
        let mut state = test_state();
        let root = ftp_bottle(&mut state, "get");
        let session = open_session(&mut engine, &mut state);
        let connection = connect_ftp(&mut engine, &mut state, session, port);
        write_wide(&mut engine, WIDE, "pub/file.bin");
        write_wide(&mut engine, WIDE_LOCAL, r"C:\fetched.bin");
        write_args(&mut engine, [connection, WIDE, WIDE_LOCAL, 0]);
        write_stack_args(&mut engine, &[0, 0, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "ftpgetfilew"), 1);
        assert_eq!(state.process.last_error, 0);
        assert_eq!(
            std::fs::read(root.join("drive_c").join("fetched.bin")).expect("read fetched"),
            b"remote payload".to_vec()
        );
        drop(std::fs::remove_dir_all(&root));
    }

    #[test]
    fn test_ftp_get_file_fail_if_exists_refuses_before_dialing() {
        let mut engine = test_engine();
        let mut state = test_state();
        let root = ftp_bottle(&mut state, "get-exists");
        std::fs::write(root.join("drive_c").join("kept.bin"), b"old").expect("seed target");
        let session = open_session(&mut engine, &mut state);
        // Port 1 has no listener: reaching the network would fail differently.
        let connection = connect_ftp(&mut engine, &mut state, session, 1);
        write_wide(&mut engine, WIDE, "file.bin");
        write_wide(&mut engine, WIDE_LOCAL, r"C:\kept.bin");
        write_args(&mut engine, [connection, WIDE, WIDE_LOCAL, 1]);
        write_stack_args(&mut engine, &[0, 0, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "ftpgetfilew"), 0);
        assert_eq!(state.process.last_error, ERROR_FILE_EXISTS);
        assert_eq!(
            std::fs::read(root.join("drive_c").join("kept.bin")).expect("read target"),
            b"old".to_vec()
        );
        drop(std::fs::remove_dir_all(&root));
    }

    #[test]
    fn test_ftp_put_file_uploads_the_guest_file() {
        let (port, stored) = ftp_server(b"");
        let mut engine = test_engine();
        let mut state = test_state();
        let root = ftp_bottle(&mut state, "put");
        std::fs::write(root.join("drive_c").join("upload.bin"), b"local payload")
            .expect("seed source");
        let session = open_session(&mut engine, &mut state);
        let connection = connect_ftp(&mut engine, &mut state, session, port);
        write_wide(&mut engine, WIDE_LOCAL, r"C:\upload.bin");
        write_wide(&mut engine, WIDE, "incoming/upload.bin");
        write_args(&mut engine, [connection, WIDE_LOCAL, WIDE, 0]);
        write_stack_args(&mut engine, &[0]);
        assert_eq!(dispatch(&mut engine, &mut state, "ftpputfilew"), 1);
        assert_eq!(state.process.last_error, 0);
        assert_eq!(
            stored
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("server received STOR"),
            b"local payload".to_vec()
        );
        drop(std::fs::remove_dir_all(&root));
    }

    #[test]
    fn test_ftp_put_file_reports_a_missing_local_file() {
        let mut engine = test_engine();
        let mut state = test_state();
        let root = ftp_bottle(&mut state, "put-missing");
        let session = open_session(&mut engine, &mut state);
        let connection = connect_ftp(&mut engine, &mut state, session, 1);
        write_wide(&mut engine, WIDE_LOCAL, r"C:\absent.bin");
        write_wide(&mut engine, WIDE, "absent.bin");
        write_args(&mut engine, [connection, WIDE_LOCAL, WIDE, 0]);
        write_stack_args(&mut engine, &[0]);
        assert_eq!(dispatch(&mut engine, &mut state, "ftpputfilew"), 0);
        assert_eq!(state.process.last_error, ERROR_FILE_NOT_FOUND);
        drop(std::fs::remove_dir_all(&root));
    }

    #[test]
    fn test_census_lists_the_new_exports() {
        for name in [
            "ftpopenfilew",
            "ftpsetcurrentdirectorya",
            "ftpgetcurrentdirectoryw",
            "ftpcreatedirectorya",
            "ftpremovedirectoryw",
            "ftpdeletefilea",
            "ftprenamefilew",
            "ftpgetfilesize",
            "ftpcommandw",
            "ftpgetfilew",
            "ftpgetfilea",
            "ftpputfilew",
            "ftpputfilea",
            "internetwritefile",
            "internetquerydataavailable",
        ] {
            assert!(is_export(name), "{name} must be in the census");
        }
    }
}
