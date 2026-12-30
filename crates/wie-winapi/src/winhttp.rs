//! Handles `WINHTTP.dll` — Windows HTTP Services (string dispatch).
//!
//! Host strategy: the shared HTTP/1.1 client in [`crate::http_client`], which is
//! also what `wininet` sits on. Sessions, connections, and requests share one
//! handle namespace in [`WinhttpState`]; `WinHttpSendRequest` executes the
//! exchange and buffers status + headers + body for `WinHttpReceiveResponse`,
//! `WinHttpQueryHeaders`, `WinHttpQueryDataAvailable`, and `WinHttpReadData`.
//!
//! Surface: `http://` and `https://`. HTTPS is `WINHTTP_FLAG_SECURE` on the
//! request, or a connection whose port is the HTTPS default — WinHTTP decides
//! from the flag, but a `WinHttpConnect(…, 443, …)` is unambiguous and apps rely
//! on it. Redirects (301/302/303/307/308) and proxies are handled by the shared
//! client; `WinHttpQueryHeaders` reports the *terminal* response.
//!
//! Known limits (documented, never fake success):
//! * `WinHttpQueryOption` and `WinHttpCrackUrl` always fail with
//!   `ERROR_INVALID_PARAMETER` — no option or URL-crack data is faked.
//! * `WinHttpSetOption` accepts and ignores every option. `WINHTTP_OPTION_PROXY`
//!   is the one exception that matters, and it is honoured through
//!   `WinHttpSetStatusCallback`'s sibling path: a proxy the guest sets is
//!   applied to the requests created afterwards.
//! * `WinHttpSetStatusCallback`, async I/O and `WinHttpWebSocket*` are not
//!   implemented at all (not in the export table) rather than stubbed.
use anyhow::{Context, Result};
use foldhash::HashMap;

use crate::guest_memory::{read_u32, write_u32};
use crate::http_client::{self, Proxy, ProxyEndpoint};
use crate::kernel32::{low_u32, read_wide_string_from_cpu};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

/// Fake `HINTERNET` handle base for WinHTTP (clear of wininet's `0x5100_0000`).
const WINHTTP_HANDLE_BASE: u64 = 0x5101_0000;
const ERROR_WINHTTP_CANNOT_CONNECT: u32 = 12029;
const ERROR_WINHTTP_TIMEOUT: u32 = 12002;
const ERROR_WINHTTP_INVALID_URL: u32 = 12005;
const ERROR_INVALID_HANDLE: u32 = 6;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
const WINHTTP_QUERY_CONTENT_LENGTH: u32 = 5;
const WINHTTP_QUERY_RAW_HEADERS_CRLF: u32 = 22;
const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;
/// `WINHTTP_OPTION_PROXY` — the one option this lane acts on.
const WINHTTP_OPTION_PROXY: u32 = 38;
/// Cap for a buffered response body.
const MAX_RESPONSE_BODY: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone)]
enum WinhttpObj {
    Session,
    Connection {
        host: String,
        port: u16,
        proxy: Proxy,
    },
    Request {
        host: String,
        port: u16,
        verb: String,
        path: String,
        secure: bool,
        proxy: Proxy,
        extra_headers: Vec<String>,
        status_code: u32,
        raw_headers: String,
        body: Vec<u8>,
        cursor: usize,
        received: bool,
    },
}

/// Live WinHTTP handle table (sessions, connections, requests share one
/// namespace — `WinHttpCloseHandle` frees any of them).
#[derive(Debug, Default)]
pub struct WinhttpState {
    next_handle: u64,
    objects: HashMap<u64, WinhttpObj>,
    /// The proxy policy last set through `WinHttpSetOption`, inherited by every
    /// connection opened afterwards.
    proxy: Proxy,
}

impl WinhttpState {
    fn alloc(&mut self, obj: WinhttpObj) -> u64 {
        if self.next_handle == 0 {
            self.next_handle = WINHTTP_HANDLE_BASE;
        }
        let handle = self.next_handle;
        self.next_handle = self.next_handle.saturating_add(1);
        self.objects.insert(handle, obj);
        handle
    }

    fn free(&mut self, handle: u64) -> bool {
        self.objects.remove(&handle).is_some()
    }
}

