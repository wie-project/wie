//! `ICoreWebView2Settings` — what a host sets before it navigates.
//!
//! The record is the whole implementation of all but two: the page gets its user
//! agent and whether a right click shows a menu. The defaults are Edge's, except
//! the status bar, which an embedded view does not have.

use anyhow::{Context as _, Result};

use super::{
    E_INVALIDARG, E_NOTIMPL, E_POINTER, S_OK, SettingsRecord, WinApiHandlerResult, arg,
    out_pointer, query_interface, this_pointer, wide_arg, write_out_wide_string,
};
use crate::HandlerContext;
use crate::guest_memory::write_u32;

// ── Vtable slots (WebView2 SDK 1.0.2903.40, WebView2.h) ─────────────────
//
// The interface is `get_`/`put_` pairs in a fixed order, so the slots are derived
// rather than listed: after `IUnknown`'s three, pair `n` (from 0) is `3 + 2n` for
// the getter and `4 + 2n` for the setter. [`Field::of_slot`] names
// each pair once; the parity then decides which half of the pair was called.

/// `ICoreWebView2Settings2::get_UserAgent(LPWSTR*)`, the one pair with a string.
const SLOT_GET_USER_AGENT: u8 = 21;
/// `ICoreWebView2Settings2::put_UserAgent(LPCWSTR)`.
const SLOT_PUT_USER_AGENT: u8 = 22;

/// Which `BOOL` a slot reads or writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    ScriptEnabled,
    WebMessageEnabled,
    DefaultScriptDialogs,
    StatusBar,
    DevTools,
    ContextMenus,
    HostObjects,
    ZoomControl,
    ErrorPage,
    AcceleratorKeys,
    PasswordAutosave,
    Autofill,
    PinchZoom,
    SwipeNavigation,
}

impl Field {
    /// The field a `get_`/`put_` slot addresses, or `None` past the last pair.
    const fn of_slot(slot: u8) -> Option<Self> {
        Some(match slot {
            3 | 4 => Self::ScriptEnabled,
            5 | 6 => Self::WebMessageEnabled,
            7 | 8 => Self::DefaultScriptDialogs,
            9 | 10 => Self::StatusBar,
            11 | 12 => Self::DevTools,
            13 | 14 => Self::ContextMenus,
            15 | 16 => Self::HostObjects,
            17 | 18 => Self::ZoomControl,
            19 | 20 => Self::ErrorPage,
            23 | 24 => Self::AcceleratorKeys,
            25 | 26 => Self::PasswordAutosave,
            27 | 28 => Self::Autofill,
            29 | 30 => Self::PinchZoom,
            31 | 32 => Self::SwipeNavigation,
            _ => return None,
        })
    }

    /// The field's value in `record`.
    fn get(self, record: &SettingsRecord) -> bool {
        match self {
            Self::ScriptEnabled => record.script_enabled,
            Self::WebMessageEnabled => record.web_message_enabled,
            Self::DefaultScriptDialogs => record.default_script_dialogs,
            Self::StatusBar => record.status_bar,
            Self::DevTools => record.dev_tools,
            Self::ContextMenus => record.context_menus,
            Self::HostObjects => record.host_objects,
            Self::ZoomControl => record.zoom_control,
            Self::ErrorPage => record.error_page,
            Self::AcceleratorKeys => record.accelerator_keys,
            Self::PasswordAutosave => record.password_autosave,
            Self::Autofill => record.autofill,
            Self::PinchZoom => record.pinch_zoom,
            Self::SwipeNavigation => record.swipe_navigation,
        }
    }

    /// Store `value` in `record`.
    fn set(self, record: &mut SettingsRecord, value: bool) {
        match self {
            Self::ScriptEnabled => record.script_enabled = value,
            Self::WebMessageEnabled => record.web_message_enabled = value,
            Self::DefaultScriptDialogs => record.default_script_dialogs = value,
            Self::StatusBar => record.status_bar = value,
            Self::DevTools => record.dev_tools = value,
            Self::ContextMenus => record.context_menus = value,
            Self::HostObjects => record.host_objects = value,
            Self::ZoomControl => record.zoom_control = value,
            Self::ErrorPage => record.error_page = value,
            Self::AcceleratorKeys => record.accelerator_keys = value,
            Self::PasswordAutosave => record.password_autosave = value,
            Self::Autofill => record.autofill = value,
            Self::PinchZoom => record.pinch_zoom = value,
            Self::SwipeNavigation => record.swipe_navigation = value,
        }
    }
}

/// Dispatch one `ICoreWebView2Settings` vtable slot.
pub(super) fn dispatch(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = this_pointer(ctx)?;
    match slot {
        0 => query_interface(ctx, super::IIDS_SETTINGS),
        1 => {
            let refs = ctx.state.webview2().add_ref(this);
            ctx.finish(u64::from(refs))
        }
        2 => {
            let refs = ctx.state.webview2().release(this);
            ctx.finish(u64::from(refs))
        }
        SLOT_GET_USER_AGENT => {
            let Ok(out) = out_pointer(ctx, 1)? else {
                return ctx.finish(E_POINTER);
            };
            let record = ctx.state.webview2().settings(this);
            let agent = record.map_or_else(String::new, |record| record.user_agent.clone());
            let code = write_out_wide_string(ctx, out, &agent)?;
            ctx.finish(code)
        }
        SLOT_PUT_USER_AGENT => {
            let agent = wide_arg(ctx, 1)?;
            if let Some(record) = ctx.state.webview2().settings_mut(this) {
                if let Some(view) = record.view {
                    view.set_user_agent(agent.clone());
                }
                record.user_agent = agent;
            }
            ctx.finish(S_OK)
        }
        _ => {
            let Some(field) = Field::of_slot(slot) else {
                return ctx.finish(E_NOTIMPL);
            };
            // The even slot of each pair is the getter, the odd one the setter.
            let getter = slot % 2 == 1;
            if getter {
                let Ok(out) = out_pointer(ctx, 1)? else {
                    return ctx.finish(E_POINTER);
                };
                let value = ctx
                    .state
                    .webview2()
                    .settings(this)
                    .is_some_and(|record| field.get(record));
                write_u32(&mut *ctx.engine, out, u32::from(value))?;
                return ctx.finish(S_OK);
            }
            let pointer = arg(&mut *ctx.engine, 1).context("read a BOOL argument")?;
            // A `BOOL` is a 4-byte `int`, and the register holds it zero-extended.
            let value = u32::try_from(pointer).unwrap_or(u32::MAX) != 0;
            let Some(record) = ctx.state.webview2().settings_mut(this) else {
                return ctx.finish(E_INVALIDARG);
            };
            field.set(record, value);
            if field == Field::ContextMenus
                && let Some(view) = record.view
            {
                view.set_context_menus(value);
            }
            ctx.finish(S_OK)
        }
    }
}
