//! The system, globalization, input and UI object shapes: `Gamepad`,
//! `Language`, `GeographicRegion`, `UISettings`, `DispatcherQueue` (+ its
//! controller), `CoreWindow`, `DisplayInformation`, `ApplicationView`, the
//! `Named` identity shape, and the statics those classes expose.
//!
//! Every shape here is *deterministic on purpose*: WIE has no controller, no
//! location, no display orientation sensor and no user, so each reports the
//! neutral value a headless host can honestly claim — an idle pad, "en-US",
//! `US`, a 96-dpi landscape display — rather than a plausible-looking number
//! that would change between runs.

use anyhow::Result;

use crate::guest_memory::{write_bytes, write_u64};
use crate::{HandlerContext, WinApiHandlerResult};

use super::async_op;
use super::registry::StaticsOp;
use super::services::{self, arg, write_bool_out, write_u32_out, write_u64_out};
use super::{
    E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, IFACE_APPLICATION_VIEW, IFACE_CORE_WINDOW,
    IFACE_DISPATCHER_QUEUE, IFACE_DISPATCHER_QUEUE_CONTROLLER, IFACE_DISPLAY_INFORMATION,
    IFACE_GAMEPAD, IFACE_GEOGRAPHIC_REGION, IFACE_INSPECTABLE, IFACE_LANGUAGE, IFACE_NAMED,
    IFACE_UI_SETTINGS, IFACE_UI_SETTINGS2, IFACE_UI_SETTINGS3, Payload, S_OK, alloc_object,
    inspectable_slot, write_hstring_out,
};

/// Length of a `GamepadReading` as the guest sees it: `timestamp` (`u64`),
/// `buttons` (`u32`, padded), then six `double`s.
const GAMEPAD_READING_SIZE: usize = 64;

/// One `Gamepad` and its last reading.
///
/// WIE has no controller, so the snapshot is the deterministic *neutral* pad:
/// every button up, every stick centred. A guest sees a present, idle
/// controller, which is what a headless host can honestly report.
#[derive(Debug, Clone)]
pub(crate) struct GamepadSnapshot {
    /// `Gamepad.VendorId` — the Microsoft virtual-HID vendor id.
    pub(crate) vendor_id: u16,
    /// `Gamepad.ProductId`.
    pub(crate) product_id: u16,
    /// `Gamepad.DisplayName`.
    pub(crate) display_name: String,
    /// `GamepadReading.buttons` — a `GamepadButtons` bitmask, all up.
    pub(crate) buttons: u32,
}

impl GamepadSnapshot {
    /// The neutral pad every `Gamepad.Gamepads` element reports.
    pub(crate) fn neutral() -> Self {
        Self {
            vendor_id: 0x045E,
            product_id: 0x02FD,
            display_name: "WIE Virtual Gamepad".to_owned(),
            buttons: 0,
        }
    }
}

// ── Slot routing for the shapes that live here ─────────────────────────

/// Answer one vtable slot of a system / globalization / input / UI object.
pub(crate) fn dispatch_object_slot(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if let Some(result) = inspectable_slot(ctx, slot)? {
        return Ok(result);
    }
    match iface {
        IFACE_NAMED => dispatch_named(ctx, slot),
        IFACE_GAMEPAD => dispatch_gamepad(ctx, slot),
        IFACE_LANGUAGE => dispatch_language(ctx, slot),
        IFACE_GEOGRAPHIC_REGION => dispatch_region(ctx, slot),
        IFACE_UI_SETTINGS => dispatch_ui_settings(ctx, slot),
        IFACE_UI_SETTINGS2 => dispatch_ui_settings2(ctx, slot),
        IFACE_UI_SETTINGS3 => dispatch_ui_settings3(ctx, slot),
        IFACE_DISPATCHER_QUEUE => dispatch_dispatcher_queue(ctx, slot),
        IFACE_DISPATCHER_QUEUE_CONTROLLER => dispatch_dispatcher_controller(ctx, slot),
        IFACE_CORE_WINDOW => dispatch_core_window(ctx, slot),
        IFACE_DISPLAY_INFORMATION => dispatch_display_information(ctx, slot),
        IFACE_APPLICATION_VIEW => dispatch_application_view(ctx, slot),
        _ => ctx.finish(E_NOINTERFACE),
    }
}