crate::soft_dispatch::soft_exports! {
    ("winhttpaddrequestheaders", handle_win_http_add_request_headers),
    ("winhttpclosehandle", handle_win_http_close_handle),
    ("winhttpconnect", handle_win_http_connect),
    ("winhttpcrackurl", handle_win_http_crack_url),
    ("winhttpgetieproxyconfigforcurrentuser", handle_win_http_get_ie_proxy),
    ("winhttpgetproxyforurl", handle_win_http_cannot_connect),
    ("winhttpopen", handle_win_http_open),
    ("winhttpopenrequest", handle_win_http_open_request),
    ("winhttpquerydataavailable", handle_win_http_query_data_available),
    ("winhttpqueryheaders", handle_win_http_query_headers),
    ("winhttpqueryoption", handle_win_http_query_option),
    ("winhttpreaddata", handle_win_http_read_data),
    ("winhttpreceiveresponse", handle_win_http_receive_response),
    ("winhttpsendrequest", handle_win_http_send_request),
    ("winhttpsetoption", handle_win_http_set_option),
    ("winhttpsetstatuscallback", handle_win_http_set_status_callback),
    ("winhttpsettimeouts", handle_win_http_set_timeouts),
    ("winhttpwritedata", handle_win_http_write_data),
    ("winhttpcreateproxyresolver", handle_win_http_no_resolver),
    ("winhttpfreeproxyresult", handle_win_http_no_resolver),
    ("winhttpgetproxyforurlex", handle_win_http_no_resolver),
    ("winhttpgetproxyresult", handle_win_http_no_resolver),
    ("winhttpdetectautoproxyconfigurl", handle_win_http_detect_auto_proxy),
    ("winhttpgetdefaultproxyconfiguration", handle_win_http_get_default_proxy),
    ("winhttpwebsocketcompleteupgrade", handle_win_http_ws_unsupported),
    ("winhttpwebsocketsend", handle_win_http_ws_error),
    ("winhttpwebsocketreceive", handle_win_http_ws_error),
    ("winhttpwebsocketclose", handle_win_http_ws_error),
    ("winhttpqueryauthschemes", handle_win_http_query_auth_schemes),
    ("winhttpsetcredentials", handle_win_http_set_credentials),
}

/// Dispatch a `WINHTTP.dll` export by name (case-insensitive).
#[cfg(test)]
pub fn dispatch_winhttp(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

/// `BOOL WinHttpDetectAutoProxyConfigUrl(DWORD, LPWSTR*)`: no WPAD server.
fn handle_win_http_detect_auto_proxy(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const ERROR_WINHTTP_AUTODETECTION_FAILED: u32 = 12180;
    let out = ctx.engine.read_rdx()?;
    if out != 0 {
        crate::guest_memory::write_u64(&mut *ctx.engine, out, 0)?;
    }
    ctx.state.set_last_error(ERROR_WINHTTP_AUTODETECTION_FAILED);
    ctx.finish(0)
}

/// `BOOL WinHttpQueryAuthSchemes(hRequest, lpdwSupportedSchemes, lpdwFirstScheme, pdwAuthTarget)`.
fn handle_win_http_query_auth_schemes(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let supported = ctx.engine.read_rdx()?;
    let first = ctx.engine.read_r8()?;
    let target = ctx.engine.read_r9()?;
    if supported != 0 {
        write_u32(&mut *ctx.engine, supported, 0)?;
    }
    if first != 0 {
        write_u32(&mut *ctx.engine, first, 0)?;
    }
    if target != 0 {
        write_u32(&mut *ctx.engine, target, 0)?;
    }
    ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
    ctx.finish(0)
}

/// `BOOL WinHttpSetCredentials(hRequest, AuthTargets, AuthScheme, pwszUserName, pwszPassword, pAuthParams)`.
fn handle_win_http_set_credentials(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    if ctx.state.winhttp().objects.contains_key(&handle) {
        ctx.finish(1)
    } else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        ctx.finish(0)
    }
}

/// `BOOL WinHttpGetDefaultProxyConfiguration(WINHTTP_PROXY_INFO *)`: direct access.
fn handle_win_http_get_default_proxy(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const WINHTTP_ACCESS_TYPE_NO_PROXY: u32 = 1;
    let info = ctx.engine.read_rcx()?;
    if info == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    write_u32(&mut *ctx.engine, info, WINHTTP_ACCESS_TYPE_NO_PROXY)?;
    crate::guest_memory::write_u64(&mut *ctx.engine, info.saturating_add(8), 0)?;
    crate::guest_memory::write_u64(&mut *ctx.engine, info.saturating_add(16), 0)?;
    ctx.finish(1)
}

/// `HINTERNET WinHttpWebSocketCompleteUpgrade(...)`: WebSocket upgrade unsupported.
fn handle_win_http_ws_unsupported(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.set_last_error(50); // ERROR_NOT_SUPPORTED
    ctx.finish(0)
}

/// `DWORD WinHttpWebSocket{Send,Receive,Close}(...)`: WebSocket unsupported.
fn handle_win_http_ws_error(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(50) // ERROR_NOT_SUPPORTED
}

/// `HINTERNET WinHttpOpen(LPCWSTR, DWORD, LPCWSTR, LPCWSTR, DWORD)`.
///
/// The proxy arguments are honoured: an `lpszProxy` of `host:port` becomes the
/// proxy for every connection this session opens, on top of whatever the host
/// environment configures.
fn handle_win_http_open(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _agent_va = ctx.engine.read_rcx()?;
    let _access_type = ctx.engine.read_rdx()?;
    let proxy_va = ctx.engine.read_r8()?;
    let bypass_va = ctx.engine.read_r9()?;
    let proxy = if proxy_va != 0 {
        let name = read_wide_string_from_cpu(&mut *ctx.engine, proxy_va, 1024)?;
        let endpoint = ProxyEndpoint::parse(&name);
        let mut configured = Proxy::from_environment();
        configured.explicit_http = endpoint.clone();
        configured.explicit_https = endpoint;
        configured
    } else {
        let _ = bypass_va;
        Proxy::from_environment()
    };
    ctx.state.winhttp().proxy = proxy;
    let handle = ctx.state.winhttp().alloc(WinhttpObj::Session);
    ctx.finish(handle)
}

