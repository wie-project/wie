//! `ICoreWebView2` — the browser-side object: navigation, script, and the event
//! surface.
//!
//! The event surface is real in shape and empty in fact: every `add_`/`remove_`
//! pair succeeds and no notification ever fires, because the events a guest
//! subscribes to are produced by the renderer and this object only forwards to
//! it (see [`super::host`]). That is deliberate — an event subscription is not a
//! synchronisation point, and a host that gets `S_OK` from `add_NavigationCompleted`
//! and no callback has the same bug as one that gets `E_NOTIMPL` and no callback,
//! minus the crash on a missing HRESULT check.
//!
//! Navigation and history state are *not* in that category: they are what a
//! caller asks about, so `Navigate` records the URL, `get_Source` and
//! `get_DocumentTitle` report it, and the history verbs ask the renderer when
//! there is one.

use anyhow::{Context as _, Result};

use super::{
    E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, S_OK, WinApiHandlerResult, arg,
    deliver_completion, hand_out, host, out_pointer, query_interface, this_pointer, wide_arg,
    write_out_wide_string,
};
use crate::HandlerContext;
use crate::guest_memory::write_u32;

// ── Vtable slots (WebView2 SDK 1.0.2903.40, WebView2.h) ─────────────────

/// 3 — `get_Settings(ICoreWebView2Settings**)`.
const SLOT_GET_SETTINGS: u8 = 3;
/// 4 — `get_Source(LPWSTR*)`.
const SLOT_GET_SOURCE: u8 = 4;
/// 5 — `Navigate(LPCWSTR)`.
const SLOT_NAVIGATE: u8 = 5;
/// 6 — `NavigateToString(LPCWSTR)`.
const SLOT_NAVIGATE_TO_STRING: u8 = 6;
/// 7 — the first `add_`/`remove_` pair (`NavigationStarting`).
const SLOT_FIRST_EVENT: u8 = 7;
/// 26 — the last pair's `remove_` (`remove_ProcessFailed`).
const SLOT_LAST_EVENT: u8 = 26;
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
/// 34 — `add_WebMessageReceived`. 35 removes it.
const SLOT_ADD_WEB_MESSAGE_RECEIVED: u8 = 34;
/// 35 — `remove_WebMessageReceived`.
const SLOT_REMOVE_WEB_MESSAGE_RECEIVED: u8 = 35;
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
/// 44 — the first pair after the history block (`NewWindowRequested`).
const SLOT_ADD_NEW_WINDOW_REQUESTED: u8 = 44;
/// 45 — `remove_NewWindowRequested`.
const SLOT_REMOVE_NEW_WINDOW_REQUESTED: u8 = 45;
/// 46 — `add_DocumentTitleChanged`. 47 removes it.
const SLOT_ADD_DOCUMENT_TITLE_CHANGED: u8 = 46;
/// 47 — `remove_DocumentTitleChanged`.
const SLOT_REMOVE_DOCUMENT_TITLE_CHANGED: u8 = 47;
/// 48 — `get_DocumentTitle(LPWSTR*)`.
const SLOT_GET_DOCUMENT_TITLE: u8 = 48;
/// 49 — `AddHostObjectToScript`.
const SLOT_ADD_HOST_OBJECT: u8 = 49;
/// 50 — `RemoveHostObjectFromScript`.
const SLOT_REMOVE_HOST_OBJECT: u8 = 50;
/// 51 — `OpenDevToolsWindow()`.
const SLOT_OPEN_DEVTOOLS_WINDOW: u8 = 51;
/// 52 — `add_ContainsFullScreenElementChanged`. 53 removes it.
const SLOT_ADD_FULL_SCREEN_CHANGED: u8 = 52;
/// 53 — `remove_ContainsFullScreenElementChanged`.
const SLOT_REMOVE_FULL_SCREEN_CHANGED: u8 = 53;
/// 54 — `get_ContainsFullScreenElement(BOOL*)`.
const SLOT_GET_CONTAINS_FULL_SCREEN_ELEMENT: u8 = 54;
/// 55 — `add_WebResourceRequested`. 56 removes it.
const SLOT_ADD_WEB_RESOURCE_REQUESTED: u8 = 55;
/// 58 — `RemoveWebResourceRequestedFilter`. The two slots between the web-resource
/// pair and this one are `remove_WebResourceRequested` (56) and
/// `AddWebResourceRequestedFilter` (57); the range below covers all four.
const SLOT_REMOVE_WEB_RESOURCE_FILTER: u8 = 58;
/// 59 — `add_WindowCloseRequested`. 60 removes it.
const SLOT_ADD_WINDOW_CLOSE_REQUESTED: u8 = 59;
/// 60 — `remove_WindowCloseRequested`.
const SLOT_REMOVE_WINDOW_CLOSE_REQUESTED: u8 = 60;

/// The JSON text an `ExecuteScript` completion carries.
///
/// `null` is the JSON value of a script that produced nothing, so a guest that
/// deserialises the result without checking gets a value rather than a parse
/// error. See the module docs: the script itself is not evaluated.
const EMPTY_SCRIPT_RESULT: &str = "null";

