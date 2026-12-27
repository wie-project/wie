//! `NtUser*` — the syscalls behind `user32`, routed onto `user32`'s handlers.
//!
//! Every row below names the `user32.dll` export that already implements the
//! call, and the argument layouts line up because the Win32 wrapper *is* this
//! syscall plus marshalling: `GetMessageW` appends a wake mask, `PostMessageW`
//! converts its strings, `SetWindowPos` forwards its `HWND` insert-after. So a
//! forwarding row reads nothing and lets the `user32` handler read the call
//! exactly as it always has.
//!
//! # The four rows that carry an adapter
//!
//! `NtUserCreateWindowEx`, `NtUserUnregisterClass`, `NtUserFindExistingCursorIcon`
//! and `NtUserGetClassName` are the entries where the win32u ABI is not the
//! Win32 one — a class name arrives as a `UNICODE_STRING *` instead of a
//! `WCHAR *`, and `CreateWindowEx` reorders its first four arguments entirely.
//! Each reads the win32u layout, then re-packs the Win32 layout with
//! [`super::set_args`] and delegates. `NtUserGetProcessDpiAwarenessContext` has
//! no `user32` counterpart at all and answers from WIE's fixed 96-dpi model.

use anyhow::Result;

use super::{
    Route, forward_user32, set_args, unicode_string_buffer, unicode_string_maximum_length,
};
use crate::guest_memory::write_u32;
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

/// `DPI_AWARENESS_CONTEXT_SYSTEM_AWARE` — `(DPI_AWARENESS_CONTEXT)-2`.
///
/// WIE reports one fixed 96-dpi desktop: `GetDpiForSystem` and
/// `GetDpiForWindow` both answer 96, which is exactly what a system-DPI-aware
/// process sees. There is no per-monitor state to hand back, and claiming
/// per-monitor awareness would make a guest scale for a monitor that does not
/// exist.
pub(crate) const DPI_AWARENESS_CONTEXT_SYSTEM_AWARE: u64 = 0xFFFF_FFFF_FFFF_FFFE;

/// The implemented `NtUser*` surface, and what answers each name.
pub(crate) const DISPATCH: &[(&str, Route)] = &[
    ("ntusergetmessage", Route::User32("getmessagew")),
    ("ntuserpeekmessage", Route::User32("peekmessagew")),
    ("ntusertranslatemessage", Route::User32("translatemessage")),
    ("ntuserdispatchmessage", Route::User32("dispatchmessagew")),
    ("ntuserpostmessage", Route::User32("postmessagew")),
    ("ntusersendmessage", Route::User32("sendmessagew")),
    (
        "ntusercreatewindowex",
        Route::Adapter(handle_create_window_ex),
    ),
    ("ntuserdestroywindow", Route::User32("destroywindow")),
    ("ntusershowwindow", Route::User32("showwindow")),
    ("ntusermovewindow", Route::User32("movewindow")),
    ("ntusersetwindowpos", Route::User32("setwindowpos")),
    ("ntusergetwindowrect", Route::User32("getwindowrect")),
    ("ntusergetclientrect", Route::User32("getclientrect")),
    ("ntusergetdc", Route::User32("getdc")),
    ("ntusergetdcex", Route::User32("getdcex")),
    ("ntuserreleasedc", Route::User32("releasedc")),
    ("ntuserbeginpaint", Route::User32("beginpaint")),
    ("ntuserendpaint", Route::User32("endpaint")),
    ("ntuserinvalidaterect", Route::User32("invalidaterect")),
    ("ntusergetsystemmetrics", Route::User32("getsystemmetrics")),
    // `NtUserSystemParametersInfo(uAction, uParam, lpvParam, fWinIni)` is the
    // four-argument call `SystemParametersInfoW` makes.
    (
        "ntusersystemparametersinfo",
        Route::User32("systemparametersinfow"),
    ),
    ("ntusergetkeystate", Route::User32("getkeystate")),
    ("ntusergetasynckeystate", Route::User32("getasynckeystate")),
    ("ntusergetcursorpos", Route::User32("getcursorpos")),
    ("ntusersetcursorpos", Route::User32("setcursorpos")),
    ("ntusersetfocus", Route::User32("setfocus")),
    (
        "ntusergetforegroundwindow",
        Route::User32("getforegroundwindow"),
    ),
    ("ntusergetactivewindow", Route::User32("getactivewindow")),
    ("ntusersettimer", Route::User32("settimer")),
    ("ntuserkilltimer", Route::User32("killtimer")),
    (
        "ntusergetprocessdpiawarenesscontext",
        Route::Adapter(handle_process_dpi_awareness_context),
    ),
    ("ntusergetdpiforwindow", Route::User32("getdpiforwindow")),
    ("ntusergetdpiforsystem", Route::User32("getdpiforsystem")),
    // The `WNDCLASSEXW` pointer is the first argument of both, and the three
    // words `WOW` adds after it (version, menu name, flags, the wow-out) have
    // no host-side meaning.
    (
        "ntuserregisterclassexwow",
        Route::User32("registerclassexw"),
    ),
    (
        "ntuserunregisterclass",
        Route::Adapter(handle_unregister_class),
    ),
    (
        "ntuserfindexistingcursoricon",
        Route::Adapter(handle_find_existing_cursor_icon),
    ),
    ("ntusergetclassname", Route::Adapter(handle_get_class_name)),
    ("ntusergetprop", Route::User32("getpropw")),
    ("ntusersetprop", Route::User32("setpropw")),
    ("ntuserremoveprop", Route::User32("removepropw")),
    (
        "ntuserenumdisplaymonitors",
        Route::User32("enumdisplaymonitors"),
    ),
    ("ntusergetmonitorinfo", Route::User32("getmonitorinfow")),
];