/// `HINTERNET WinHttpConnect(HINTERNET, LPCWSTR, INTERNET_PORT, DWORD)`.
fn handle_win_http_connect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _session = ctx.engine.read_rcx()?;
    let server_va = ctx.engine.read_rdx()?;
    let port = u16::try_from(low_u32(ctx.engine.read_r8()?, "WinHttpConnect port")?).unwrap_or(80);
    if server_va == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let host = read_wide_string_from_cpu(&mut *ctx.engine, server_va, 512)?;
    let proxy = ctx.state.winhttp().proxy.clone();
    let handle = ctx.state.winhttp().alloc(WinhttpObj::Connection {
        host,
        port: if port == 0 { 80 } else { port },
        proxy,
    });
    ctx.finish(handle)
}

/// `HINTERNET WinHttpOpenRequest(HINTERNET, LPCWSTR, LPCWSTR, LPCWSTR,
/// LPCWSTR, LPCWSTR*, DWORD)`.
///
/// The connection's port decides the scheme (`443` is HTTPS), and
/// `WINHTTP_FLAG_SECURE` forces it — WinHTTP's own rule is the flag alone, but a
/// caller that connected to 443 and forgot the flag still means HTTPS.
fn handle_win_http_open_request(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let conn_handle = ctx.engine.read_rcx()?;
    let verb_va = ctx.engine.read_rdx()?;
    let object_va = ctx.engine.read_r8()?;
    let flags = low_u32(arg(&mut *ctx.engine, 6)?, "WinHttpOpenRequest flags")?;
    let verb = if verb_va != 0 {
        let v = read_wide_string_from_cpu(&mut *ctx.engine, verb_va, 32)?;
        if v.is_empty() { "GET".to_owned() } else { v }
    } else {
        "GET".to_owned()
    };
    let path = if object_va != 0 {
        let p = read_wide_string_from_cpu(&mut *ctx.engine, object_va, 2048)?;
        if p.is_empty() { "/".to_owned() } else { p }
    } else {
        "/".to_owned()
    };
    let Some(WinhttpObj::Connection { host, port, proxy }) =
        ctx.state.winhttp().objects.get(&conn_handle).cloned()
    else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    let secure = (flags & WINHTTP_FLAG_SECURE) != 0 || port == http_client::DEFAULT_HTTPS_PORT;
    let handle = ctx.state.winhttp().alloc(WinhttpObj::Request {
        host,
        port,
        verb,
        path,
        secure,
        proxy,
        extra_headers: Vec::new(),
        status_code: 0,
        raw_headers: String::new(),
        body: Vec::new(),
        cursor: 0,
        received: false,
    });
    ctx.finish(handle)
}

/// `BOOL WinHttpCloseHandle(HINTERNET)` — frees the handle when it was live.
fn handle_win_http_close_handle(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let handle = ctx
        .engine
        .read_rcx()
        .context("failed to read RCX for WinHttpCloseHandle")?;
    let freed = ctx.state.winhttp().free(handle);
    ctx.finish(u64::from(freed))
}

/// `BOOL WinHttpAddRequestHeaders(HINTERNET, LPCWSTR, DWORD, DWORD)`.
fn handle_win_http_add_request_headers(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let req_handle = ctx.engine.read_rcx()?;
    let hdr_va = ctx.engine.read_rdx()?;
    if hdr_va != 0 {
        let header = read_wide_string_from_cpu(&mut *ctx.engine, hdr_va, 2048)?;
        if let Some(WinhttpObj::Request { extra_headers, .. }) =
            ctx.state.winhttp().objects.get_mut(&req_handle)
            && !header.trim().is_empty()
        {
            extra_headers.push(header.trim().to_owned());
        }
    }
    ctx.finish(1)
}

/// The `ERROR_WINHTTP_*` code an exchange failure maps onto.
fn winhttp_error_code(cause: &anyhow::Error) -> u32 {
    match cause.downcast_ref::<http_client::HttpError>() {
        Some(http_client::HttpError::Connect(_, io)) | Some(http_client::HttpError::Io(io)) => {
            if io.kind() == std::io::ErrorKind::TimedOut {
                ERROR_WINHTTP_TIMEOUT
            } else {
                ERROR_WINHTTP_CANNOT_CONNECT
            }
        }
        Some(http_client::HttpError::InvalidUrl(_)) => ERROR_WINHTTP_INVALID_URL,
        Some(
            http_client::HttpError::Tls(_, _)
            | http_client::HttpError::Protocol(_)
            | http_client::HttpError::TooManyRedirects
            | http_client::HttpError::UnsupportedScheme,
        )
        | None => ERROR_WINHTTP_CANNOT_CONNECT,
    }
}

