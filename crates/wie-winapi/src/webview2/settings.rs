//! `ICoreWebView2Settings` — the eighteen accessors a host sets before it
//! navigates.
//!
//! Every method is a `BOOL` getter or setter, so this is the one interface in the
//! module with no geometry, no strings and no forwarding: the record is the whole
//! implementation. The defaults are Edge's — everything enabled except the status
//! bar — because a host that sets nothing should get a working view, and the
//! status bar is the one feature an embedded view does not have.

use anyhow::{Context as _, Result};

use super::{
    E_INVALIDARG, E_NOTIMPL, E_POINTER, S_OK, SettingsRecord, WinApiHandlerResult, arg,
    out_pointer, query_interface, this_pointer,
};
use crate::HandlerContext;
use crate::guest_memory::write_u32;

// ── Vtable slots (WebView2 SDK 1.0.2903.40, WebView2.h) ─────────────────
//
// The interface is nine `get_`/`put_` pairs in a fixed order, so the slots are
// derived rather than listed: after `IUnknown`'s three, pair `n` (from 0) is
// `3 + 2n` for the getter and `4 + 2n` for the setter. [`Field::of_slot`] names
// each pair once; the parity then decides which half of the pair was called.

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
        }
    }
}

/// Dispatch one `ICoreWebView2Settings` vtable slot.
pub(super) fn dispatch(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = this_pointer(ctx)?;
    match slot {
        0 => query_interface(ctx, &super::IID_SETTINGS),
        1 => {
            let refs = ctx.state.webview2().add_ref(this);
            ctx.finish(u64::from(refs))
        }
        2 => {
            let refs = ctx.state.webview2().release(this);
            ctx.finish(u64::from(refs))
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
            ctx.finish(S_OK)
        }
    }
}