/// `NtUserCreateWindowEx(DWORD exStyle, UNICODE_STRING *class, UNICODE_STRING
/// *caption, UNICODE_STRING *version, DWORD style, INT x, INT y, INT cx,
/// INT cy, HWND parent, HMENU menu, HINSTANCE instance, void *params, …)`
///
/// `CreateWindowExW` takes the class and caption as bare `WCHAR *` and puts the
/// style and geometry immediately after the extended style, so the adapter
/// unwraps the two strings and re-packs the twelve arguments the handler reads.
fn handle_create_window_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let extended_style = ctx.engine.read_rcx()?;
    let class_string = ctx.engine.read_rdx()?;
    let caption_string = ctx.engine.read_r8()?;
    // Argument 3 is the class version, which a host window manager has no use
    // for; the geometry starts at 4.
    let style = arg(&mut *ctx.engine, 4)?;
    let x = arg(&mut *ctx.engine, 5)?;
    let y = arg(&mut *ctx.engine, 6)?;
    let width = arg(&mut *ctx.engine, 7)?;
    let height = arg(&mut *ctx.engine, 8)?;
    let parent = arg(&mut *ctx.engine, 9)?;
    let menu = arg(&mut *ctx.engine, 10)?;
    let instance = arg(&mut *ctx.engine, 11)?;
    let params = arg(&mut *ctx.engine, 12)?;
    let class = unicode_string_buffer(ctx, class_string)?;
    let caption = unicode_string_buffer(ctx, caption_string)?;
    set_args(
        ctx,
        &[
            extended_style,
            class,
            caption,
            style,
            x,
            y,
            width,
            height,
            parent,
            menu,
            instance,
            params,
        ],
    )?;
    forward_user32(ctx, "createwindowexw")
}

/// `NtUserUnregisterClass(UNICODE_STRING *name, HINSTANCE instance, void *params)`
fn handle_unregister_class(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let name_string = ctx.engine.read_rcx()?;
    let instance = ctx.engine.read_rdx()?;
    let name = unicode_string_buffer(ctx, name_string)?;
    set_args(ctx, &[name, instance])?;
    forward_user32(ctx, "unregisterclassw")
}

/// `NtUserFindExistingCursorIcon(HINSTANCE instance, UNICODE_STRING *name,
/// UNICODE_STRING *resource)`
///
/// What a guest wants from this is the loaded icon or cursor, which is what
/// `LoadCursorW` answers: same instance, same resource name, same handle pool.
/// The first descriptor is the module-qualified name and is not consulted —
/// WIE's cursor loader keys on the instance handle and the resource.
fn handle_find_existing_cursor_icon(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let instance = ctx.engine.read_rcx()?;
    let resource_string = ctx.engine.read_r8()?;
    let resource = unicode_string_buffer(ctx, resource_string)?;
    set_args(ctx, &[instance, resource])?;
    forward_user32(ctx, "loadcursorw")
}

/// `NtUserGetClassName(HWND, BOOL unicode, UNICODE_STRING *out)`
///
/// `GetClassNameW` writes into a `WCHAR *` and returns a character count; here
/// the caller hands over the `UNICODE_STRING` that describes that buffer, and
/// reads `Length` back as a byte count. The adapter points the handler at the
/// descriptor's buffer with the descriptor's capacity, then records the length
/// the call produced (`2 × characters` for the wide form, `1 ×` for ANSI).
fn handle_get_class_name(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let window = ctx.engine.read_rcx()?;
    let unicode = ctx.engine.read_rdx()?;
    let string_address = ctx.engine.read_r8()?;
    if string_address == 0 {
        return ctx.finish(0);
    }
    let maximum_length = unicode_string_maximum_length(ctx, string_address)?;
    let buffer = unicode_string_buffer(ctx, string_address)?;
    let wide = unicode != 0;
    // MaximumLength is a byte count; the handler wants the character capacity
    // of the buffer, which is one byte per character for the ANSI form.
    let capacity = if wide {
        u64::from(maximum_length / 2)
    } else {
        u64::from(maximum_length)
    };
    set_args(ctx, &[window, buffer, capacity])?;
    let result = forward_user32(
        ctx,
        if wide {
            "getclassnamew"
        } else {
            "getclassnamea"
        },
    )?;
    if buffer != 0 {
        let characters = u32::try_from(result.return_value & u64::from(u32::MAX)).unwrap_or(0);
        // The header's two halves are USHORTs, so a length that cannot fit one
        // is clamped rather than allowed to spill into MaximumLength.
        let length_bytes = if wide {
            characters.saturating_mul(2)
        } else {
            characters
        }
        .min(u32::from(u16::MAX));
        // One dword holds both halves of the descriptor's header, so the
        // capacity the caller gave us goes back beside the length produced.
        write_u32(
            &mut *ctx.engine,
            string_address,
            length_bytes | (maximum_length << 16),
        )?;
    }
    Ok(result)
}

/// `NtUserGetProcessDpiAwarenessContext(HANDLE process)` — see
/// [`DPI_AWARENESS_CONTEXT_SYSTEM_AWARE`].
fn handle_process_dpi_awareness_context(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _process = ctx.engine.read_rcx()?;
    ctx.finish(DPI_AWARENESS_CONTEXT_SYSTEM_AWARE)
}