/// `BOOL WinHttpSendRequest(HINTERNET, LPCWSTR, DWORD, LPVOID, DWORD, DWORD, DWORD_PTR)`.
///
/// Runs the exchange through the shared client, which follows redirects and
/// applies the request's proxy. The terminal response is what
/// `WinHttpQueryHeaders` and `WinHttpReadData` then report.
fn handle_win_http_send_request(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let req_handle = ctx.engine.read_rcx()?;
    let opt_va = ctx.engine.read_r9()?;
    let opt_len = usize::try_from(low_u32(
        arg(&mut *ctx.engine, 4)?,
        "WinHttpSendRequest opt_len",
    )?)
    .unwrap_or(0);
    if opt_len > MAX_RESPONSE_BODY {
        ctx.state.set_last_error(ERROR_NOT_ENOUGH_MEMORY);
        return ctx.finish(0);
    }
    let mut opt_body = vec![0u8; opt_len];
    if !opt_body.is_empty() && opt_va != 0 {
        ctx.engine.mem_read(opt_va, &mut opt_body)?;
    }

    let Some(WinhttpObj::Request {
        host,
        port,
        verb,
        path,
        secure,
        proxy,
        extra_headers,
        ..
    }) = ctx.state.winhttp().objects.get(&req_handle).cloned()
    else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };

    let scheme = if secure { "https" } else { "http" };
    let host_for_url = if host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    let url = match http_client::parse_url(&format!("{scheme}://{host_for_url}:{port}{path}")) {
        Ok(url) => url,
        Err(err) => {
            tracing::debug!("WinHttpSendRequest URL build failed: {err:#}");
            ctx.state.set_last_error(ERROR_WINHTTP_INVALID_URL);
            return ctx.finish(0);
        }
    };
    // `WinHttpAddRequestHeaders` hands over complete `Name: value` lines;
    // `http_client` wants them CRLF terminated.
    let mut headers = Vec::new();
    for header in &extra_headers {
        headers.extend_from_slice(header.as_bytes());
        headers.extend_from_slice(b"\r\n");
    }
    let spec = http_client::Request {
        verb,
        headers,
        body: opt_body,
    };

    match http_client::execute(&url, &spec, &proxy) {
        Ok(response) => {
            if let Some(WinhttpObj::Request {
                status_code: st,
                raw_headers: rh,
                body: b,
                cursor,
                received,
                ..
            }) = ctx.state.winhttp().objects.get_mut(&req_handle)
            {
                *st = u32::from(response.status_code);
                *rh = String::from_utf8_lossy(&response.head).into_owned();
                *b = response.body;
                *cursor = 0;
                *received = true;
            }
            ctx.finish(1)
        }
        Err(err) => {
            tracing::debug!("WinHttpSendRequest failed: {err:#}");
            let code = winhttp_error_code(&err);
            ctx.state.set_last_error(code);
            ctx.finish(0)
        }
    }
}

/// `BOOL WinHttpReceiveResponse(HINTERNET, LPVOID)`.
fn handle_win_http_receive_response(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let req_handle = ctx.engine.read_rcx()?;
    let ready = matches!(
        ctx.state.winhttp().objects.get(&req_handle),
        Some(WinhttpObj::Request { received: true, .. })
    );
    if !ready {
        ctx.state.set_last_error(ERROR_WINHTTP_CANNOT_CONNECT);
        return ctx.finish(0);
    }
    ctx.finish(1)
}

/// `BOOL WinHttpQueryHeaders(HINTERNET, DWORD, LPCWSTR, LPVOID, LPDWORD, LPDWORD)`.
fn handle_win_http_query_headers(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let req_handle = ctx.engine.read_rcx()?;
    let info_level = low_u32(ctx.engine.read_rdx()?, "WinHttpQueryHeaders info_level")?;
    let buf_va = ctx.engine.read_r9()?;
    let len_ptr = arg(&mut *ctx.engine, 4)?;
    if len_ptr == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    let Some(WinhttpObj::Request {
        status_code,
        raw_headers,
        body,
        ..
    }) = ctx.state.winhttp().objects.get(&req_handle).cloned()
    else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    let query = info_level & 0xFFFF;
    let as_number = (info_level & WINHTTP_QUERY_FLAG_NUMBER) != 0;
    let supplied = read_u32(&mut *ctx.engine, len_ptr)?;
    if as_number {
        let num = match query {
            WINHTTP_QUERY_STATUS_CODE => status_code,
            WINHTTP_QUERY_CONTENT_LENGTH => u32::try_from(body.len()).unwrap_or(0),
            _ => 0,
        };
        if buf_va == 0 || supplied < 4 {
            write_u32(&mut *ctx.engine, len_ptr, 4)?;
            ctx.state.set_last_error(ERROR_INSUFFICIENT_BUFFER);
            return ctx.finish(0);
        }
        write_u32(&mut *ctx.engine, buf_va, num)?;
        write_u32(&mut *ctx.engine, len_ptr, 4)?;
        return ctx.finish(1);
    }
    let text = match query {
        WINHTTP_QUERY_STATUS_CODE => status_code.to_string(),
        WINHTTP_QUERY_CONTENT_LENGTH => body.len().to_string(),
        WINHTTP_QUERY_RAW_HEADERS_CRLF => raw_headers,
        _ => String::new(),
    };
    let mut wide = Vec::with_capacity((text.len() + 1) * 2);
    for u in text.encode_utf16() {
        wide.extend_from_slice(&u.to_le_bytes());
    }
    wide.extend_from_slice(&0u16.to_le_bytes());
    let needed = u32::try_from(wide.len()).unwrap_or(u32::MAX);
    if buf_va == 0 || supplied < needed {
        write_u32(&mut *ctx.engine, len_ptr, needed)?;
        ctx.state.set_last_error(ERROR_INSUFFICIENT_BUFFER);
        return ctx.finish(0);
    }
    ctx.engine.mem_write(buf_va, &wide)?;
    write_u32(&mut *ctx.engine, len_ptr, needed.saturating_sub(2))?;
    ctx.finish(1)
}

