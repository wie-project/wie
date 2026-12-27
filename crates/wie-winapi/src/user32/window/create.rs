//! Window creation: `CreateWindowExA/W` with the in-guest `CREATESTRUCT` build
//! (split from the former `window.rs`).

use super::class::find_window_mut;
use crate::OuterReturn;
use crate::capability::PresentAccess;
use crate::guest_layout::CreateStruct;
use crate::user32::{
    CreateWindowRequest, GWLP_HWNDPARENT, GuestCallbackRequest, HandlerContext, Result,
    WM_NCCREATE, WS_CHILD, WS_POPUP, WinApiControlSignal, WinApiHandlerResult,
    create_window_record, low_i32, read_guest_ansi_lossy, read_guest_utf16_lossy,
    read_window_class_identifier_a, read_window_class_identifier_w, set_window_long_ptr_value,
    with_typed_write,
};
use crate::win64_args::{ArgReg, arg, read_arg};
use anyhow::Context as _;

/// `HWND_MESSAGE` (-3): the parent of a message-only window.
const HWND_MESSAGE: u32 = 0xFFFF_FFFD;

/// `CW_USEDEFAULT` (winuser.h 0x8000_0000) — the "use the default geometry"
/// sentinel a guest passes for a CreateWindowEx x/y/cx/cy argument. Stored as
/// a 32-bit DWORD on the stack, it reads back as `i32::MIN`.
const CW_USEDEFAULT: i32 = i32::MIN;
/// `CW_USEDEFAULT` top-level origin: the cascaded (100, 100) position (each
/// new window steps 100 px down/right from the previous one).
const CW_USEDEFAULT_ORIGIN: i32 = 100;
/// `CW_USEDEFAULT` top-level size: 640×480.
const CW_USEDEFAULT_WIDTH: i32 = 640;
const CW_USEDEFAULT_HEIGHT: i32 = 480;

/// Handles `USER32.dll!CreateWindowExA`.
pub fn handle_create_window_ex_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    create_window_ex(ctx, false)
}

/// Handles `USER32.dll!CreateWindowExW`.
pub fn handle_create_window_ex_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    create_window_ex(ctx, true)
}

