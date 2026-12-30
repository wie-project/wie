//! `ICoreWebView2Environment` and the four `WebView2Loader.dll` exports.
//!
//! The environment is the object a host creates first: it reports the browser
//! version and creates controllers. The loader's own two creation exports differ
//! only in how many arguments they carry — `CreateCoreWebView2Environment` is
//! the `WithOptions` call with an empty options list — so both land in one
//! implementation here, and the two version exports are the pure functions a
//! guest uses to decide whether the installed runtime is new enough.

use anyhow::{Context as _, Result};

use super::host::compare_versions;
use super::{
    E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, ENVIRONMENT_SLOTS, IFACE_ENVIRONMENT, S_OK,
    WinApiHandlerResult, alloc_object, arg, completion_reentry, deliver_completion, out_pointer,
    query_interface, this_pointer, wide_arg, write_out_wide_string,
};
use crate::{HandlerContext, guest_memory::write_i32};

// ── Vtable slots (WebView2 SDK 1.0.2903.40, WebView2.h) ─────────────────
//
// Named rather than numeric so the match below reads as the interface does.
// `IUnknown` is slots 0..=2 and is handled by `super::query_interface` and the
// reference counter.

/// 3 — `CreateCoreWebView2Controller(handler)`.
const SLOT_CREATE_CONTROLLER: u8 = 3;
/// 4 — `CreateWebResourceResponse`.
const SLOT_CREATE_WEB_RESOURCE_RESPONSE: u8 = 4;
/// 5 — `get_BrowserVersionString(LPWSTR*)`.
const SLOT_GET_BROWSER_VERSION_STRING: u8 = 5;
/// 6 — `add_NewBrowserVersionAvailable`.
const SLOT_ADD_VERSION_AVAILABLE: u8 = 6;
/// 7 — `remove_NewBrowserVersionAvailable`.
const SLOT_REMOVE_VERSION_AVAILABLE: u8 = 7;

/// Dispatch one `ICoreWebView2Environment` vtable slot.
pub(super) fn dispatch(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = this_pointer(ctx)?;
    match slot {
        0 => query_interface(ctx, super::IIDS_ENVIRONMENT),
        1 => {
            let refs = ctx.state.webview2().add_ref(this);
            ctx.finish(u64::from(refs))
        }
        2 => {
            let refs = ctx.state.webview2().release(this);
            ctx.finish(u64::from(refs))
        }
        SLOT_CREATE_CONTROLLER => {
            if let Some(done) = completion_reentry(ctx)? {
                return Ok(done);
            }
            let parent = arg(&mut *ctx.engine, 1).context("read the parent window")?;
            let handler = arg(&mut *ctx.engine, 2).context("read the controller handler")?;
            if handler == 0 {
                return ctx.finish(E_INVALIDARG);
            }
            super::controller::create(ctx, this, parent, handler)
        }
        SLOT_CREATE_WEB_RESOURCE_RESPONSE => super::args::create_response(ctx),
        SLOT_GET_BROWSER_VERSION_STRING => {
            let Ok(out) = out_pointer(ctx, 1)? else {
                return ctx.finish(E_POINTER);
            };
            let version = ctx.state.webview2().browser_version().to_owned();
            let code = write_out_wide_string(ctx, out, &version)?;
            ctx.finish(code)
        }
        // There is one runtime per session and it does not update under the
        // guest, so the event never fires — but subscribing is not an error.
        SLOT_ADD_VERSION_AVAILABLE | SLOT_REMOVE_VERSION_AVAILABLE => ctx.finish(S_OK),
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── Exports ─────────────────────────────────────────────────────────────

/// `CreateCoreWebView2Environment(browserExecutableFolder, userDataFolder,
/// handler)` — the two-folder overload, with no options object.
pub(super) fn create(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    if let Some(done) = completion_reentry(ctx)? {
        return Ok(done);
    }
    let handler = arg(&mut *ctx.engine, 2).context("read the completion handler")?;
    if handler == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    create_environment(ctx, handler)
}

/// `CreateCoreWebView2EnvironmentWithOptions(browserExecutableFolder,
/// userDataFolder, options, handler)`.
pub(super) fn create_with_options(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    if let Some(done) = completion_reentry(ctx)? {
        return Ok(done);
    }
    let handler = arg(&mut *ctx.engine, 3).context("read the completion handler")?;
    if handler == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    // `browserExecutableFolder`, `userDataFolder` and `options` are accepted and
    // not stored: WIE ships its own engine and its own user-data location, and
    // an options object only cannot change that. Reading *no* argument here is
    // deliberate — a NULL folder is legal, and an options object is a guest COM
    // object WIE would have to call back into to learn anything.
    create_environment(ctx, handler)
}

/// `CreateWebViewEnvironmentWithOptionsInternal(checkRunningInstance,
/// runtimeType, userDataFolder, options, handler)` of the runtime's own DLL.
pub(super) fn create_internal(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    if let Some(done) = completion_reentry(ctx)? {
        return Ok(done);
    }
    let handler = arg(&mut *ctx.engine, 4).context("read the completion handler")?;
    if handler == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    create_environment(ctx, handler)
}

/// `GetAvailableCoreWebView2BrowserVersionString(folder, LPWSTR* version)`.
pub(super) fn browser_version(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let Ok(out) = out_pointer(ctx, 1)? else {
        return ctx.finish(E_POINTER);
    };
    let version = ctx.state.webview2().browser_version().to_owned();
    let code = write_out_wide_string(ctx, out, &version)?;
    ctx.finish(code)
}

/// `CompareBrowserVersions(v1, v2, int* result)`.
pub(super) fn compare_versions_export(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let left_pointer = arg(&mut *ctx.engine, 0).context("read the first version")?;
    let right_pointer = arg(&mut *ctx.engine, 1).context("read the second version")?;
    if left_pointer == 0 || right_pointer == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let Ok(out) = out_pointer(ctx, 2)? else {
        return ctx.finish(E_POINTER);
    };
    let left = wide_arg(ctx, 0)?;
    let right = wide_arg(ctx, 1)?;
    write_i32(&mut *ctx.engine, out, compare_versions(&left, &right))?;
    ctx.finish(S_OK)
}

/// Create the environment object and hand it to `handler`.
fn create_environment(ctx: &mut HandlerContext<'_>, handler: u64) -> Result<WinApiHandlerResult> {
    let Some(environment) = alloc_object(ctx, IFACE_ENVIRONMENT, ENVIRONMENT_SLOTS)? else {
        return ctx.finish(E_OUTOFMEMORY);
    };
    deliver_completion(ctx, handler, environment)
}
