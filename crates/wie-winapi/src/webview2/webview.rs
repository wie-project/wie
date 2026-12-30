//! `ICoreWebView2` — the browser-side object: navigation, script, and the event
//! surface.
//!
//! The page runs on the host's main thread and answers later, so a call here
//! starts something and an event tells its end (see [`super::events`]). What a
//! getter reports is the state after the last event the program dispatched, which
//! is what WebView2 promises.

use anyhow::{Context as _, Result};

use super::{
    E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, Handler, S_OK, WebViewHandle,
    WinApiHandlerResult, arg, completion_reentry, deliver_completion, hand_out, out_pointer,
    query_interface, this_pointer, wide_arg, write_out_wide_string,
};
use crate::HandlerContext;
use crate::guest_memory::{write_u32, write_u64};

// ── Vtable slots (WebView2 SDK 1.0.2903.40, WebView2.h) ─────────────────

/// 3 — `get_Settings(ICoreWebView2Settings**)`.
const SLOT_GET_SETTINGS: u8 = 3;
/// 4 — `get_Source(LPWSTR*)`.
const SLOT_GET_SOURCE: u8 = 4;
/// 5 — `Navigate(LPCWSTR)`.
const SLOT_NAVIGATE: u8 = 5;
/// 6 — `NavigateToString(LPCWSTR)`.
const SLOT_NAVIGATE_TO_STRING: u8 = 6;
/// 27 — `AddScriptToExecuteOnDocumentCreated`.
const SLOT_ADD_SCRIPT_TO_EXECUTE: u8 = 27;
/// 28 — `RemoveScriptToExecuteOnDocumentCreated`.
const SLOT_REMOVE_SCRIPT_TO_EXECUTE: u8 = 28;
/// 29 — `ExecuteScript(LPCWSTR, handler)`.
const SLOT_EXECUTE_SCRIPT: u8 = 29;
/// 30 — `CapturePreview`.
const SLOT_CAPTURE_PREVIEW: u8 = 30;
/// 31 — `Reload()`.
const SLOT_RELOAD: u8 = 31;
/// 32 — `PostWebMessageAsJson(LPCWSTR)`.
const SLOT_POST_WEB_MESSAGE_AS_JSON: u8 = 32;
/// 33 — `PostWebMessageAsString(LPCWSTR)`.
const SLOT_POST_WEB_MESSAGE_AS_STRING: u8 = 33;
/// 36 — `CallDevToolsProtocolMethod`.
const SLOT_CALL_DEVTOOLS_PROTOCOL_METHOD: u8 = 36;
/// 37 — `get_BrowserProcessId(UINT32*)`.
const SLOT_GET_BROWSER_PROCESS_ID: u8 = 37;
/// 38 — `get_CanGoBack(BOOL*)`.
const SLOT_GET_CAN_GO_BACK: u8 = 38;
/// 39 — `get_CanGoForward(BOOL*)`.
const SLOT_GET_CAN_GO_FORWARD: u8 = 39;
/// 40 — `GoBack()`.
const SLOT_GO_BACK: u8 = 40;
/// 41 — `GoForward()`.
const SLOT_GO_FORWARD: u8 = 41;
/// 42 — `GetDevToolsProtocolEventReceiver`.
const SLOT_GET_DEVTOOLS_EVENT_RECEIVER: u8 = 42;
/// 43 — `Stop()`.
const SLOT_STOP: u8 = 43;
/// 48 — `get_DocumentTitle(LPWSTR*)`.
const SLOT_GET_DOCUMENT_TITLE: u8 = 48;
/// 49 — `AddHostObjectToScript`.
const SLOT_ADD_HOST_OBJECT: u8 = 49;
/// 50 — `RemoveHostObjectFromScript`.
const SLOT_REMOVE_HOST_OBJECT: u8 = 50;
/// 51 — `OpenDevToolsWindow()`.
const SLOT_OPEN_DEVTOOLS_WINDOW: u8 = 51;
/// 54 — `get_ContainsFullScreenElement(BOOL*)`.
const SLOT_GET_CONTAINS_FULL_SCREEN_ELEMENT: u8 = 54;
/// 57 — `AddWebResourceRequestedFilter(LPCWSTR, context)`.
const SLOT_ADD_WEB_RESOURCE_FILTER: u8 = 57;
/// 58 — `RemoveWebResourceRequestedFilter(LPCWSTR, context)`.
const SLOT_REMOVE_WEB_RESOURCE_FILTER: u8 = 58;
/// 67 — `ICoreWebView2_2::get_Environment(ICoreWebView2Environment**)`.
const SLOT_GET_ENVIRONMENT: u8 = 67;
/// 105 — `ICoreWebView2_13::get_Profile(ICoreWebView2Profile**)`.
const SLOT_GET_PROFILE: u8 = 105;