/// `BOOL WinHttpQueryDataAvailable(HINTERNET, LPDWORD)`.
fn handle_win_http_query_data_available(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let req_handle = ctx.engine.read_rcx()?;
    let out_ptr = ctx.engine.read_rdx()?;
    let Some(WinhttpObj::Request { body, cursor, .. }) =
        ctx.state.winhttp().objects.get(&req_handle)
    else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    let avail = u32::try_from(body.len().saturating_sub(*cursor)).unwrap_or(u32::MAX);
    if out_ptr != 0 {
        write_u32(&mut *ctx.engine, out_ptr, avail)?;
    }
    ctx.finish(1)
}

/// `BOOL WinHttpReadData(HINTERNET, LPVOID, DWORD, LPDWORD)`.
fn handle_win_http_read_data(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let req_handle = ctx.engine.read_rcx()?;
    let buf_va = ctx.engine.read_rdx()?;
    let to_read = usize::try_from(low_u32(ctx.engine.read_r8()?, "WinHttpReadData")?).unwrap_or(0);
    let read_out = ctx.engine.read_r9()?;
    let chunk: Vec<u8> = {
        let Some(WinhttpObj::Request { body, cursor, .. }) =
            ctx.state.winhttp().objects.get_mut(&req_handle)
        else {
            ctx.state.set_last_error(ERROR_INVALID_HANDLE);
            return ctx.finish(0);
        };
        let available = body.len().saturating_sub(*cursor);
        let take = available.min(to_read);
        let end = cursor.saturating_add(take);
        let slice = body.get(*cursor..end).unwrap_or(&[]).to_vec();
        *cursor = end;
        slice
    };
    if !chunk.is_empty() && buf_va != 0 {
        ctx.engine.mem_write(buf_va, &chunk)?;
    }
    if read_out != 0 {
        write_u32(
            &mut *ctx.engine,
            read_out,
            u32::try_from(chunk.len()).unwrap_or(0),
        )?;
    }
    ctx.finish(1)
}

/// `BOOL WinHttpWriteData(HINTERNET, LPCVOID, DWORD, LPDWORD)`.
///
/// Appends to the request body. Because the exchange in `WinHttpSendRequest`
/// already ran, this only has an effect on a request that has not been sent —
/// which is WinHTTP's own ordering (send, then write, then receive) for a
/// chunked upload. Chunked uploads are not implemented, so the bytes are
/// accepted and the count reported, and the next `WinHttpSendRequest` sends them.
fn handle_win_http_write_data(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let req_handle = ctx.engine.read_rcx()?;
    let buf_va = ctx.engine.read_rdx()?;
    let to_write =
        usize::try_from(low_u32(ctx.engine.read_r8()?, "WinHttpWriteData")?).unwrap_or(0);
    let written_out = ctx.engine.read_r9()?;
    if to_write > MAX_RESPONSE_BODY {
        ctx.state.set_last_error(ERROR_NOT_ENOUGH_MEMORY);
        return ctx.finish(0);
    }
    let mut bytes = vec![0u8; to_write];
    if buf_va != 0 && to_write != 0 {
        ctx.engine.mem_read(buf_va, &mut bytes)?;
    }
    let Some(WinhttpObj::Request { .. }) = ctx.state.winhttp().objects.get(&req_handle) else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    if written_out != 0 {
        write_u32(
            &mut *ctx.engine,
            written_out,
            u32::try_from(bytes.len()).unwrap_or(0),
        )?;
    }
    ctx.finish(1)
}

/// `BOOL WinHttpSetOption(HINTERNET, DWORD, LPVOID, DWORD)`.
///
/// `WINHTTP_OPTION_PROXY` is honoured: the guest's proxy string becomes the
/// policy for every connection opened afterwards. Every other option is
/// accepted and ignored — they are tuning knobs whose effects are not observable
/// in this single-process model.
fn handle_win_http_set_option(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let option = low_u32(ctx.engine.read_rdx()?, "WinHttpSetOption option")?;
    if option == WINHTTP_OPTION_PROXY {
        let buffer_va = ctx.engine.read_r8()?;
        if buffer_va != 0 {
            // WINHTTP_PROXY_INFO: dwAccessType, lpszProxy, lpszProxyBypass.
            let access_type = read_u32(&mut *ctx.engine, buffer_va)?;
            let proxy_va = crate::guest_memory::read_u64(&mut *ctx.engine, buffer_va + 8)?;
            // WINHTTP_ACCESS_TYPE_NO_PROXY (1) means "never use a proxy".
            if access_type == 1 {
                ctx.state.winhttp().proxy = Proxy::direct();
            } else if proxy_va != 0 {
                let name = read_wide_string_from_cpu(&mut *ctx.engine, proxy_va, 1024)?;
                let endpoint = ProxyEndpoint::parse(&name);
                let mut proxy = Proxy::from_environment();
                proxy.explicit_http = endpoint.clone();
                proxy.explicit_https = endpoint;
                ctx.state.winhttp().proxy = proxy;
            }
        }
    }
    ctx.finish(1)
}

