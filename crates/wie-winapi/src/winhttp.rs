//! Handles `WINHTTP.dll` — Windows HTTP Services (string dispatch).
//!
//! Host strategy: real HTTP/1.1 over `std::net::TcpStream` (zero `unsafe`),
//! mirroring `wininet.rs`. Sessions, connections, and requests share one handle
//! namespace in [`WinhttpState`]; `WinHttpSendRequest` executes the HTTP/1.1
//! exchange and buffers status + headers + body for `WinHttpReceiveResponse`,
//! `WinHttpQueryHeaders`, `WinHttpQueryDataAvailable`, and `WinHttpReadData`.
//! Unreachable hosts or unsupported HTTPS (`WINHTTP_FLAG_SECURE`) fail cleanly
//! with `ERROR_WINHTTP_CANNOT_CONNECT`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use ahash::HashMap;
use anyhow::{Context, Result};

use crate::guest_memory::{read_u32, write_u32};
use crate::kernel32::{low_u32, read_wide_string_from_cpu};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

/// Fake `HINTERNET` handle base for WinHTTP (clear of wininet's `0x5100_0000`).
const WINHTTP_HANDLE_BASE: u64 = 0x5101_0000;
const ERROR_WINHTTP_CANNOT_CONNECT: u32 = 12029;
const ERROR_INVALID_HANDLE: u32 = 6;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
const WINHTTP_QUERY_CONTENT_LENGTH: u32 = 5;
const WINHTTP_QUERY_RAW_HEADERS_CRLF: u32 = 22;
const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;
const MAX_RESPONSE_BODY: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone)]
enum WinhttpObj {
    Session,
    Connection {
        host: String,
        port: u16,
    },
    Request {
        host: String,
        port: u16,
        verb: String,
        path: String,
        secure: bool,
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
    ("winhttpsettimeouts", handle_win_http_set_timeouts),
}

/// Dispatch a `WINHTTP.dll` export by name (case-insensitive).
pub fn dispatch_winhttp(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

/// `HINTERNET WinHttpOpen(LPCWSTR, DWORD, LPCWSTR, LPCWSTR, DWORD)`.
fn handle_win_http_open(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _agent_va = ctx.engine.read_rcx()?;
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
    let handle = ctx.state.winhttp().alloc(WinhttpObj::Connection {
        host,
        port: if port == 0 { 80 } else { port },
    });
    ctx.finish(handle)
}

/// `HINTERNET WinHttpOpenRequest(HINTERNET, LPCWSTR, LPCWSTR, LPCWSTR,
/// LPCWSTR, LPCWSTR*, DWORD)`.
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
    let Some(WinhttpObj::Connection { host, port }) =
        ctx.state.winhttp().objects.get(&conn_handle).cloned()
    else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };
    let handle = ctx.state.winhttp().alloc(WinhttpObj::Request {
        host,
        port,
        verb,
        path,
        secure: (flags & WINHTTP_FLAG_SECURE) != 0,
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

/// `BOOL WinHttpSendRequest(HINTERNET, LPCWSTR, DWORD, LPVOID, DWORD, DWORD, DWORD_PTR)`.
fn handle_win_http_send_request(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let req_handle = ctx.engine.read_rcx()?;
    let opt_va = ctx.engine.read_r9()?;
    let opt_len = usize::try_from(low_u32(
        arg(&mut *ctx.engine, 4)?,
        "WinHttpSendRequest opt_len",
    )?)
    .unwrap_or(0);
    let mut opt_body = vec![0u8; opt_len.min(MAX_RESPONSE_BODY)];
    if !opt_body.is_empty() && opt_va != 0 {
        ctx.engine.mem_read(opt_va, &mut opt_body)?;
    }

    let Some(WinhttpObj::Request {
        host,
        port,
        verb,
        path,
        secure,
        extra_headers,
        ..
    }) = ctx.state.winhttp().objects.get(&req_handle).cloned()
    else {
        ctx.state.set_last_error(ERROR_INVALID_HANDLE);
        return ctx.finish(0);
    };

    if secure {
        ctx.state.set_last_error(ERROR_WINHTTP_CANNOT_CONNECT);
        return ctx.finish(0);
    }

    let addr = format!("{host}:{port}");
    let Ok(mut stream) = TcpStream::connect(&addr) else {
        ctx.state.set_last_error(ERROR_WINHTTP_CANNOT_CONNECT);
        return ctx.finish(0);
    };
    drop(stream.set_read_timeout(Some(Duration::from_secs(10))));
    drop(stream.set_write_timeout(Some(Duration::from_secs(10))));

    let mut req_wire = format!("{verb} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    if !opt_body.is_empty() {
        req_wire.push_str(&format!("Content-Length: {}\r\n", opt_body.len()));
    }
    for h in &extra_headers {
        req_wire.push_str(h);
        req_wire.push_str("\r\n");
    }
    req_wire.push_str("\r\n");

    if stream.write_all(req_wire.as_bytes()).is_err()
        || (!opt_body.is_empty() && stream.write_all(&opt_body).is_err())
    {
        ctx.state.set_last_error(ERROR_WINHTTP_CANNOT_CONNECT);
        return ctx.finish(0);
    }

    let mut reader = BufReader::new(stream);
    let mut raw_headers = String::new();
    let mut status_code: u32 = 200;
    let mut first = true;
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                if first {
                    first = false;
                    if let Some(code_str) = line.split_whitespace().nth(1)
                        && let Ok(code) = code_str.parse::<u32>()
                    {
                        status_code = code;
                    }
                }
                raw_headers.push_str(&line);
                if line == "\r\n" || line == "\n" {
                    break;
                }
            }
            Err(_) => {
                ctx.state.set_last_error(ERROR_WINHTTP_CANNOT_CONNECT);
                return ctx.finish(0);
            }
        }
    }
    let mut body = Vec::new();
    drop(reader.take(MAX_RESPONSE_BODY as u64).read_to_end(&mut body));

    if let Some(WinhttpObj::Request {
        status_code: st,
        raw_headers: rh,
        body: b,
        cursor,
        received,
        ..
    }) = ctx.state.winhttp().objects.get_mut(&req_handle)
    {
        *st = status_code;
        *rh = raw_headers;
        *b = body;
        *cursor = 0;
        *received = true;
    }
    ctx.finish(1)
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
        let avail = body.len().saturating_sub(*cursor);
        let take = avail.min(to_read);
        let slice = body[*cursor..(*cursor + take)].to_vec();
        *cursor += take;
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

fn handle_win_http_set_option(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(1)
}

fn handle_win_http_query_option(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
    ctx.finish(0)
}

fn handle_win_http_set_timeouts(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(1)
}

fn handle_win_http_crack_url(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.set_last_error(ERROR_INVALID_PARAMETER);
    ctx.finish(0)
}

fn handle_win_http_get_ie_proxy(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let cfg_ptr = ctx.engine.read_rcx()?;
    if cfg_ptr != 0 {
        // WINHTTP_CURRENT_USER_IE_PROXY_CONFIG is 32 bytes on x64: zeroed = direct connection.
        ctx.engine.mem_write(cfg_ptr, &[0u8; 32])?;
    }
    ctx.finish(1)
}

fn handle_win_http_cannot_connect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.set_last_error(ERROR_WINHTTP_CANNOT_CONNECT);
    ctx.finish(0)
}
