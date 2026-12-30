//! The objects an event hands to its handlers, and the ones those hand back.

use std::sync::Arc;

use anyhow::{Context as _, Result};
use wie_cpu::CpuEngine;

use super::host::Response;
use super::{
    E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, S_OK, alloc_object, arg, events, hand_out,
    out_pointer, query_interface, this_pointer, wide_arg, write_out_wide_string,
};
use crate::fake_va::EXT_COM_WEBVIEW2_BASE;
use crate::guest_call::{self, Arg, CallFrame, Check, Outcome, Step, Verdict};
use crate::guest_memory::{read_bytes, read_u32, read_u64, write_u32, write_u64};
use crate::host_com::guid;
use crate::{HandlerContext, WinApiHandlerResult, WinApiState};

/// A request a page made.
#[derive(Debug)]
pub(super) struct Request {
    pub(super) method: String,
    pub(super) url: String,
    pub(super) headers: Vec<(String, String)>,
}

/// One of these objects.
#[derive(Debug)]
pub(super) enum Object {
    Message {
        source: String,
        json: String,
        text: Option<String>,
    },
    Starting {
        /// What the view waits for.
        decision: u64,
        url: String,
        user: bool,
        cancel: bool,
        navigation: u64,
    },
    SourceChanged,
    ContentLoaded {
        navigation: u64,
    },
    Completed {
        success: bool,
        navigation: u64,
    },
    NewWindow {
        url: String,
        user: bool,
        handled: bool,
        deferred: bool,
    },
    /// `WebResourceRequestedEventArgs`.
    Resource {
        /// What the page waits for.
        request: u64,
        asked: Arc<Request>,
        response: Option<Response>,
        deferred: bool,
    },
    Request(Arc<Request>),
    Headers(Arc<Request>),
    /// The header fields from the given one on.
    Iterator(Arc<Request>, usize),
    Response {
        reason: String,
        response: Response,
    },
    /// The arguments whose event it holds up.
    Deferral(u64),
    /// The colour scheme.
    Profile(u32),
}

/// Interface id, slots and IID of an object.
type Interface = (u16, u8, [u8; 16]);

const MESSAGE_ARGS: Interface = (
    EXT_COM_WEBVIEW2_BASE + 0x04,
    6,
    guid(0x0f99_a40c, 0xe962, 0x4207, 0x9e92_e3d5_42ef_f849),
);
const RESOURCE_ARGS: Interface = (
    EXT_COM_WEBVIEW2_BASE + 0x05,
    8,
    guid(0x453e_667f, 0x12c7, 0x49d4, 0xbe6d_ddbe_7956_f57a),
);
const REQUEST: Interface = (
    EXT_COM_WEBVIEW2_BASE + 0x06,
    10,
    guid(0x9705_5cd4, 0x512c, 0x4264, 0x8b5f_e3f4_46ce_a6a5),
);
const RESPONSE: Interface = (
    EXT_COM_WEBVIEW2_BASE + 0x07,
    10,
    guid(0xaafc_c94f, 0xfa27, 0x48fd, 0x97df_830e_f75a_aec9),
);
const HEADERS: Interface = (
    EXT_COM_WEBVIEW2_BASE + 0x08,
    9,
    guid(0xe86c_ac0e, 0x5523, 0x465c, 0xb536_8fb9_fc8c_8c60),
);
const ITERATOR: Interface = (
    EXT_COM_WEBVIEW2_BASE + 0x09,
    6,
    guid(0x0702_fc30, 0xf43b, 0x47bb, 0xab52_a42c_b552_ad9f),
);
const STARTING_ARGS: Interface = (
    EXT_COM_WEBVIEW2_BASE + 0x0A,
    10,
    guid(0x5b49_5469, 0xe119, 0x438a, 0x9b18_7604_f25f_2e49),
);
const COMPLETED_ARGS: Interface = (
    EXT_COM_WEBVIEW2_BASE + 0x0B,
    6,
    guid(0x30d6_8b7d, 0x20d9, 0x4752, 0xa9ca_ec84_48fb_b5c1),
);
const SOURCE_ARGS: Interface = (
    EXT_COM_WEBVIEW2_BASE + 0x0C,
    4,
    guid(0x31e0_e545, 0x1dba, 0x4266, 0x8914_f638_48a1_f7d7),
);
const LOADED_ARGS: Interface = (
    EXT_COM_WEBVIEW2_BASE + 0x0D,
    4,
    guid(0x16b1_e21a, 0xc503, 0x44f2, 0x84c9_70ab_a503_1283),
);
const NEW_WINDOW_ARGS: Interface = (
    EXT_COM_WEBVIEW2_BASE + 0x0E,
    11,
    guid(0x34ac_b11c, 0xfc37, 0x4418, 0x9132_f9c2_1d1e_afb9),
);
const DEFERRAL: Interface = (
    EXT_COM_WEBVIEW2_BASE + 0x0F,
    4,
    guid(0xc10e_7f7b, 0xb585, 0x46f0, 0xa623_8bef_bf3e_4ee0),
);
const PROFILE: Interface = (
    EXT_COM_WEBVIEW2_BASE + 0x10,
    10,
    guid(0x7911_0ad3, 0xcd5d, 0x4373, 0x8bc3_c606_58f1_7a5f),
);