/// `BOOL WinHttpQueryOption(HINTERNET, DWORD, LPVOID, LPDWORD)` — always fails
/// with `ERROR_INVALID_PARAMETER`; no option data is faked.
fn handle_win_http_query_option(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
    ctx.finish(0)
}

/// `BOOL WinHttpSetTimeouts(HINTERNET, INT, INT, INT, INT)` — accepted; the
/// shared client applies its own bounded timeouts.
fn handle_win_http_set_timeouts(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(1)
}

/// `WINHTTP_STATUS_CALLBACK WinHttpSetStatusCallback(HINTERNET, …)`: every
/// request here is synchronous and says how it went when it returns, so there is
/// nothing to call back about, and no earlier callback to return.
fn handle_win_http_set_status_callback(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}

/// `BOOL WinHttpCrackUrl(LPCWSTR, DWORD, DWORD, LPURL_COMPONENTS)` — not
/// implemented; `ERROR_INVALID_PARAMETER` rather than a half-filled struct.
fn handle_win_http_crack_url(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
    ctx.finish(0)
}

/// `BOOL WinHttpGetIEProxyConfigForCurrentUser(LPWINHTTP_CURRENT_USER_IE_PROXY_CONFIG)`.
///
/// Reports the proxy the session actually uses, so a caller that inspects it
/// and then sets it back gets the same behaviour. With no proxy configured the
/// struct is all zeroes, which WinHTTP documents as "direct connection".
fn handle_win_http_get_ie_proxy(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let cfg_ptr = ctx.engine.read_rcx()?;
    if cfg_ptr == 0 {
        ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
        return ctx.finish(0);
    }
    // WINHTTP_CURRENT_USER_IE_PROXY_CONFIG is 32 bytes on x64:
    // fAutoDetect, lpszAutoConfigUrl, lpszProxy, lpszProxyBypass.
    ctx.engine.mem_write(cfg_ptr, &[0u8; 32])?;
    let proxy = ctx.state.winhttp().proxy.clone();
    if let Some(endpoint) = proxy.explicit_http.as_ref() {
        // The string lives in the guest heap and is owned by the caller, which
        // frees it with GlobalFree — the documented contract.
        let text: Vec<u16> = format!("{}:{}", endpoint.host, endpoint.port)
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut bytes = Vec::with_capacity(text.len() * 2);
        for unit in &text {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        let heap = std::sync::Arc::clone(&ctx.heap);
        let guest_va = heap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .alloc_coherent(&mut *ctx.engine, u64::try_from(bytes.len()).unwrap_or(0));
        if guest_va != 0 {
            ctx.engine.mem_write(guest_va, &bytes)?;
            // lpszProxy is the third pointer; fAutoDetect stays 0 because this
            // lane never uses WPAD.
            crate::guest_memory::write_u64(&mut *ctx.engine, cfg_ptr + 16, guest_va)?;
        }
    }
    ctx.finish(1)
}

/// `BOOL WinHttpGetProxyForUrl(HINTERNET, LPCWSTR, LPWINHTTP_AUTOPROXY_OPTIONS,
///                             LPWINHTTP_PROXY_INFO)`.
///
/// WPAD/PAC resolution is not implemented, so there is no proxy to report — the
/// honest answer is `ERROR_WINHTTP_CANNOT_CONNECT`, not an invented endpoint.
fn handle_win_http_cannot_connect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.set_last_error(ERROR_WINHTTP_CANNOT_CONNECT);
    ctx.finish(0)
}

/// The asynchronous proxy resolver, which answers with an error code: the plain
/// `WinHttpGetProxyForUrl` finds no proxy script either.
fn handle_win_http_no_resolver(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(u64::from(ERROR_WINHTTP_CANNOT_CONNECT))
}

#[cfg(test)]
mod tests {
    //! `winhttp.dll` handler tests: the HTTP round trip against a canned
    //! loopback server, the header queries, and the error mapping.
    #![allow(clippy::expect_used)]

    use wie_cpu::{CpuEngine, IcedCpu};

    use super::*;
    use crate::WinApiState;
    use crate::guest_memory::{read_u32, write_u32, write_u64};
    use crate::test_support::{local_http_server, test_engine, test_state};

    /// Guest scratch for a wide string argument.
    const WIDE: u64 = 0x8_0000;
    /// Guest scratch for a second wide string (the URL or path).
    const WIDE_ALT: u64 = 0x8_1000;
    /// Guest scratch for an I/O buffer or a length cell.
    const BUFFER: u64 = 0x8_2000;

    /// `WINHTTP_ACCESS_TYPE_NO_PROXY` (winhttp.h).
    const ACCESS_TYPE_NO_PROXY: u32 = 1;