// ── Named ──────────────────────────────────────────────────────────────

/// `IFACE_NAMED`: 6 `get_Name`, 7 `get_Id` — both the object's single name.
pub(crate) fn dispatch_named(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let Some(Payload::Named(name)) = ctx.state.winrt().payload(this) else {
        return ctx.finish(E_NOINTERFACE);
    };
    if slot > 7 {
        return ctx.finish(E_NOTIMPL);
    }
    let text = name.clone();
    let out = arg(ctx, 1)?;
    let code = write_hstring_out(&mut *ctx.engine, ctx.state, out, &text)?;
    ctx.finish(code)
}

// ── Gamepad ────────────────────────────────────────────────────────────

/// `IGamepad`: 6 vendor, 7 product, 8 display name, 9 headset, 10 wireless,
/// 11 user, 12 the reading, 13–16 the event tokens.
fn dispatch_gamepad(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let Some(Payload::Gamepad(pad)) = ctx.state.winrt().payload(this) else {
        return ctx.finish(E_NOINTERFACE);
    };
    let vendor = u32::from(pad.vendor_id);
    let product = u32::from(pad.product_id);
    let name = pad.display_name.clone();
    let buttons = pad.buttons;
    let out = arg(ctx, 1)?;
    match slot {
        6 => write_u32_out(ctx, out, vendor),
        7 => write_u32_out(ctx, out, product),
        8 => {
            let code = write_hstring_out(&mut *ctx.engine, ctx.state, out, &name)?;
            ctx.finish(code)
        }
        // 9: get_Headset — no headset is attached.
        9 | 11 => write_u64_out(ctx, out, 0),
        // 10: get_IsWireless.
        10 => write_bool_out(ctx, out, false),
        // 12: GetCurrentReading(GamepadReading *out).
        12 => {
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let mut reading = [0_u8; GAMEPAD_READING_SIZE];
            reading[8..12].copy_from_slice(&buttons.to_le_bytes());
            write_bytes(&mut *ctx.engine, out, &reading)?;
            ctx.finish(S_OK)
        }
        // 13–16: add_/remove_ event handlers. No event is ever raised, so the
        // registration succeeds and its token is 0.
        13..=16 => write_u64_out(ctx, out, 0),
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── Globalization ──────────────────────────────────────────────────────

/// `ILanguage`: 6 tag, 7 display name, 8 native name, 9 script.
fn dispatch_language(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let Some(Payload::Language(tag)) = ctx.state.winrt().payload(this) else {
        return ctx.finish(E_NOINTERFACE);
    };
    let tag = tag.clone();
    let text = match slot {
        6 => tag.clone(),
        7 | 8 => display_name_of(&tag),
        9 => "Latn".to_owned(),
        _ => return ctx.finish(E_NOTIMPL),
    };
    let out = arg(ctx, 1)?;
    let code = write_hstring_out(&mut *ctx.engine, ctx.state, out, &text)?;
    ctx.finish(code)
}

/// The English display name of a BCP-47 tag.
pub(crate) fn display_name_of(tag: &str) -> String {
    match tag {
        "en-US" => "English (United States)".to_owned(),
        "en-GB" => "English (United Kingdom)".to_owned(),
        "fr-FR" => "French (France)".to_owned(),
        "de-DE" => "German (Germany)".to_owned(),
        "ja-JP" => "Japanese (Japan)".to_owned(),
        "zh-CN" => "Chinese (PRC)".to_owned(),
        other => other.to_owned(),
    }
}

/// `IGeographicRegion`: 6 code, 7 display name, 8 native name, 9 currencies,
/// 10 supported flag.
fn dispatch_region(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let Some(Payload::Region(code)) = ctx.state.winrt().payload(this) else {
        return ctx.finish(E_NOINTERFACE);
    };
    let code = code.clone();
    let out = arg(ctx, 1)?;
    match slot {
        6 => {
            let code = write_hstring_out(&mut *ctx.engine, ctx.state, out, &code)?;
            ctx.finish(code)
        }
        7 | 8 => {
            let name = region_display_name(&code);
            let code = write_hstring_out(&mut *ctx.engine, ctx.state, out, &name)?;
            ctx.finish(code)
        }
        // 9: get_Currencies(IVectorView<HSTRING> **out).
        9 => {
            let currency = if code == "US" { "USD" } else { "EUR" };
            let vector = services::vector_object(
                &mut *ctx.engine,
                ctx.state,
                vec![super::Value::Str(currency.to_owned())],
            )?;
            if vector == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, vector)?;
            ctx.finish(S_OK)
        }
        10 => write_bool_out(ctx, out, true),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// The English display name of an ISO 3166 region code.
fn region_display_name(code: &str) -> String {
    match code {
        "US" => "United States".to_owned(),
        "GB" => "United Kingdom".to_owned(),
        "FR" => "France".to_owned(),
        "DE" => "Germany".to_owned(),
        "JP" => "Japan".to_owned(),
        other => other.to_owned(),
    }
}

// ── UISettings ─────────────────────────────────────────────────────────

/// `IUISettings`: 6–18, all deterministic 96-dpi desktop values.
fn dispatch_ui_settings(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let out = arg(ctx, 1)?;
    match slot {
        6 => write_u32_out(ctx, out, 0), // HandPreference::RightHanded
        7 => write_size_out(ctx, out, 32.0, 32.0), // CursorSize
        8 => write_size_out(ctx, out, 16.0, 16.0), // ScrollBarSize
        9 => write_size_out(ctx, out, 16.0, 16.0), // ScrollBarArrowSize
        10 => write_size_out(ctx, out, 16.0, 16.0), // ScrollBarThumbBoxSize
        11 => write_u32_out(ctx, out, 1000), // MessageDuration
        12 => write_bool_out(ctx, out, true), // AnimationsEnabled
        13 => write_bool_out(ctx, out, false), // CaretBrowsingEnabled
        14 => write_u32_out(ctx, out, 500), // CaretBlinkRate
        15 => write_u32_out(ctx, out, 1), // CaretWidth
        16 => write_u32_out(ctx, out, 500), // DoubleClickTime
        17 => write_u32_out(ctx, out, 400), // MouseHoverTime
        // 18: UIElementColor(UIElementType, Color *out).
        18 => {
            let color_out = arg(ctx, 2)?;
            write_ui_color(ctx, color_out)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IUISettings2`: 6 `get_TextScaleFactor`, 7 `add_TextScaleFactorChanged`,
/// 8 `remove_TextScaleFactorChanged`.
fn dispatch_ui_settings2(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    match slot {
        // 6: get_TextScaleFactor — a `double`, 100% here.
        6 => {
            let out = arg(ctx, 1)?;
            write_u64_out(ctx, out, 1.0_f64.to_bits())
        }
        7 => {
            let token_out = arg(ctx, 2)?;
            write_u64_out(ctx, token_out, COLOR_VALUES_TOKEN)
        }
        8 => ctx.finish(S_OK),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IUISettings3`: 6 `GetColorValue`, 7 `add_ColorValuesChanged`,
/// 8 `remove_ColorValuesChanged`.
///
/// A second shape of the same class rather than shared slots: `IUISettings`
/// spends slot 6 on `get_HandPreference`, so `GetColorValue` sits at slot 17
/// there and at slot 6 here.
fn dispatch_ui_settings3(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    match slot {
        6 => {
            let (which, color_out) = (arg(ctx, 1)?, arg(ctx, 2)?);
            // `UIColorType`: 0 the background, 1 the text on it, the rest accents.
            let dark = crate::dark_mode::host_is_dark();
            match which & 0xFFFF_FFFF {
                0 if dark => write_u32_out(ctx, color_out, 0x0000_00FF),
                1 if !dark => write_u32_out(ctx, color_out, 0x0000_00FF),
                0 | 1 => write_u32_out(ctx, color_out, 0xFFFF_FFFF),
                _ => write_ui_color(ctx, color_out),
            }
        }
        // 7: add_ColorValuesChanged(handler, EventRegistrationToken *token) —
        // no event ever fires, so the token is only bookkeeping for the caller.
        7 => {
            let token_out = arg(ctx, 2)?;
            write_u64_out(ctx, token_out, COLOR_VALUES_TOKEN)
        }
        // 8: remove_ColorValuesChanged(token) — nothing was registered.
        8 => ctx.finish(S_OK),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// A `Windows.UI.Color` for the one-color model: opaque, and Windows' default
/// accent blue (`#0078D7`).
///
/// The struct is `{ A, R, G, B }` in that byte order.
const ACCENT_COLOR: u32 = u32::from_le_bytes([0xFF, 0x00, 0x78, 0xD7]);

/// Registration token handed to the change events of `UISettings`.
///
/// A constant is honest here: no value-change event can ever reach the guest,
/// so every token names the same never-firing subscription.
const COLOR_VALUES_TOKEN: u64 = 1;

/// Write a `Windows.Foundation.Size` (two `float`s) to an out-parameter.
fn write_size_out(
    ctx: &mut HandlerContext<'_>,
    out: u64,
    width: f32,
    height: f32,
) -> Result<WinApiHandlerResult> {
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let mut bytes = [0_u8; 8];
    bytes[0..4].copy_from_slice(&width.to_le_bytes());
    bytes[4..8].copy_from_slice(&height.to_le_bytes());
    write_bytes(&mut *ctx.engine, out, &bytes)?;
    ctx.finish(S_OK)
}

/// Write [`ACCENT_COLOR`] to a `Color *` out-parameter.
fn write_ui_color(ctx: &mut HandlerContext<'_>, out: u64) -> Result<WinApiHandlerResult> {
    write_u32_out(ctx, out, ACCENT_COLOR)
}

// ── Dispatcher queue ───────────────────────────────────────────────────

/// `IDispatcherQueue`: 6 `CreateTimer`, 7/8 `TryEnqueue*`,
/// 9 `get_HasThreadAccess`, 10–13 the shutdown events.
fn dispatch_dispatcher_queue(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let out = arg(ctx, 1)?;
    match slot {
        // 6: CreateTimer(DispatcherQueueTimer **out) — no timer object exists.
        6 => {
            if out != 0 {
                write_u64(&mut *ctx.engine, out, 0)?;
            }
            ctx.finish(E_NOTIMPL)
        }
        // 7/8: TryEnqueue / TryEnqueueNextTick. This queue *is* the guest's own
        // thread, so a callback posted here would run on the thread that posted
        // it — which is exactly what a guest polling `HasThreadAccess` expects.
        // WIE answers TRUE and lets the caller invoke the delegate itself
        // rather than re-entering guest code from inside a dispatch.
        7 | 8 => write_bool_out(ctx, out, true),
        // 9: get_HasThreadAccess — always TRUE: one guest thread per queue.
        9 => write_bool_out(ctx, out, true),
        10..=13 => write_u64_out(ctx, out, 0),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IDispatcherQueueController`: 6 `get_DispatcherQueue`,
/// 7 `ShutdownQueueAsync`.
fn dispatch_dispatcher_controller(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    match slot {
        6 => {
            let out = arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let queue = alloc_object(
                &mut *ctx.engine,
                ctx.state,
                IFACE_DISPATCHER_QUEUE,
                "Windows.System.DispatcherQueue",
                Payload::DispatcherQueue,
            )?;
            if queue == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, queue)?;
            ctx.finish(S_OK)
        }
        7 => {
            let out = arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let op = async_op::completed_action(
                &mut *ctx.engine,
                ctx.state,
                "Windows.Foundation.IAsyncAction",
            )?;
            if op == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, op)?;
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `DispatcherQueueController.CreateOnCurrentThread` and
/// `DispatcherQueue.GetForCurrentThread`.
pub(crate) fn dispatch_dispatcher_statics(
    ctx: &mut HandlerContext<'_>,
    op: StaticsOp,
) -> Result<WinApiHandlerResult> {
    let out = arg(ctx, 1)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let (iface, class, payload) = if op == StaticsOp::CreateDispatcherQueue {
        ctx.state.winrt().next_dispatcher_queue();
        (
            IFACE_DISPATCHER_QUEUE_CONTROLLER,
            "Windows.System.DispatcherQueueController",
            Payload::DispatcherQueueController,
        )
    } else {
        (
            IFACE_DISPATCHER_QUEUE,
            "Windows.System.DispatcherQueue",
            Payload::DispatcherQueue,
        )
    };
    let object = alloc_object(&mut *ctx.engine, ctx.state, iface, class, payload)?;
    if object == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    write_u64(&mut *ctx.engine, out, object)?;
    ctx.finish(S_OK)
}

// ── System window and display ──────────────────────────────────────────

/// `ICoreWindow`: 6–57.
fn dispatch_core_window(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let out = arg(ctx, 1)?;
    // Lengths cross this interface in pixels of 96 DPI.
    let length = |pixels: i32| (f64::from(pixels) / crate::dpi::host_scale()) as f32;
    match slot {
        // 6/9/14: get_AutomationHostProvider, get_Dispatcher, get_PointerCursor
        // — no such object.
        6 | 9 | 14 => {
            if out != 0 {
                write_u64(&mut *ctx.engine, out, 0)?;
            }
            ctx.finish(S_OK)
        }
        // 7: get_Bounds(Rect *out) — the guest display, anchored at 0,0: four
        // `float`s.
        7 => {
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let display = ctx.state.display;
            let mut rect = [0_u8; 16];
            rect[8..12].copy_from_slice(&length(display.width).to_le_bytes());
            rect[12..16].copy_from_slice(&length(display.height).to_le_bytes());
            write_bytes(&mut *ctx.engine, out, &rect)?;
            ctx.finish(S_OK)
        }
        10 => write_u32_out(ctx, out, 0), // FlowDirection::LeftToRight
        // 12/17: get_IsInputEnabled, get_Visible.
        12 | 17 => write_bool_out(ctx, out, true),
        // 16: get_PointerPosition(Point *out) — two `float`s, like a `Size`.
        16 => {
            let (x, y) = ctx.state.cursor_pos().unwrap_or((0, 0));
            write_size_out(ctx, out, length(x), length(y))
        }
        // The setters, Activate, Close, and the pointer capture.
        11 | 13 | 15 | 18 | 19 | 22 | 23 => ctx.finish(S_OK),
        // 20/21: Get(Async)KeyState(VirtualKey, CoreVirtualKeyStates *out) —
        // nothing is held down between calls.
        20 | 21 => {
            let out_arg = arg(ctx, 2)?;
            write_u32_out(ctx, out_arg, 0)
        }
        // add_*(handler, token *out) and remove_*(token): no event ever fires.
        24..=57 if slot % 2 == 0 => {
            let token_out = arg(ctx, 2)?;
            write_u64_out(ctx, token_out, 0)
        }
        24..=57 => ctx.finish(S_OK),
        // 8: get_CustomProperties — there is no property set to hand out.
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IDisplayInformation`: 6–21.
fn dispatch_display_information(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let out = arg(ctx, 1)?;
    match slot {
        6 | 7 => write_u32_out(ctx, out, 1), // DisplayOrientations::Landscape
        // The add_*Changed(handler, token *out): none of the events ever fires.
        8 | 14 | 17 | 20 => {
            let token_out = arg(ctx, 2)?;
            write_u64_out(ctx, token_out, 0)
        }
        9 | 15 | 18 | 21 => ctx.finish(S_OK),
        // 10: get_ResolutionScale, in percent.
        10 => write_u32_out(ctx, out, crate::dpi::dpi() * 100 / crate::dpi::BASE),
        // 11: get_LogicalDpi, a `float` like the raw ones.
        11 => write_u32_out(ctx, out, (crate::dpi::dpi() as f32).to_bits()),
        12 | 13 => write_u32_out(ctx, out, 96.0_f32.to_bits()),
        16 => write_bool_out(ctx, out, false), // StereoEnabled
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `IApplicationView`: 6–18.
fn dispatch_application_view(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let out = arg(ctx, 1)?;
    match slot {
        6 | 7 | 10 | 11 => write_bool_out(ctx, out, false),
        8 | 9 | 16 => write_u32_out(ctx, out, 1),
        12 | 13 => write_bool_out(ctx, out, true),
        14 | 15 => {
            let code = write_hstring_out(&mut *ctx.engine, ctx.state, out, "WIE")?;
            ctx.finish(code)
        }
        17 => write_bool_out(ctx, out, true),
        18 => ctx.finish(S_OK),
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── Singleton statics ──────────────────────────────────────────────────

/// `CoreWindow.GetForCurrentThread`, `CoreApplication.Current`,
/// `ApplicationView.GetForCurrentView`, `DisplayInformation.GetForCurrentView`.
pub(crate) fn dispatch_singleton_statics(
    ctx: &mut HandlerContext<'_>,
    op: StaticsOp,
) -> Result<WinApiHandlerResult> {
    let out = arg(ctx, 1)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let (iface, class, payload) = match op {
        StaticsOp::CoreWindowCurrent => (
            IFACE_CORE_WINDOW,
            "Windows.UI.Core.CoreWindow",
            Payload::CoreWindow,
        ),
        StaticsOp::CoreApplicationCurrent => (
            IFACE_INSPECTABLE,
            "Windows.ApplicationModel.Core.CoreApplication",
            Payload::Inspectable,
        ),
        StaticsOp::ApplicationViewCurrent => (
            IFACE_APPLICATION_VIEW,
            "Windows.UI.ViewManagement.ApplicationView",
            Payload::ApplicationView,
        ),
        _ => (
            IFACE_DISPLAY_INFORMATION,
            "Windows.Graphics.Display.DisplayInformation",
            Payload::DisplayInformation,
        ),
    };
    let object = alloc_object(&mut *ctx.engine, ctx.state, iface, class, payload)?;
    if object == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    write_u64(&mut *ctx.engine, out, object)?;
    ctx.finish(S_OK)
}

// ── Service statics ────────────────────────────────────────────────────

/// The statics whose answer is a fixed, deterministic object or value.
pub(crate) fn dispatch_service_statics(
    ctx: &mut HandlerContext<'_>,
    op: StaticsOp,
) -> Result<WinApiHandlerResult> {
    match op {
        StaticsOp::CreateLanguage => {
            let out_arg = arg(ctx, 1)?;
            let tag = crate::winrt::read_hstring(&mut *ctx.engine, out_arg)?;
            let tag = if tag.is_empty() {
                "en-US".to_owned()
            } else {
                tag
            };
            let out = arg(ctx, 2)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let object = alloc_object(
                &mut *ctx.engine,
                ctx.state,
                IFACE_LANGUAGE,
                "Windows.Globalization.Language",
                Payload::Language(tag),
            )?;
            if object == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, object)?;
            ctx.finish(S_OK)
        }
        StaticsOp::HomeGeographicRegion => named_statics(
            ctx,
            IFACE_GEOGRAPHIC_REGION,
            "Windows.Globalization.GeographicRegion",
            Payload::Region("US".to_owned()),
        ),
        StaticsOp::PrimaryLanguage => {
            let out = arg(ctx, 1)?;
            let code = write_hstring_out(&mut *ctx.engine, ctx.state, out, "en-US")?;
            ctx.finish(code)
        }
        StaticsOp::Gamepads => {
            let out = arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let pad = alloc_object(
                &mut *ctx.engine,
                ctx.state,
                IFACE_GAMEPAD,
                "Windows.Gaming.Input.Gamepad",
                Payload::Gamepad(GamepadSnapshot::neutral()),
            )?;
            if pad == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            let vector = services::vector_object(
                &mut *ctx.engine,
                ctx.state,
                vec![super::Value::Object(pad)],
            )?;
            if vector == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, vector)?;
            ctx.finish(S_OK)
        }
        StaticsOp::SpeechVoices => {
            let out = arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let voice = alloc_object(
                &mut *ctx.engine,
                ctx.state,
                IFACE_NAMED,
                "Windows.Media.SpeechSynthesis.VoiceInformation",
                Payload::Named("WIE Speech Voice".to_owned()),
            )?;
            if voice == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            let vector = services::vector_object(
                &mut *ctx.engine,
                ctx.state,
                vec![super::Value::Object(voice)],
            )?;
            if vector == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, vector)?;
            ctx.finish(S_OK)
        }
        StaticsOp::DefaultAudioRender => {
            let out = arg(ctx, 2)?;
            let code = write_hstring_out(
                &mut *ctx.engine,
                ctx.state,
                out,
                r"\\?\SWD#MMDEVAPI#{0.0.0.00000000}.{wie}",
            )?;
            ctx.finish(code)
        }
        StaticsOp::InternetConnectionProfile => named_statics(
            ctx,
            IFACE_NAMED,
            "Windows.Networking.Connectivity.ConnectionProfile",
            Payload::Named("WIE Network".to_owned()),
        ),
        StaticsOp::DeviceFindAll => {
            let out = arg(ctx, 2)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let vector = services::vector_object(&mut *ctx.engine, ctx.state, Vec::new())?;
            if vector == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            let op = async_op::completed_operation(
                &mut *ctx.engine,
                ctx.state,
                "Windows.Foundation.IAsyncOperation`1",
                super::Value::Object(vector),
            )?;
            if op == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, op)?;
            ctx.finish(S_OK)
        }
        StaticsOp::BluetoothDefault => {
            let out = arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let adapter = alloc_object(
                &mut *ctx.engine,
                ctx.state,
                IFACE_NAMED,
                "Windows.Devices.Bluetooth.BluetoothAdapter",
                Payload::Named("WIE Bluetooth Adapter".to_owned()),
            )?;
            if adapter == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            let op = async_op::completed_operation(
                &mut *ctx.engine,
                ctx.state,
                "Windows.Foundation.IAsyncOperation`1",
                super::Value::Object(adapter),
            )?;
            if op == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, op)?;
            ctx.finish(S_OK)
        }
        StaticsOp::AccelerometerDefault => named_statics(
            ctx,
            IFACE_INSPECTABLE,
            "Windows.Devices.Sensors.Accelerometer",
            Payload::Inspectable,
        ),
        StaticsOp::GeolocationAccess => {
            let out = arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            // `GeolocationAccessStatus::Denied` — a headless host has no
            // location, and reporting Allowed would make a guest wait for a
            // position that never arrives.
            let op = async_op::completed_operation(
                &mut *ctx.engine,
                ctx.state,
                "Windows.Foundation.IAsyncOperation`1",
                super::Value::U32(1),
            )?;
            if op == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, op)?;
            ctx.finish(S_OK)
        }
        StaticsOp::SystemIdForPublisher => named_statics(
            ctx,
            IFACE_INSPECTABLE,
            "Windows.System.Profile.SystemIdentificationInfo",
            Payload::Inspectable,
        ),
        StaticsOp::LaunchUri => {
            let out = arg(ctx, 2)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            // Launching a URI out of the emulator is not something WIE does, so
            // the operation completes FALSE: a caller reports "not handled"
            // instead of a phantom success.
            let op = async_op::completed_operation(
                &mut *ctx.engine,
                ctx.state,
                "Windows.Foundation.IAsyncOperation`1",
                super::Value::Bool(false),
            )?;
            if op == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            write_u64(&mut *ctx.engine, out, op)?;
            ctx.finish(S_OK)
        }
        StaticsOp::Unsupported => {
            let out = arg(ctx, 1)?;
            write_bool_out(ctx, out, false)
        }
        StaticsOp::ColorBlack => {
            let out = arg(ctx, 4)?;
            write_u32_out(ctx, out, 0xFF00_0000)
        }
        StaticsOp::PackageCurrent => named_statics(
            ctx,
            IFACE_NAMED,
            "Windows.ApplicationModel.Package",
            Payload::Named("WIE.App".to_owned()),
        ),
        StaticsOp::HostNameFromString => {
            let out_arg = arg(ctx, 1)?;
            let tag = crate::winrt::read_hstring(&mut *ctx.engine, out_arg)?;
            let name = if tag.is_empty() {
                "localhost".to_owned()
            } else {
                tag
            };
            named_statics(
                ctx,
                IFACE_NAMED,
                "Windows.Networking.HostName",
                Payload::Named(name),
            )
        }
        StaticsOp::JsonParse => {
            let out_arg = arg(ctx, 1)?;
            let parsed = crate::winrt::read_hstring(&mut *ctx.engine, out_arg)?;
            named_statics(
                ctx,
                IFACE_NAMED,
                "Windows.Data.Json.JsonValue",
                Payload::Named(parsed),
            )
        }
        // The statics that reach this function are exactly the ones above.
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// Allocate an object of `payload` at `arg(0)` — the singleton statics tail.
fn named_statics(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    class: &str,
    payload: Payload,
) -> Result<WinApiHandlerResult> {
    let out = arg(ctx, 1)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let object = alloc_object(&mut *ctx.engine, ctx.state, iface, class, payload)?;
    if object == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    write_u64(&mut *ctx.engine, out, object)?;
    ctx.finish(S_OK)
}