impl Object {
    fn interface(&self) -> Interface {
        match self {
            Self::Message { .. } => MESSAGE_ARGS,
            Self::Starting { .. } => STARTING_ARGS,
            Self::SourceChanged => SOURCE_ARGS,
            Self::ContentLoaded { .. } => LOADED_ARGS,
            Self::Completed { .. } => COMPLETED_ARGS,
            Self::NewWindow { .. } => NEW_WINDOW_ARGS,
            Self::Resource { .. } => RESOURCE_ARGS,
            Self::Request(_) => REQUEST,
            Self::Headers(_) => HEADERS,
            Self::Iterator(..) => ITERATOR,
            Self::Response { .. } => RESPONSE,
            Self::Deferral(_) => DEFERRAL,
            Self::Profile(_) => PROFILE,
        }
    }

    /// Whether a handler took the answer upon itself.
    pub(super) fn deferred(&mut self) -> Option<&mut bool> {
        match self {
            Self::Resource { deferred, .. } | Self::NewWindow { deferred, .. } => Some(deferred),
            _ => None,
        }
    }
}

/// A guest object for `object`, with one reference.
pub(super) fn alloc(ctx: &mut HandlerContext<'_>, object: Object) -> Result<Option<u64>> {
    let (iface, slots, _) = object.interface();
    let address = alloc_object(ctx, iface, slots)?;
    if let Some(address) = address {
        ctx.state.webview2().args.insert(address, object);
    }
    Ok(address)
}

/// Drop a reference to `object`, and its memory with the last one.
pub(super) fn release(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    object: u64,
) -> Result<u32> {
    let left = state.webview2().release(object);
    if left == 0 {
        // The block starts with the vtable.
        let block = read_u64(engine, object)?;
        super::free_block(state, block);
    }
    Ok(left)
}

/// What a getter gives.
enum Out {
    Flag(bool),
    Number(u32),
    Wide(u64),
    Text(String),
    Object(Object),
}