/// Shared `CreateWindowExA/W` implementation.
///
/// Win64 ABI: `rcx` = dwExStyle, `rdx` = class, `r8` = window title,
/// `r9` = style; the remaining eight arguments are on the stack. Builds the
/// window record, registers top-level windows with the presenter, and queues
/// the guest `WM_NCCREATE` callback with an in-guest `CREATESTRUCT`; the
/// runtime chains `WM_CREATE` after it.
fn create_window_ex(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let api_name = if wide {
        "CreateWindowExW"
    } else {
        "CreateWindowExA"
    };

    // Read 4 register args
    let ex_style_raw = read_arg(engine, ArgReg::Rcx, api_name)?;
    let class_value = read_arg(engine, ArgReg::Rdx, api_name)?;
    let window_title = read_arg(engine, ArgReg::R8, api_name)?;
    let style_raw = read_arg(engine, ArgReg::R9, api_name)?;

    // Eight stack args follow the four register ones.
    let x_raw = low_i32(arg(engine, 4)?, "X")?;
    let y_raw = low_i32(arg(engine, 5)?, "Y")?;
    let width_raw = low_i32(arg(engine, 6)?, "nWidth")?;
    let height_raw = low_i32(arg(engine, 7)?, "nHeight")?;
    let requested_parent = arg(engine, 8).context("hWndParent")?;
    let menu_handle = arg(engine, 9).context("hMenu")?;
    let instance_handle = arg(engine, 10).context("hInstance")?;
    let create_params = arg(engine, 11).context("lpParam")?;

    // Read window title if present (UTF-16 for the W variant).
    let title = if window_title == 0 {
        String::new()
    } else if wide {
        read_guest_utf16_lossy(engine, window_title, 512)
            .with_context(|| format!("failed to read {api_name} window title"))?
    } else {
        read_guest_ansi_lossy(engine, window_title, 512)
            .with_context(|| format!("failed to read {api_name} window title"))?
    };

    // Convert style/ex_style to u32 once (avoids repeated `as` conversions).
    let style =
        u32::try_from(style_raw).with_context(|| format!("{api_name}: style does not fit u32"))?;
    let ex_style = u32::try_from(ex_style_raw)
        .with_context(|| format!("{api_name}: ex_style does not fit u32"))?;

    // Only a WS_CHILD window lives inside `hWndParent`. For any other window it
    // names the owner, and the window is a top-level one. A message-only window
    // is neither.
    let (parent_handle, owner) =
        if style & (WS_CHILD | WS_POPUP) == WS_CHILD || requested_parent as u32 == HWND_MESSAGE {
            (requested_parent, None)
        } else {
            let owner = crate::gdi32::resolve_window_ancestor(state, requested_parent);
            let caller = state.process.process_id;
            let owner = owner
                .map(|ancestor| ancestor.hwnd.as_u64())
                // Another process's window: a game started inside its editor.
                .or_else(|| {
                    crate::present::peer_windows::foreign_owner(requested_parent, caller)
                        .map(|_| requested_parent)
                });
            (0, owner)
        };

    // Handle CW_USEDEFAULT — stored as a 32-bit DWORD in the stack slot, so
    // it reads back as i32::MIN through read_guest_i32. A CHILD window with
    // CW_USEDEFAULT x/y is placed at (0,0) of the parent's client area; only
    // a top-level window gets the cascaded origin.
    let x = if x_raw == CW_USEDEFAULT {
        if parent_handle != 0 {
            0
        } else {
            crate::dpi::scaled(CW_USEDEFAULT_ORIGIN)
        }
    } else {
        x_raw
    };
    let y = if y_raw == CW_USEDEFAULT {
        if parent_handle != 0 {
            0
        } else {
            crate::dpi::scaled(CW_USEDEFAULT_ORIGIN)
        }
    } else {
        y_raw
    };
    let width = if width_raw == CW_USEDEFAULT {
        crate::dpi::scaled(CW_USEDEFAULT_WIDTH)
    } else {
        width_raw
    };
    let height = if height_raw == CW_USEDEFAULT {
        crate::dpi::scaled(CW_USEDEFAULT_HEIGHT)
    } else {
        height_raw
    };

    // A top-level window that asks for the whole desktop is a fullscreen
    // window. Windows puts it at the desktop origin with a client of exactly
    // the desktop size — the non-client frame the guest computed with
    // `AdjustWindowRect` hangs off the screen edges (DOOM Retro asks for
    // 1726x1146 at (-8,-31) on a 1710x1107 screen). WIE has no non-client
    // model, so that same request would make the *client* larger than the
    // screen: the host has to clamp the native window, and a guest that
    // renders at its creation size (DOOM Retro never reallocates its DIB on
    // WM_SIZE while fullscreen) keeps blitting the larger surface, clipping
    // the bottom of the frame. Clamping here gives the guest the client
    // Windows would have given it.
    let wanted = crate::monitors::rect_of(x, y, width, height);
    let screen = state.display.nearest_monitor(wanted).1.rect;
    let (x, y, width, height) = if parent_handle == 0
        && x <= screen.0
        && y <= screen.1
        && wanted.2 >= screen.2
        && wanted.3 >= screen.3
    {
        (screen.0, screen.1, screen.2 - screen.0, screen.3 - screen.1)
    } else {
        (x, y, width, height)
    };

    let class_identifier = if wide {
        read_window_class_identifier_w(engine, class_value)
    } else {
        read_window_class_identifier_a(engine, class_value)
    }
    .with_context(|| format!("failed to read window class identifier for {api_name}"))?;

    let menu_handle = if menu_handle == 0 && style & WS_CHILD == 0 {
        crate::user32::menu::load_named_class_menu(
            engine,
            state,
            ctx.environment,
            &class_identifier,
            wide,
        )?
    } else {
        menu_handle
    };

    let (hwnd, window_proc, class_unicode) = create_window_record(
        state,
        CreateWindowRequest {
            class_identifier,
            title,
            style,
            extended_style: ex_style,
            parent_handle,
            menu_handle,
            instance_handle,
            x,
            y,
            width,
            height,
        },
        wide,
    )
    .with_context(|| format!("failed to create window record for {api_name}"))?;

    if hwnd == 0 {
        return ctx.finish(0);
    }

    // A new top-level window (no parent) enters the host-visible window set
    // and the top of the guest z-order. The revision fingerprint makes the
    // presenter's Frame handler reconcile exactly on this create — and on no
    // other frame (the reconcile-on-change latch). Children composite into
    // their parent's surface and own no host window, so only parentless
    // windows register.
    if parent_handle == 0 {
        state.register_top_level(crate::handles::Hwnd::from(hwnd));
    }

    if let Some(owner) = owner {
        let _ = set_window_long_ptr_value(hwnd, GWLP_HWNDPARENT, owner, state, api_name)?;
    }

    // Update the window record with client rect
    if let Some(window) = find_window_mut(state, hwnd) {
        window.client_rect = (0, 0, width, height);
    }

    // If there is a window procedure, send WM_NCCREATE via guest callback. The
    // follow-up WM_CREATE is chained by the runtime once WM_NCCREATE returns
    // TRUE: Chromium's `gfx::WindowImpl::Init` stores its `hwnd_` in
    // WM_NCCREATE, and a window that never got one stalls it immediately.
    if window_proc != 0 {
        // Allocate CREATESTRUCT in guest memory (0x50 bytes)
        let cs_va = state
            .heap_state
            .heap
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .alloc_coherent(engine, 0x50);
        if cs_va == 0 {
            // Allocation failed — return HWND without WM_NCCREATE
            return ctx.finish(hwnd);
        }

        // One shared-lock borrow instead of eleven per-field writes. The
        // CREATESTRUCT layout + pinned offsets (dwExStyle @0x48) live in
        // `crate::guest_layout::CreateStruct`; the zero-fill covers both
        // alignment pads. Both variants share the struct layout; only the
        // pointed-to strings differ in encoding.
        with_typed_write::<CreateStruct, _, _>(engine, cs_va, |cs| {
            cs.create_params = create_params;
            cs.instance_handle = instance_handle;
            cs.menu_handle = menu_handle;
            cs.parent_handle = requested_parent;
            cs.cy = height;
            cs.cx = width;
            cs.y = y;
            cs.x = x;
            cs.style = style;
            cs.name_ptr = window_title;
            cs.class_ptr = class_value;
            cs.extended_style = ex_style;
            Ok(())
        })
        .with_context(|| format!("failed to write CREATESTRUCT for {api_name}"))?;

        return Err(WinApiControlSignal::GuestCallbackRequested {
            request: GuestCallbackRequest {
                callback_address: window_proc,
                window_handle: hwnd,
                message: WM_NCCREATE,
                word_parameter: 0,
                long_parameter: cs_va,
                unicode: class_unicode,
                outer_return: OuterReturn::NcCreateThenCreate {
                    hwnd,
                    callback_address: window_proc,
                    cs_va,
                    unicode: class_unicode,
                },
            },
        }
        .into());
    }

    // No window procedure — return the HWND directly
    ctx.finish(hwnd)
}