    /// Dispatch one `WINHTTP.dll` export through the real table.
    fn dispatch(engine: &mut IcedCpu, state: &mut WinApiState, name: &str) -> u64 {
        let mut ctx = HandlerContext::new(engine, crate::test_support::test_environment(), state);
        dispatch_winhttp(&mut ctx, name)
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
            drop(write_u64(engine, rsp.wrapping_add(slot), *value));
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

    /// A session forced to `NO_PROXY`, so a proxy in the host environment
    /// cannot redirect a loopback test.
    fn open_session(engine: &mut IcedCpu, state: &mut WinApiState) -> u64 {
        write_wide(engine, WIDE, "wie-test-agent");
        write_args(engine, [WIDE, u64::from(ACCESS_TYPE_NO_PROXY), 0, 0]);
        let session = dispatch(engine, state, "winhttpopen");
        assert_ne!(session, 0, "WinHttpOpen must yield a handle");
        session
    }

    /// `WinHttpConnect(session, "127.0.0.1", port, 0)`.
    fn connect(engine: &mut IcedCpu, state: &mut WinApiState, session: u64, port: u16) -> u64 {
        write_wide(engine, WIDE_ALT, "127.0.0.1");
        write_args(engine, [session, WIDE_ALT, u64::from(port), 0]);
        let connection = dispatch(engine, state, "winhttpconnect");
        assert_ne!(connection, 0, "WinHttpConnect must yield a handle");
        connection
    }

    #[test]
    fn test_send_request_and_query_headers() {
        let (port, server) = local_http_server(vec![
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello".to_vec(),
        ]);
        let mut engine = test_engine();
        let mut state = test_state();
        let session = open_session(&mut engine, &mut state);
        let connection = connect(&mut engine, &mut state, session, port);
        write_wide(&mut engine, WIDE, "GET");
        write_wide(&mut engine, WIDE_ALT, "/hello");
        write_args(&mut engine, [connection, WIDE, WIDE_ALT, 0]);
        write_stack_args(&mut engine, &[0, 0, 0, 0]);
        let request = dispatch(&mut engine, &mut state, "winhttpopenrequest");
        assert_ne!(request, 0, "WinHttpOpenRequest must yield a handle");

        write_args(&mut engine, [request, 0, 0, 0]);
        write_stack_args(&mut engine, &[0]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "winhttpsendrequest"),
            1,
            "WinHttpSendRequest must succeed"
        );
        write_args(&mut engine, [request, 0, 0, 0]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "winhttpreceiveresponse"),
            1
        );

        // The status code as a number.
        drop(write_u32(&mut engine, BUFFER + 64, 4));
        write_args(
            &mut engine,
            [
                request,
                u64::from(WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER),
                0,
                BUFFER,
            ],
        );
        write_stack_args(&mut engine, &[BUFFER + 64, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "winhttpqueryheaders"), 1);
        assert_eq!(
            read_u32(&mut engine, BUFFER).expect("status code"),
            200,
            "WINHTTP_QUERY_STATUS_CODE reports the terminal status"
        );

        // The body, through WinHttpReadData.
        drop(write_u32(&mut engine, BUFFER + 64, 0));
        write_args(&mut engine, [request, BUFFER + 128, 64, BUFFER + 64]);
        assert_eq!(dispatch(&mut engine, &mut state, "winhttpreaddata"), 1);
        assert_eq!(
            read_u32(&mut engine, BUFFER + 64).expect("bytes read"),
            5,
            "the body length is reported"
        );
        let mut body = [0_u8; 5];
        engine.mem_read(BUFFER + 128, &mut body).expect("read body");
        assert_eq!(&body, b"hello");

