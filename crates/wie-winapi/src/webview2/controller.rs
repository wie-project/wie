//! `ICoreWebView2Controller` — the window-side object.
//!
//! A controller owns the `ICoreWebView2` a guest navigates with, and carries
//! what the host window needs: whether the view is visible, where it sits, its
//! zoom, and its parent `HWND`. Every one of those is state this module keeps and
//! mirrors into the host renderer through [`super::host`], so a getter answers
//! correctly whether or not a `WKWebView` exists.

use anyhow::{Context as _, Result};

use super::{
    ControllerRecord, E_FAIL, E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, IFACE_CONTROLLER,
    IFACE_SETTINGS, IFACE_WEBVIEW, Rect, S_OK, SettingsRecord, WebViewRecord, WinApiHandlerResult,
    alloc_object, arg, deliver_completion, host, out_pointer, query_interface, read_f64_arg,
    this_pointer,
};
use crate::HandlerContext;
use crate::guest_memory::{write_u32, write_u64};

// ── Vtable slots (WebView2 SDK 1.0.2903.40, WebView2.h) ─────────────────

/// 3 — `get_IsVisible(BOOL*)`.
const SLOT_GET_IS_VISIBLE: u8 = 3;
/// 4 — `put_IsVisible(BOOL)`.
const SLOT_PUT_IS_VISIBLE: u8 = 4;
/// 5 — `get_Bounds(RECT*)`.
const SLOT_GET_BOUNDS: u8 = 5;
/// 6 — `put_Bounds(const RECT*)`.
const SLOT_PUT_BOUNDS: u8 = 6;
/// 7 — `get_ZoomFactor(double*)`.
const SLOT_GET_ZOOM_FACTOR: u8 = 7;
/// 8 — `put_ZoomFactor(double)`.
const SLOT_PUT_ZOOM_FACTOR: u8 = 8;
/// 9 — `add_ZoomFactorChanged`. 10 removes it.
const SLOT_ADD_ZOOM_FACTOR_CHANGED: u8 = 9;
/// 10 — `remove_ZoomFactorChanged`.
const SLOT_REMOVE_ZOOM_FACTOR_CHANGED: u8 = 10;
/// 11 — `SetBoundsAndZoomFactor(const RECT*, double)`.
const SLOT_SET_BOUNDS_AND_ZOOM_FACTOR: u8 = 11;
/// 12 — `MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON)`.
const SLOT_MOVE_FOCUS: u8 = 12;
/// 13..=20 — the `MoveFocusRequested`, `GotFocus`, `LostFocus` and
/// `AcceleratorKeyPressed` `add_`/`remove_` pairs.
const SLOT_MOVE_FOCUS_REQUESTED: u8 = 13;
/// 20 — `remove_AcceleratorKeyPressed`.
const SLOT_REMOVE_ACCELERATOR_KEY_PRESSED: u8 = 20;
/// 21 — `get_ParentWindow(HWND*)`.
const SLOT_GET_PARENT_WINDOW: u8 = 21;
/// 22 — `put_ParentWindow(HWND)`.
const SLOT_PUT_PARENT_WINDOW: u8 = 22;
/// 23 — `NotifyParentWindowPositionChanged()`.
const SLOT_NOTIFY_PARENT_WINDOW_POSITION_CHANGED: u8 = 23;
/// 24 — `Close()`.
const SLOT_CLOSE: u8 = 24;
/// 25 — `get_CoreWebView2(ICoreWebView2**)`.
const SLOT_GET_CORE_WEBVIEW2: u8 = 25;