/// Dispatch a method of one of these objects.
pub(super) fn dispatch(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = this_pointer(ctx)?;
    let Some(object) = ctx.state.webview2().args.get_mut(&this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let iid = object.interface().2;
    match slot {
        0 => return query_interface(ctx, &[iid]),
        1 => {
            let refs = ctx.state.webview2().add_ref(this);
            return ctx.finish(u64::from(refs));
        }
        2 => {
            let refs = release(&mut *ctx.engine, ctx.state, this)?;
            return ctx.finish(u64::from(refs));
        }
        _ => {}
    }
    let out = match (object, slot) {
        (Object::Message { source, .. }, 3) => Out::Text(source.clone()),
        (Object::Message { json, .. }, 4) => Out::Text(json.clone()),
        (Object::Message { text, .. }, 5) => match text {
            Some(text) => Out::Text(text.clone()),
            None => return ctx.finish(E_INVALIDARG),
        },
        (Object::Starting { url, .. } | Object::NewWindow { url, .. }, 3) => Out::Text(url.clone()),
        (Object::Starting { user, .. }, 4) | (Object::NewWindow { user, .. }, 8) => {
            Out::Flag(*user)
        }
        (Object::Starting { .. }, 5) => Out::Flag(false),
        (Object::Starting { cancel, .. }, 7) => Out::Flag(*cancel),
        (Object::Starting { cancel, .. }, 8) => {
            *cancel = flag_arg(&mut *ctx.engine)?;
            return ctx.finish(S_OK);
        }
        (Object::Starting { navigation, .. }, 9)
        | (Object::ContentLoaded { navigation }, 3)
        | (Object::Completed { navigation, .. }, 5) => Out::Wide(*navigation),
        (Object::SourceChanged, 3) => Out::Flag(true),
        (Object::Completed { success, .. }, 3) => Out::Flag(*success),
        // COREWEBVIEW2_WEB_ERROR_STATUS_UNKNOWN
        (Object::Completed { .. }, 4) => Out::Number(0),
        // A window of the program's own for the page, which this has no use for.
        (Object::NewWindow { handled, .. }, 4) => {
            *handled = true;
            return ctx.finish(S_OK);
        }
        (Object::NewWindow { .. }, 5) => Out::Wide(0),
        (Object::NewWindow { handled, .. }, 6) => {
            *handled = flag_arg(&mut *ctx.engine)?;
            return ctx.finish(S_OK);
        }
        (Object::NewWindow { handled, .. }, 7) => Out::Flag(*handled),
        (Object::Resource { asked, .. }, 3) => Out::Object(Object::Request(Arc::clone(asked))),
        (Object::Resource { .. }, 4) => Out::Wide(0),
        (Object::Resource { .. }, 5) => return put_response(ctx, this),
        (Object::Resource { deferred, .. }, 6) | (Object::NewWindow { deferred, .. }, 9) => {
            *deferred = true;
            // It answers for `this`, which must live until then.
            ctx.state.webview2().add_ref(this);
            Out::Object(Object::Deferral(this))
        }
        // COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL
        (Object::Resource { .. }, 7) => Out::Number(0),
        (Object::Deferral(args), 3) => {
            let args = std::mem::take(args);
            if args != 0 {
                events::settle(ctx.state, args);
                release(&mut *ctx.engine, ctx.state, args)?;
            }
            return ctx.finish(S_OK);
        }
        (Object::Request(request), 3) => Out::Text(request.url.clone()),
        (Object::Request(request), 5) => Out::Text(request.method.clone()),
        // shortcut: a request's body is not given to the program, add a guest
        // IStream when a page posts to it.
        (Object::Request(_), 7) => Out::Wide(0),
        (Object::Request(request), 9) => Out::Object(Object::Headers(Arc::clone(request))),
        (Object::Headers(request), 3) => {
            let request = Arc::clone(request);
            let name = wide_arg(ctx, 1)?;
            let mut fields = request.headers.iter();
            let Some((_, value)) = fields.find(|(known, _)| known.eq_ignore_ascii_case(&name))
            else {
                return ctx.finish(ELEMENT_NOT_FOUND);
            };
            return give(ctx, 2, Out::Text(value.clone()));
        }
        (Object::Headers(request), 5) => {
            let request = Arc::clone(request);
            let name = wide_arg(ctx, 1)?;
            let mut names = request.headers.iter().map(|(known, _)| known);
            let known = names.any(|known| known.eq_ignore_ascii_case(&name));
            return give(ctx, 2, Out::Flag(known));
        }
        (Object::Headers(request), 8) => Out::Object(Object::Iterator(Arc::clone(request), 0)),
        (Object::Iterator(request, at), 3) => {
            let Some((name, value)) = request.headers.get(*at).cloned() else {
                return ctx.finish(ELEMENT_NOT_FOUND);
            };
            let Ok(out) = out_pointer(ctx, 1)? else {
                return ctx.finish(E_POINTER);
            };
            let code = write_out_wide_string(ctx, out, &name)?;
            if code != S_OK {
                return ctx.finish(code);
            }
            return give(ctx, 2, Out::Text(value));
        }
        (Object::Iterator(request, at), 4) => Out::Flag(*at < request.headers.len()),
        (Object::Iterator(request, at), 5) => {
            *at += 1;
            Out::Flag(*at < request.headers.len())
        }
        (Object::Response { response, .. }, 6) => Out::Number(u32::from(response.status)),
        (Object::Response { response, .. }, 7) => {
            response.status = u16::try_from(arg(&mut *ctx.engine, 1)?).unwrap_or(500);
            return ctx.finish(S_OK);
        }
        (Object::Response { reason, .. }, 8) => Out::Text(reason.clone()),
        (Object::Profile(_), 3) => Out::Text("Default".to_owned()),
        (Object::Profile(_), 4) => Out::Flag(false),
        (Object::Profile(scheme), 8) => Out::Number(*scheme),
        // shortcut: pages follow the scheme of macOS, set the view's appearance
        // when a program needs another one.
        (Object::Profile(scheme), 9) => {
            *scheme = u32::try_from(arg(&mut *ctx.engine, 1)? & 0xffff_ffff).unwrap_or(0);
            return ctx.finish(S_OK);
        }
        _ => return ctx.finish(E_NOTIMPL),
    };
    give(ctx, 1, out)
}

/// `HRESULT_FROM_WIN32(ERROR_NOT_FOUND)`.
const ELEMENT_NOT_FOUND: u64 = 0x8007_0490;

fn flag_arg(engine: &mut dyn CpuEngine) -> Result<bool> {
    let value = arg(engine, 1).context("read a BOOL argument")?;
    Ok(value & 0xffff_ffff != 0)
}

/// Store `value` through the pointer that is argument `index`.
fn give(ctx: &mut HandlerContext<'_>, index: usize, value: Out) -> Result<WinApiHandlerResult> {
    let Ok(out) = out_pointer(ctx, index)? else {
        return ctx.finish(E_POINTER);
    };
    let code = match value {
        Out::Flag(value) => {
            write_u32(&mut *ctx.engine, out, u32::from(value))?;
            S_OK
        }
        Out::Number(value) => {
            write_u32(&mut *ctx.engine, out, value)?;
            S_OK
        }
        Out::Wide(value) => {
            write_u64(&mut *ctx.engine, out, value)?;
            S_OK
        }
        Out::Text(value) => write_out_wide_string(ctx, out, &value)?,
        Out::Object(value) => {
            let object = alloc(ctx, value)?;
            return hand_out(ctx, object, out);
        }
    };
    ctx.finish(code)
}

/// `WebResourceRequestedEventArgs::put_Response`.
fn put_response(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let given = arg(&mut *ctx.engine, 1).context("read a response")?;
    let args = &mut ctx.state.webview2().args;
    let given = match args.get(&given) {
        Some(Object::Response { response, .. }) => Some(response.clone()),
        _ => None,
    };
    if let Some(Object::Resource { response, .. }) = args.get_mut(&this) {
        *response = given;
    }
    ctx.finish(S_OK)
}

/// `ICoreWebView2_13::get_Profile`.
pub(super) fn profile(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    give(ctx, 1, Out::Object(Object::Profile(0)))
}

// ── CreateWebResourceResponse ───────────────────────────────────────────

/// How much of a body one `IStream::Read` gets.
const PIECE: u32 = 0x1_0000;

const STREAM: u64 = 0x00;
const BUFFER: u64 = 0x08;
const COUNT: u64 = 0x10;
const COUNT_POINTER: u64 = 0x18;

/// `IStream::Seek(0, STREAM_SEEK_SET, NULL)`, as a program writes the body and
/// leaves the stream at its end, then `IStream::Read(buffer, PIECE, &count)` until
/// it gives nothing.
const READ_BODY: &[Step] = &[
    Step::Host(|engine, _, frame| {
        write_u64(engine, frame.scratch + STREAM, frame.seeds[2])?;
        Ok(Verdict::Continue)
    }),
    Step::Call {
        object: STREAM,
        slot: 5,
        args: [
            Arg::Scratch(STREAM),
            Arg::Value(0),
            Arg::Value(0),
            Arg::Value(0),
        ],
        check: Check::Ignore,
    },
    Step::Host(|engine, _, frame| {
        write_u64(engine, frame.scratch + BUFFER, frame.seeds[1])?;
        write_u64(engine, frame.scratch + COUNT, 0)?;
        write_u64(engine, frame.scratch + COUNT_POINTER, frame.scratch + COUNT)?;
        Ok(Verdict::Continue)
    }),
    Step::Call {
        object: STREAM,
        slot: 3,
        args: [
            Arg::Scratch(STREAM),
            Arg::Scratch(BUFFER),
            Arg::Value(PIECE as u64),
            Arg::Scratch(COUNT_POINTER),
        ],
        check: Check::Ignore,
    },
    Step::Host(keep_piece),
];

/// The step of [`READ_BODY`] that prepares the next `Read`.
const NEXT_PIECE: usize = 2;

fn keep_piece(
    engine: &mut dyn CpuEngine,
    state: &mut WinApiState,
    frame: &CallFrame,
) -> Result<Verdict> {
    let [object, buffer, ..] = frame.seeds;
    let count = read_u32(engine, frame.scratch + COUNT)?.min(PIECE);
    if count == 0 {
        super::free_block(state, buffer);
        return Ok(Verdict::Continue);
    }
    let mut piece = vec![0; count as usize];
    read_bytes(engine, buffer, &mut piece)?;
    if let Some(Object::Response { response, .. }) = state.webview2().args.get_mut(&object) {
        response.body.append(&mut piece);
    }
    Ok(Verdict::Jump(NEXT_PIECE))
}

/// `ICoreWebView2Environment::CreateWebResourceResponse(content, status, reason,
/// headers, out)`.
///
/// shortcut: the body is read here, so what a program adds to the stream later is
/// lost; read it in `put_Response` when one does.
pub(super) fn create_response(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    if guest_call::in_flight(ctx)?.is_none() {
        let content = arg(&mut *ctx.engine, 1).context("read a response's content")?;
        let status = arg(&mut *ctx.engine, 2).context("read a response's status")?;
        let reason = wide_arg(ctx, 3)?;
        let headers = wide_arg(ctx, 4)?;
        let Ok(out) = out_pointer(ctx, 5)? else {
            return ctx.finish(E_POINTER);
        };
        let response = Response {
            status: u16::try_from(status & 0xffff_ffff).unwrap_or(500),
            headers: header_fields(&headers),
            body: Vec::new(),
        };
        let Some(object) = alloc(ctx, Object::Response { reason, response })? else {
            return ctx.finish(E_OUTOFMEMORY);
        };
        write_u64(&mut *ctx.engine, out, object)?;
        if content == 0 {
            return ctx.finish(S_OK);
        }
        let buffer = super::alloc_block(ctx, u64::from(PIECE));
        if buffer == 0 {
            return ctx.finish(E_OUTOFMEMORY);
        }
        let _frame = guest_call::open(ctx, [object, buffer, content, 0])?;
    }
    match guest_call::drive(ctx, READ_BODY)? {
        Outcome::Pending(pending) => Ok(pending),
        Outcome::Done { .. } => ctx.finish(S_OK),
    }
}

/// `Name: value` lines.
pub(super) fn header_fields(text: &str) -> Vec<(String, String)> {
    let pairs = text.lines().filter_map(|line| line.split_once(':'));
    let trimmed = pairs.map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()));
    trimmed.filter(|(name, _)| !name.is_empty()).collect()
}