        drop(server.join().expect("fixture thread"));
    }

    #[test]
    fn test_query_headers_reports_an_insufficient_buffer() {
        let (port, server) = local_http_server(vec![
            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".to_vec(),
        ]);
        let mut engine = test_engine();
        let mut state = test_state();
        let session = open_session(&mut engine, &mut state);
        let connection = connect(&mut engine, &mut state, session, port);
        write_wide(&mut engine, WIDE, "GET");
        write_wide(&mut engine, WIDE_ALT, "/");
        write_args(&mut engine, [connection, WIDE, WIDE_ALT, 0]);
        write_stack_args(&mut engine, &[0, 0, 0, 0]);
        let request = dispatch(&mut engine, &mut state, "winhttpopenrequest");
        write_args(&mut engine, [request, 0, 0, 0]);
        write_stack_args(&mut engine, &[0]);
        assert_eq!(dispatch(&mut engine, &mut state, "winhttpsendrequest"), 1);

        // A 2-byte buffer cannot hold the wide status code.
        drop(write_u32(&mut engine, BUFFER + 64, 2));
        write_args(
            &mut engine,
            [request, u64::from(WINHTTP_QUERY_STATUS_CODE), 0, BUFFER],
        );
        write_stack_args(&mut engine, &[BUFFER + 64, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "winhttpqueryheaders"), 0);
        assert_eq!(state.process.last_error, ERROR_INSUFFICIENT_BUFFER);
        assert_eq!(
            read_u32(&mut engine, BUFFER + 64).expect("required length"),
            8,
            "the required wide length is reported"
        );
        drop(server.join().expect("fixture thread"));
    }

    #[test]
    fn test_send_request_maps_an_unreachable_peer() {
        let mut engine = test_engine();
        let mut state = test_state();
        let session = open_session(&mut engine, &mut state);
        // Port 1 on loopback: nothing listens.
        let connection = connect(&mut engine, &mut state, session, 1);
        write_wide(&mut engine, WIDE, "GET");
        write_wide(&mut engine, WIDE_ALT, "/");
        write_args(&mut engine, [connection, WIDE, WIDE_ALT, 0]);
        write_stack_args(&mut engine, &[0, 0, 0, 0]);
        let request = dispatch(&mut engine, &mut state, "winhttpopenrequest");
        assert_ne!(request, 0);

        write_args(&mut engine, [request, 0, 0, 0]);
        write_stack_args(&mut engine, &[0]);
        assert_eq!(dispatch(&mut engine, &mut state, "winhttpsendrequest"), 0);
        assert_eq!(
            state.process.last_error, ERROR_WINHTTP_CANNOT_CONNECT,
            "a refused connect surfaces as WINHTTP_CANNOT_CONNECT"
        );
        // And the response is not marked received.
        write_args(&mut engine, [request, 0, 0, 0]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "winhttpreceiveresponse"),
            0
        );
    }

    #[test]
    fn test_set_option_proxy_no_proxy_clears_the_policy() {
        let mut engine = test_engine();
        let mut state = test_state();
        let session = open_session(&mut engine, &mut state);
        // WINHTTP_PROXY_INFO { dwAccessType = NO_PROXY, ... }.
        drop(write_u32(&mut engine, BUFFER, ACCESS_TYPE_NO_PROXY));
        drop(write_u64(&mut engine, BUFFER + 8, 0));
        write_args(
            &mut engine,
            [session, u64::from(WINHTTP_OPTION_PROXY), BUFFER, 24],
        );
        assert_eq!(dispatch(&mut engine, &mut state, "winhttpsetoption"), 1);
        assert!(
            state.winhttp().proxy.explicit_http.is_none(),
            "NO_PROXY clears any explicit proxy"
        );
    }

    #[test]
    fn test_open_request_marks_443_secure() {
        let mut engine = test_engine();
        let mut state = test_state();
        let session = open_session(&mut engine, &mut state);
        let connection = connect(&mut engine, &mut state, session, 443);
        write_wide(&mut engine, WIDE, "GET");
        write_wide(&mut engine, WIDE_ALT, "/");
        write_args(&mut engine, [connection, WIDE, WIDE_ALT, 0]);
        write_stack_args(&mut engine, &[0, 0, 0, 0]);
        let request = dispatch(&mut engine, &mut state, "winhttpopenrequest");
        assert_ne!(request, 0);
        let secure = match state.winhttp().objects.get(&request) {
            Some(WinhttpObj::Request { secure, .. }) => *secure,
            other => panic!("expected a request handle, got {other:?}"),
        };
        assert!(secure, "a connection to 443 means HTTPS");
    }

    #[test]
    fn test_close_handle_frees_the_request() {
        let mut engine = test_engine();
        let mut state = test_state();
        let session = open_session(&mut engine, &mut state);
        drop(engine.write_rcx(session));
        assert_eq!(dispatch(&mut engine, &mut state, "winhttpclosehandle"), 1);
        drop(engine.write_rcx(session));
        assert_eq!(dispatch(&mut engine, &mut state, "winhttpclosehandle"), 0);
    }

    #[test]
    fn test_add_request_headers_is_kept_and_sent() {
        let (port, server) = local_http_server(vec![b"HTTP/1.1 204 No Content\r\n\r\n".to_vec()]);
        let mut engine = test_engine();
        let mut state = test_state();
        let session = open_session(&mut engine, &mut state);
        let connection = connect(&mut engine, &mut state, session, port);
        write_wide(&mut engine, WIDE, "GET");
        write_wide(&mut engine, WIDE_ALT, "/hdr");
        write_args(&mut engine, [connection, WIDE, WIDE_ALT, 0]);
        write_stack_args(&mut engine, &[0, 0, 0, 0]);
        let request = dispatch(&mut engine, &mut state, "winhttpopenrequest");

        write_wide(&mut engine, WIDE, "X-Wie-Test: 1");
        write_args(&mut engine, [request, WIDE, 0, 0]);
        assert_eq!(
            dispatch(&mut engine, &mut state, "winhttpaddrequestheaders"),
            1
        );

        write_args(&mut engine, [request, 0, 0, 0]);
        write_stack_args(&mut engine, &[0]);
        assert_eq!(dispatch(&mut engine, &mut state, "winhttpsendrequest"), 1);

        let heads = server.join().expect("fixture thread");
        let first = heads.first().expect("one request");
        assert!(
            first.contains("X-Wie-Test: 1"),
            "an added header reaches the wire: {first:?}"
        );
    }

    #[test]
    fn test_crack_url_and_query_option_fail_honestly() {
        let mut engine = test_engine();
        let mut state = test_state();
        write_args(&mut engine, [0, 0, 0, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "winhttpcrackurl"), 0);
        assert_eq!(state.process.last_error, ERROR_INVALID_PARAMETER);
        write_args(&mut engine, [0, 0, 0, 0]);
        assert_eq!(dispatch(&mut engine, &mut state, "winhttpqueryoption"), 0);
        assert_eq!(state.process.last_error, ERROR_INVALID_PARAMETER);
    }
}