/// The slots of the `add_` methods up to `ICoreWebView2_13`. The `remove_` of each
/// is the next slot.
const ADD_HANDLER_SLOTS: &[u8] = &[
    7, 9, 11, 13, 15, 17, 19, 21, 23, 25, 34, 44, 46, 52, 55, 59, 61, 64, 73, 75, 77, 81, 85, 88,
    97, 100, 102,
];

/// The JSON text an `ExecuteScript` completion carries when there is no page.
const EMPTY_SCRIPT_RESULT: &str = "null";

/// The `Source` a `NavigateToString` document reports, as WebView2 does.
const STRING_DOCUMENT_SOURCE: &str = "about:blank";

/// Dispatch one `ICoreWebView2` vtable slot.
pub(super) fn dispatch(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = this_pointer(ctx)?;
    if ADD_HANDLER_SLOTS.contains(&slot) {
        return add_handler(ctx, this, slot);
    }
    if ADD_HANDLER_SLOTS.contains(&slot.wrapping_sub(1)) {
        return remove_handler(ctx, this, slot.wrapping_sub(1));
    }
    match slot {
        0 => query_interface(ctx, super::IIDS_WEBVIEW),
        1 => {
            let refs = ctx.state.webview2().add_ref(this);
            ctx.finish(u64::from(refs))
        }
        2 => {
            let refs = ctx.state.webview2().release(this);
            ctx.finish(u64::from(refs))
        }
        SLOT_GET_SETTINGS => {
            let Ok(out) = out_pointer(ctx, 1)? else {
                return ctx.finish(E_POINTER);
            };
            match ctx
                .state
                .webview2()
                .webview(this)
                .map(|record| record.settings)
            {
                Some(settings) => {
                    ctx.state.webview2().add_ref(settings);
                    hand_out(ctx, Some(settings), out)
                }
                None => hand_out(ctx, None, out),
            }
        }
        SLOT_GET_SOURCE => {
            let Ok(out) = out_pointer(ctx, 1)? else {
                return ctx.finish(E_POINTER);
            };
            let source = ctx
                .state
                .webview2()
                .webview(this)
                .map_or_else(String::new, |record| record.source.clone());
            let code = write_out_wide_string(ctx, out, &source)?;
            ctx.finish(code)
        }
        SLOT_NAVIGATE => {
            let url = wide_arg(ctx, 1)?;
            if url.is_empty() {
                return ctx.finish(E_INVALIDARG);
            }
            if let Some(view) = view_of(ctx, this)
                && view.navigate(&url).is_err()
            {
                return ctx.finish(E_INVALIDARG);
            }
            set_source(ctx, this, &url);
            ctx.finish(S_OK)
        }
        SLOT_NAVIGATE_TO_STRING => {
            let html = wide_arg(ctx, 1)?;
            set_source(ctx, this, STRING_DOCUMENT_SOURCE);
            if let Some(view) = view_of(ctx, this) {
                view.navigate_html(html);
            }
            ctx.finish(S_OK)
        }
        SLOT_ADD_SCRIPT_TO_EXECUTE => {
            if let Some(done) = completion_reentry(ctx)? {
                return Ok(done);
            }
            let script = wide_arg(ctx, 1)?;
            let handler = arg(&mut *ctx.engine, 2).context("read the script handler")?;
            let id = view_of(ctx, this).map_or(0, |view| view.add_script(script));
            if handler == 0 {
                return ctx.finish(S_OK);
            }
            let id = super::alloc_wide_string(ctx, &id.to_string())?;
            if id == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            deliver_completion(ctx, handler, id)
        }
        SLOT_REMOVE_SCRIPT_TO_EXECUTE => {
            let id = wide_arg(ctx, 1)?;
            if let (Some(view), Ok(id)) = (view_of(ctx, this), id.parse()) {
                view.remove_script(id);
            }
            ctx.finish(S_OK)
        }
        SLOT_EXECUTE_SCRIPT => {
            if let Some(done) = completion_reentry(ctx)? {
                return Ok(done);
            }
            let script = wide_arg(ctx, 1)?;
            let handler = arg(&mut *ctx.engine, 2).context("read the script handler")?;
            if let Some(view) = view_of(ctx, this) {
                view.execute(script, handler);
                // `ScriptDone` releases it.
                return if handler == 0 {
                    ctx.finish(S_OK)
                } else {
                    super::call_unknown(ctx, handler, super::ADD_REF_SLOT)
                };
            }
            if handler == 0 {
                return ctx.finish(S_OK);
            }
            let result = super::alloc_wide_string(ctx, EMPTY_SCRIPT_RESULT)?;
            if result == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            deliver_completion(ctx, handler, result)
        }
        SLOT_CAPTURE_PREVIEW => ctx.finish(E_NOTIMPL),
        SLOT_RELOAD => on_view(ctx, this, WebViewHandle::reload),
        SLOT_POST_WEB_MESSAGE_AS_JSON | SLOT_POST_WEB_MESSAGE_AS_STRING => {
            let message = wide_arg(ctx, 1)?;
            let message = if slot == SLOT_POST_WEB_MESSAGE_AS_STRING {
                json_string(&message)
            } else {
                message
            };
            on_view(ctx, this, |view| view.post_message(&message))
        }
        SLOT_CALL_DEVTOOLS_PROTOCOL_METHOD => ctx.finish(E_NOTIMPL),
        SLOT_GET_BROWSER_PROCESS_ID => {
            let Ok(out) = out_pointer(ctx, 1)? else {
                return ctx.finish(E_POINTER);
            };
            // There is no browser subprocess: the engine runs inside this
            // process, so its id is the honest answer.
            write_u32(&mut *ctx.engine, out, std::process::id())?;
            ctx.finish(S_OK)
        }
        SLOT_GET_CAN_GO_BACK | SLOT_GET_CAN_GO_FORWARD => {
            let Ok(out) = out_pointer(ctx, 1)? else {
                return ctx.finish(E_POINTER);
            };
            let record = ctx.state.webview2().webview(this);
            let answer = record.is_some_and(|record| {
                if slot == SLOT_GET_CAN_GO_FORWARD {
                    record.can_go_forward
                } else {
                    record.can_go_back
                }
            });
            write_u32(&mut *ctx.engine, out, u32::from(answer))?;
            ctx.finish(S_OK)
        }
        SLOT_GO_BACK => on_view(ctx, this, WebViewHandle::go_back),
        SLOT_GO_FORWARD => on_view(ctx, this, WebViewHandle::go_forward),
        SLOT_GET_DEVTOOLS_EVENT_RECEIVER => ctx.finish(E_NOTIMPL),
        SLOT_STOP => on_view(ctx, this, WebViewHandle::stop_loading),
        SLOT_GET_DOCUMENT_TITLE => {
            let Ok(out) = out_pointer(ctx, 1)? else {
                return ctx.finish(E_POINTER);
            };
            let title = ctx
                .state
                .webview2()
                .webview(this)
                .map_or_else(String::new, |record| record.title.clone());
            let code = write_out_wide_string(ctx, out, &title)?;
            ctx.finish(code)
        }
        SLOT_ADD_HOST_OBJECT => ctx.finish(E_NOTIMPL),
        SLOT_REMOVE_HOST_OBJECT => ctx.finish(S_OK),
        // There is no DevTools front end to open, and asking for one is not an
        // error a host can act on.
        SLOT_OPEN_DEVTOOLS_WINDOW => ctx.finish(S_OK),
        SLOT_GET_CONTAINS_FULL_SCREEN_ELEMENT => {
            let Ok(out) = out_pointer(ctx, 1)? else {
                return ctx.finish(E_POINTER);
            };
            write_u32(&mut *ctx.engine, out, 0)?;
            ctx.finish(S_OK)
        }
        SLOT_ADD_WEB_RESOURCE_FILTER => {
            let filter = wide_arg(ctx, 1)?;
            on_view(ctx, this, |view| view.add_filter(filter))
        }
        SLOT_REMOVE_WEB_RESOURCE_FILTER => {
            let filter = wide_arg(ctx, 1)?;
            on_view(ctx, this, |view| view.remove_filter(filter))
        }
        SLOT_GET_ENVIRONMENT => {
            let Ok(out) = out_pointer(ctx, 1)? else {
                return ctx.finish(E_POINTER);
            };
            let state = ctx.state.webview2();
            let environment = state.webview(this).map(|record| record.environment);
            let known = environment.filter(|environment| state.add_ref(*environment) != 0);
            hand_out(ctx, known, out)
        }
        SLOT_GET_PROFILE => super::args::profile(ctx),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// Record the document a navigation is about to load as this object's `Source`.
///
/// Written before the renderer is driven, so a host that refuses the URL never
/// leaves `Source` reporting a document the view did not load.
fn set_source(ctx: &mut HandlerContext<'_>, this: u64, url: &str) {
    if let Some(record) = ctx.state.webview2().webview_mut(this) {
        record.source = url.to_owned();
    }
}

/// The page of the object `this`, if it has one.
fn view_of(ctx: &mut HandlerContext<'_>, this: u64) -> Option<WebViewHandle> {
    ctx.state.webview2().webview(this)?.view
}

/// Do `act` with the page of `this`, if it has one, and answer `S_OK`.
fn on_view(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    act: impl FnOnce(WebViewHandle),
) -> Result<WinApiHandlerResult> {
    if let Some(view) = view_of(ctx, this) {
        act(view);
    }
    ctx.finish(S_OK)
}

/// `add_…(handler, EventRegistrationToken*)`.
fn add_handler(ctx: &mut HandlerContext<'_>, this: u64, event: u8) -> Result<WinApiHandlerResult> {
    if let Some(done) = completion_reentry(ctx)? {
        return Ok(done);
    }
    let object = arg(&mut *ctx.engine, 1).context("read an event handler")?;
    let out = arg(&mut *ctx.engine, 2).context("read an event token pointer")?;
    if object == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let Some(record) = ctx.state.webview2().webview_mut(this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let last = record.handlers.iter().map(|handler| handler.token).max();
    let token = last.unwrap_or(0) + 1;
    record.handlers.push(Handler {
        event,
        token,
        object,
    });
    if out != 0 {
        write_u64(&mut *ctx.engine, out, token)?;
    }
    super::call_unknown(ctx, object, super::ADD_REF_SLOT)
}

/// `remove_…(EventRegistrationToken)`.
fn remove_handler(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    event: u8,
) -> Result<WinApiHandlerResult> {
    if let Some(done) = completion_reentry(ctx)? {
        return Ok(done);
    }
    let token = arg(&mut *ctx.engine, 1).context("read an event token")?;
    let removed = ctx.state.webview2().webview_mut(this).and_then(|record| {
        let mut all = record.handlers.iter();
        let at = all.position(|known| (known.event, known.token) == (event, token))?;
        Some(record.handlers.remove(at))
    });
    match removed {
        Some(handler) => super::call_unknown(ctx, handler.object, super::RELEASE_SLOT),
        None => ctx.finish(S_OK),
    }
}

/// `text` as a JSON string.
pub(super) fn json_string(text: &str) -> String {
    let mut json = String::from('"');
    for char in text.chars() {
        match char {
            '"' | '\\' => json.extend(['\\', char]),
            '\0'..='\x1f' => json.push_str(&format!("\\u{:04x}", u32::from(char))),
            _ => json.push(char),
        }
    }
    json.push('"');
    json
}