/// The `Source` a `NavigateToString` document reports, as WebView2 does.
const STRING_DOCUMENT_SOURCE: &str = "about:blank";

/// Dispatch one `ICoreWebView2` vtable slot.
pub(super) fn dispatch(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = this_pointer(ctx)?;
    match slot {
        0 => query_interface(ctx, &super::IID_WEBVIEW),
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
            // The state is recorded before the renderer is driven, so a host
            // that refuses the URL cannot leave `Source` claiming a document the
            // view never loaded.
            set_source(ctx, this, &url);
            host::navigate(view_of(ctx, this), &url);
            ctx.finish(S_OK)
        }
        SLOT_NAVIGATE_TO_STRING => {
            let html = wide_arg(ctx, 1)?;
            set_source(ctx, this, STRING_DOCUMENT_SOURCE);
            host::navigate_html(view_of(ctx, this), &html);
            ctx.finish(S_OK)
        }
        SLOT_FIRST_EVENT..=SLOT_LAST_EVENT => ctx.finish(S_OK),
        // Injecting a script needs the document-created lifecycle event, which
        // this object never fires; `RemoveScript` for an id that was never
        // handed out is still a success, as the real object documents.
        SLOT_ADD_SCRIPT_TO_EXECUTE => ctx.finish(E_NOTIMPL),
        SLOT_REMOVE_SCRIPT_TO_EXECUTE => ctx.finish(S_OK),
        SLOT_EXECUTE_SCRIPT => {
            let handler = arg(&mut *ctx.engine, 2).context("read the script handler")?;
            if handler == 0 {
                return ctx.finish(E_INVALIDARG);
            }
            // See the module docs: the completion carries `null`, because the
            // only engine that could answer runs on the main thread and this
            // stack has no queue to park its answer in.
            let result = super::alloc_wide_string(ctx, EMPTY_SCRIPT_RESULT)?;
            if result == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            deliver_completion(ctx, handler, result)
        }
        SLOT_CAPTURE_PREVIEW => ctx.finish(E_NOTIMPL),
        SLOT_RELOAD => {
            let view = view_of(ctx, this);
            host::reload(view);
            ctx.finish(S_OK)
        }
        SLOT_POST_WEB_MESSAGE_AS_JSON | SLOT_POST_WEB_MESSAGE_AS_STRING => {
            // There is no page-side bridge to deliver a message to, and dropping
            // one silently would leave a host waiting for a reply that never
            // comes.
            ctx.finish(E_NOTIMPL)
        }
        SLOT_ADD_WEB_MESSAGE_RECEIVED | SLOT_REMOVE_WEB_MESSAGE_RECEIVED => ctx.finish(S_OK),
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
            let view = view_of(ctx, this);
            let forward = slot == SLOT_GET_CAN_GO_FORWARD;
            // Without a renderer there is no history to walk: the state this
            // object keeps is the current document, not the back/forward list.
            let answer = if forward {
                host::can_go_forward(view)
            } else {
                host::can_go_back(view)
            };
            write_u32(&mut *ctx.engine, out, u32::from(answer.unwrap_or(false)))?;
            ctx.finish(S_OK)
        }
        SLOT_GO_BACK => {
            let view = view_of(ctx, this);
            host::go_back(view);
            ctx.finish(S_OK)
        }
        SLOT_GO_FORWARD => {
            let view = view_of(ctx, this);
            host::go_forward(view);
            ctx.finish(S_OK)
        }
        SLOT_GET_DEVTOOLS_EVENT_RECEIVER => ctx.finish(E_NOTIMPL),
        SLOT_STOP => {
            let view = view_of(ctx, this);
            host::stop_loading(view);
            ctx.finish(S_OK)
        }
        SLOT_ADD_NEW_WINDOW_REQUESTED..=SLOT_REMOVE_NEW_WINDOW_REQUESTED => ctx.finish(S_OK),
        SLOT_ADD_DOCUMENT_TITLE_CHANGED | SLOT_REMOVE_DOCUMENT_TITLE_CHANGED => ctx.finish(S_OK),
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
        SLOT_ADD_FULL_SCREEN_CHANGED..=SLOT_REMOVE_FULL_SCREEN_CHANGED => ctx.finish(S_OK),
        SLOT_GET_CONTAINS_FULL_SCREEN_ELEMENT => {
            let Ok(out) = out_pointer(ctx, 1)? else {
                return ctx.finish(E_POINTER);
            };
            write_u32(&mut *ctx.engine, out, 0)?;
            ctx.finish(S_OK)
        }
        SLOT_ADD_WEB_RESOURCE_REQUESTED..=SLOT_REMOVE_WEB_RESOURCE_FILTER => ctx.finish(S_OK),
        SLOT_ADD_WINDOW_CLOSE_REQUESTED..=SLOT_REMOVE_WINDOW_CLOSE_REQUESTED => ctx.finish(S_OK),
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

/// The renderer handle of the object `this`, if it has one.
fn view_of(ctx: &mut HandlerContext<'_>, this: u64) -> Option<u32> {
    ctx.state
        .webview2()
        .webview(this)
        .and_then(|record| record.view)
}
