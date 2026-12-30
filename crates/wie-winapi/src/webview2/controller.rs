//! `ICoreWebView2Controller` — the window-side object.
//!
//! A controller owns the `ICoreWebView2` a guest navigates with, and carries
//! what the host window needs: whether the view is visible, where it sits, its
//! zoom, and its parent `HWND`. Every one of those is state this module keeps and
//! mirrors into the page, so a getter answers correctly whether or not there is
//! one.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context as _, Result};

use super::{
    CONTROLLER_SLOTS, ControllerRecord, E_FAIL, E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER,
    IFACE_CONTROLLER, IFACE_SETTINGS, IFACE_WEBVIEW, Rect, S_OK, SETTINGS_SLOTS, SettingsRecord,
    WEBVIEW_SLOTS, WebViewRecord, WinApiHandlerResult, alloc_object, arg, deliver_completion,
    events, host, out_pointer, query_interface, read_f64_arg, this_pointer,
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
/// 26 — `ICoreWebView2Controller2::get_DefaultBackgroundColor`.
const SLOT_GET_BACKGROUND: u8 = 26;
/// 27 — `put_DefaultBackgroundColor(COREWEBVIEW2_COLOR)`.
const SLOT_PUT_BACKGROUND: u8 = 27;
/// 28 — `ICoreWebView2Controller3::get_RasterizationScale(double*)`.
const SLOT_GET_RASTERIZATION_SCALE: u8 = 28;
/// 30 — `get_ShouldDetectMonitorScaleChanges(BOOL*)`.
const SLOT_GET_DETECT_SCALE: u8 = 30;
/// 34 — `get_BoundsMode(COREWEBVIEW2_BOUNDS_MODE*)`.
const SLOT_GET_BOUNDS_MODE: u8 = 34;
/// 36 — `ICoreWebView2Controller4::get_AllowExternalDrop(BOOL*)`.
const SLOT_GET_EXTERNAL_DROP: u8 = 36;

/// Dispatch one `ICoreWebView2Controller` vtable slot.
pub(super) fn dispatch(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = this_pointer(ctx)?;
    match slot {
        0 => query_interface(ctx, super::IIDS_CONTROLLER),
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
            set_visible(ctx, this, visible);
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
            if let Some(record) = ctx.state.webview2().controller_mut(this) {
                record.bounds = bounds;
            }
            place(ctx, this);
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
            let zoom = read_f64_arg(ctx, 1);
            set_zoom(ctx, this, zoom);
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
            let zoom = read_f64_arg(ctx, 2);
            if let Some(record) = ctx.state.webview2().controller_mut(this) {
                record.bounds = bounds;
            }
            place(ctx, this);
            set_zoom(ctx, this, zoom);
            ctx.finish(S_OK)
        }
        SLOT_MOVE_FOCUS => {
            if let Some(view) = view_of(ctx, this) {
                view.focus();
            }
            ctx.finish(S_OK)
        }
        SLOT_MOVE_FOCUS_REQUESTED..=SLOT_REMOVE_ACCELERATOR_KEY_PRESSED => ctx.finish(S_OK),
        SLOT_GET_PARENT_WINDOW => {
            let Ok(out) = out_pointer(ctx, 1)? else {
                return ctx.finish(E_POINTER);
            };
            let parent = ctx
                .state
                .webview2()
                .controller(this)
                .map_or(0, |record| record.parent_window.load(Ordering::Relaxed));
            write_u64(&mut *ctx.engine, out, parent)?;
            ctx.finish(S_OK)
        }
        SLOT_PUT_PARENT_WINDOW => {
            let parent = arg(&mut *ctx.engine, 1).context("read the parent window")?;
            if let Some(record) = ctx.state.webview2().controller_mut(this) {
                record.parent_window.store(parent, Ordering::Relaxed);
            }
            place(ctx, this);
            ctx.finish(S_OK)
        }
        SLOT_NOTIFY_PARENT_WINDOW_POSITION_CHANGED => {
            place(ctx, this);
            ctx.finish(S_OK)
        }
        SLOT_CLOSE => {
            // `Close` hides the view and stops the browser process; the object
            // itself lives until the guest releases it, which is the documented
            // two-step teardown. So: hide the host view, keep the records.
            set_visible(ctx, this, false);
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
        SLOT_GET_BACKGROUND => {
            let Ok(out) = out_pointer(ctx, 1)? else {
                return ctx.finish(E_POINTER);
            };
            let record = ctx.state.webview2().controller(this);
            let color = record.map_or(0, |record| record.background);
            write_u32(&mut *ctx.engine, out, color)?;
            ctx.finish(S_OK)
        }
        // COREWEBVIEW2_COLOR is four bytes, alpha first, passed by value. The
        // engine knows two backgrounds: its own and none.
        SLOT_PUT_BACKGROUND => {
            let color = arg(&mut *ctx.engine, 1).context("read a color")? as u32;
            if let Some(record) = ctx.state.webview2().controller_mut(this) {
                record.background = color;
                if let Some(view) = record.view {
                    view.set_transparent(color & 0xff == 0);
                }
            }
            ctx.finish(S_OK)
        }
        SLOT_GET_RASTERIZATION_SCALE => {
            let Ok(out) = out_pointer(ctx, 1)? else {
                return ctx.finish(E_POINTER);
            };
            let scale = crate::dpi::host_scale();
            crate::guest_memory::write_typed_copy(&mut *ctx.engine, out, scale)?;
            ctx.finish(S_OK)
        }
        // The scale is the display's, and bounds are always in pixels.
        SLOT_GET_DETECT_SCALE | SLOT_GET_BOUNDS_MODE | SLOT_GET_EXTERNAL_DROP => {
            let Ok(out) = out_pointer(ctx, 1)? else {
                return ctx.finish(E_POINTER);
            };
            let value = u32::from(slot != SLOT_GET_BOUNDS_MODE);
            write_u32(&mut *ctx.engine, out, value)?;
            ctx.finish(S_OK)
        }
        29 | 31 | 32 | 33 | 35 | 37 => ctx.finish(S_OK),
        _ => ctx.finish(E_NOTIMPL),
    }
}

fn view_of(ctx: &mut HandlerContext<'_>, this: u64) -> Option<host::WebViewHandle> {
    ctx.state.webview2().controller(this)?.view
}

fn set_visible(ctx: &mut HandlerContext<'_>, this: u64, visible: bool) {
    if let Some(record) = ctx.state.webview2().controller_mut(this) {
        record.visible = visible;
        if let Some(view) = record.view {
            view.set_visible(visible);
        }
    }
}

fn set_zoom(ctx: &mut HandlerContext<'_>, this: u64, zoom: f64) {
    if let Some(record) = ctx.state.webview2().controller_mut(this) {
        record.zoom = zoom;
        if let Some(view) = record.view {
            view.set_zoom(zoom);
        }
    }
}

/// Put the page where its bounds are in the top-level window.
fn place(ctx: &mut HandlerContext<'_>, this: u64) {
    let Some(record) = ctx.state.webview2().controller(this).cloned() else {
        return;
    };
    let parent = record.parent_window.load(Ordering::Relaxed);
    let windows = &ctx.state.window_state().windows;
    if let Some(view) = record.view
        && let Some((top, x, y)) = crate::gdi32::blit::ancestor_offset(windows, parent)
    {
        let points = |pixels: i32| f64::from(pixels) / crate::dpi::host_scale();
        host::show_in(view, top.as_u64());
        view.set_bounds(host::Bounds {
            x: points(record.bounds.left.saturating_add(x)),
            y: points(record.bounds.top.saturating_add(y)),
            width: points(record.bounds.width()),
            height: points(record.bounds.height()),
        });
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
    environment: u64,
    parent: u64,
    handler: u64,
) -> Result<WinApiHandlerResult> {
    let Some(webview) = alloc_object(ctx, IFACE_WEBVIEW, WEBVIEW_SLOTS)? else {
        return ctx.finish(E_OUTOFMEMORY);
    };
    let Some(settings) = alloc_object(ctx, IFACE_SETTINGS, SETTINGS_SLOTS)? else {
        return ctx.finish(E_OUTOFMEMORY);
    };
    let Some(controller) = alloc_object(ctx, IFACE_CONTROLLER, CONTROLLER_SLOTS)? else {
        return ctx.finish(E_OUTOFMEMORY);
    };
    let window = Arc::new(AtomicU64::new(parent));
    let events = events::sink(ctx.state, webview, Arc::clone(&window));
    let view = host::create_view(events);
    let state = ctx.state.webview2();
    let mut record = ControllerRecord::new(webview, view);
    record.parent_window = window;
    state.insert_controller(controller, record);
    state.insert_webview(
        webview,
        WebViewRecord {
            settings,
            environment,
            view,
            ..WebViewRecord::default()
        },
    );
    state.insert_settings(
        settings,
        SettingsRecord {
            view,
            ..SettingsRecord::default()
        },
    );
    deliver_completion(ctx, handler, controller)
}