/// Dispatch one `ICoreWebView2Controller` vtable slot.
pub(super) fn dispatch(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = this_pointer(ctx)?;
    match slot {
        0 => query_interface(ctx, &super::IID_CONTROLLER),
        1 => {
            let refs = ctx.state.webview2().add_ref(this);
            ctx.finish(u64::from(refs))
        }
        2 => {
            let refs = ctx.state.webview2().release(this);
            ctx.finish(u64::from(refs))
        }
        SLOT_GET_IS_VISIBLE => {
            let Ok(out) = out_pointer(ctx, 1)? else {
                return ctx.finish(E_POINTER);
            };
            let visible = ctx
                .state
                .webview2()
                .controller(this)
                .is_some_and(|record| record.visible);
            write_u32(&mut *ctx.engine, out, u32::from(visible))?;
            ctx.finish(S_OK)
        }
        SLOT_PUT_IS_VISIBLE => {
            let visible = arg(&mut *ctx.engine, 1).context("read IsVisible")? != 0;
            let view = ctx.state.webview2().controller_mut(this).map(|record| {
                record.visible = visible;
                record.view
            });
            host::set_visible(view.flatten(), visible);
            ctx.finish(S_OK)
        }
        SLOT_GET_BOUNDS => {
            let Ok(out) = out_pointer(ctx, 1)? else {
                return ctx.finish(E_POINTER);
            };
            let bounds = ctx
                .state
                .webview2()
                .controller(this)
                .map_or_else(Rect::default, |record| record.bounds);
            bounds.write(&mut *ctx.engine, out)?;
            ctx.finish(S_OK)
        }
        SLOT_PUT_BOUNDS => {
            let rect_pointer = arg(&mut *ctx.engine, 1).context("read the Bounds pointer")?;
            if rect_pointer == 0 {
                return ctx.finish(E_INVALIDARG);
            }
            let bounds = Rect::read(ctx, rect_pointer)?;
            let view = ctx.state.webview2().controller_mut(this).map(|record| {
                record.bounds = bounds;
                record.view
            });
            host::set_bounds(view.flatten(), bounds);
            ctx.finish(S_OK)
        }
        SLOT_GET_ZOOM_FACTOR => {
            let Ok(out) = out_pointer(ctx, 1)? else {
                return ctx.finish(E_POINTER);
            };
            let zoom = ctx
                .state
                .webview2()
                .controller(this)
                .map_or(1.0, |record| record.zoom);
            crate::guest_memory::write_typed_copy(&mut *ctx.engine, out, zoom)?;
            ctx.finish(S_OK)
        }
        SLOT_PUT_ZOOM_FACTOR => {
            let zoom = read_f64_arg(ctx, 1)?;
            if let Some(record) = ctx.state.webview2().controller_mut(this) {
                record.zoom = zoom;
            }
            ctx.finish(S_OK)
        }
        // The zoom-changed notification never fires: nothing under this object
        // changes the zoom but the guest's own `put_ZoomFactor`, which already
        // knows. Subscribing stays a success, as the real object documents.
        SLOT_ADD_ZOOM_FACTOR_CHANGED | SLOT_REMOVE_ZOOM_FACTOR_CHANGED => ctx.finish(S_OK),
        SLOT_SET_BOUNDS_AND_ZOOM_FACTOR => {
            let rect_pointer = arg(&mut *ctx.engine, 1).context("read the Bounds pointer")?;
            if rect_pointer == 0 {
                return ctx.finish(E_INVALIDARG);
            }
            let bounds = Rect::read(ctx, rect_pointer)?;
            let zoom = read_f64_arg(ctx, 2)?;
            let view = ctx.state.webview2().controller_mut(this).map(|record| {
                record.bounds = bounds;
                record.zoom = zoom;
                record.view
            });
            host::set_bounds(view.flatten(), bounds);
            ctx.finish(S_OK)
        }
        // Focus moves are the host window's business; WebKit takes focus from
        // the view hierarchy it is installed in.
        SLOT_MOVE_FOCUS => ctx.finish(S_OK),
        SLOT_MOVE_FOCUS_REQUESTED..=SLOT_REMOVE_ACCELERATOR_KEY_PRESSED => ctx.finish(S_OK),
        SLOT_GET_PARENT_WINDOW => {
            let Ok(out) = out_pointer(ctx, 1)? else {
                return ctx.finish(E_POINTER);
            };
            let parent = ctx
                .state
                .webview2()
                .controller(this)
                .map_or(0, |record| record.parent_window);
            write_u64(&mut *ctx.engine, out, parent)?;
            ctx.finish(S_OK)
        }
        SLOT_PUT_PARENT_WINDOW => {
            let parent = arg(&mut *ctx.engine, 1).context("read the parent window")?;
            if let Some(record) = ctx.state.webview2().controller_mut(this) {
                record.parent_window = parent;
            }
            ctx.finish(S_OK)
        }
        // Moving the parent window does not move a `RECT`-positioned child, so
        // there is nothing to recompute; the real object only forwards this to
        // the browser process.
        SLOT_NOTIFY_PARENT_WINDOW_POSITION_CHANGED => ctx.finish(S_OK),
        SLOT_CLOSE => {
            // `Close` hides the view and stops the browser process; the object
            // itself lives until the guest releases it, which is the documented
            // two-step teardown. So: hide the host view, keep the records.
            let view = ctx.state.webview2().controller_mut(this).map(|record| {
                record.visible = false;
                record.view
            });
            host::set_visible(view.flatten(), false);
            ctx.finish(S_OK)
        }
        SLOT_GET_CORE_WEBVIEW2 => {
            let Ok(out) = out_pointer(ctx, 1)? else {
                return ctx.finish(E_POINTER);
            };
            let Some(webview) = ctx
                .state
                .webview2()
                .controller(this)
                .map(|record| record.webview)
            else {
                return ctx.finish(E_FAIL);
            };
            // `get_CoreWebView2` hands out a reference like a `QueryInterface`.
            ctx.state.webview2().add_ref(webview);
            write_u64(&mut *ctx.engine, out, webview)?;
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// Create a controller, its `ICoreWebView2` and its settings, then call
/// `handler` with the controller — what
/// `ICoreWebView2Environment::CreateCoreWebView2Controller` does.
///
/// The three objects are allocated before the handler runs so the guest handler
/// can use the controller immediately; if any allocation fails the call answers
/// `E_OUTOFMEMORY` and no handler runs, which is the loader's own contract.
pub(super) fn create(
    ctx: &mut HandlerContext<'_>,
    parent: u64,
    handler: u64,
) -> Result<WinApiHandlerResult> {
    let Some(webview) = alloc_object(ctx, IFACE_WEBVIEW)? else {
        return ctx.finish(E_OUTOFMEMORY);
    };
    let Some(settings) = alloc_object(ctx, IFACE_SETTINGS)? else {
        return ctx.finish(E_OUTOFMEMORY);
    };
    let Some(controller) = alloc_object(ctx, IFACE_CONTROLLER)? else {
        return ctx.finish(E_OUTOFMEMORY);
    };
    let view = host::create_view(Rect::default());
    let state = ctx.state.webview2();
    let mut record = ControllerRecord::new(webview, view);
    record.parent_window = parent;
    state.insert_controller(controller, record);
    state.insert_webview(
        webview,
        WebViewRecord {
            settings,
            source: String::new(),
            title: String::new(),
            view,
        },
    );
    state.insert_settings(settings, SettingsRecord::default());
    deliver_completion(ctx, handler, controller)
}
