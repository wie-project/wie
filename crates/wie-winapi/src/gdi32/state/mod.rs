use anyhow::{Context, Result};

use crate::guest_layout::{Bitmap, Size};
use crate::guest_memory::with_typed_write;
use crate::handles::{Hbitmap, Hbrush, Hdc, Hfont, Hpen};
use crate::win64_args::{ArgReg, read_arg};
use crate::{DisplayMetrics, HandlerContext, WinApiHandlerResult, WinApiState};

mod metrics;
pub(crate) mod objects;
mod records;

// Re-export everything the old single-file `state` module exposed, so
// `crate::gdi32::state::*` and the `pub use state::*` in gdi32/mod.rs keep
// resolving with identical visibilities.
pub use metrics::*;
pub use objects::*;
pub use records::*;

const FAKE_PREVIOUS_GDI_OBJECT_HANDLE: u64 = 0x0000_0000_6800_0001;
const BITMAP_STRUCT_SIZE: u64 = 32;
#[expect(dead_code)]
const FAKE_COMPATIBLE_DC_HANDLE: u64 = 0x0000_0000_6800_0100;
const FAKE_PIXEL_COLOR: u64 = 0x0000_0000_00ff_00ff;

/// Handle of the stock `WHITE_BRUSH` (0x6800_5001, matches `GetStockObject`).
pub(crate) const STOCK_WHITE_BRUSH_HANDLE: u64 = 0x0000_0000_6800_5001;
/// Handle of the stock `BLACK_BRUSH` (0x6800_5002, matches `GetStockObject`).
pub(crate) const STOCK_BLACK_BRUSH_HANDLE: u64 = 0x0000_0000_6800_5002;
/// Handle of the stock `GRAY_BRUSH`.
pub(crate) const STOCK_GRAY_BRUSH_HANDLE: u64 = 0x0000_0000_6800_5003;
/// Handle of the stock `NULL_BRUSH`.
pub(crate) const STOCK_NULL_BRUSH_HANDLE: u64 = 0x0000_0000_6800_5004;
/// Handle of the stock `LTGRAY_BRUSH`.
pub(crate) const STOCK_LTGRAY_BRUSH_HANDLE: u64 = 0x0000_0000_6800_5007;
/// Handle of the stock `DKGRAY_BRUSH`.
pub(crate) const STOCK_DKGRAY_BRUSH_HANDLE: u64 = 0x0000_0000_6800_5008;
/// Handle of the stock `WHITE_PEN`.
pub(crate) const STOCK_WHITE_PEN_HANDLE: u64 = 0x0000_0000_6800_5009;
/// Handle of the stock `BLACK_PEN`.
pub(crate) const STOCK_BLACK_PEN_HANDLE: u64 = 0x0000_0000_6800_500A;
/// Handle of the stock `NULL_PEN`.
pub(crate) const STOCK_NULL_PEN_HANDLE: u64 = 0x0000_0000_6800_500B;
/// Handle of the stock `SYSTEM_FONT`, the font of a DC that got no other.
pub(crate) const STOCK_SYSTEM_FONT_HANDLE: u64 = 0x0000_0000_6800_5005;
/// Handle of the stock `DC_BRUSH`, whose color `SetDCBrushColor` sets.
pub(crate) const STOCK_DC_BRUSH_HANDLE: u64 = 0x0000_0000_6800_500C;
/// Handle of the stock `DC_PEN`, whose color `SetDCPenColor` sets.
pub(crate) const STOCK_DC_PEN_HANDLE: u64 = 0x0000_0000_6800_500D;

/// Handles `GDI32.dll!GetObjectA`.
pub fn handle_get_object_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_get_object_impl(ctx, "GetObjectA")
}

/// Handles `GDI32.dll!GetObjectW`.
///
/// `GetObject` reports the same `BITMAP` regardless of the A/W spelling — the
/// object data is binary, not text — so this mirrors `GetObjectA` exactly.
pub fn handle_get_object_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_get_object_impl(ctx, "GetObjectW")
}

/// `sizeof(DIBSECTION)`: a `BITMAP`, a `BITMAPINFOHEADER`, three masks, a handle
/// and an offset.
const DIBSECTION_SIZE: u64 = 104;

fn handle_get_object_impl(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let object_handle = read_arg(engine, ArgReg::Rcx, api_name)?;

    let buffer_byte_len = read_arg(engine, ArgReg::Rdx, api_name)?;

    let object_buffer_va = read_arg(engine, ArgReg::R8, api_name)?;

    if let Some(description) = describe_object(ctx.state, object_handle, api_name == "GetObjectW") {
        let size = u64::try_from(description.len()).unwrap_or(0);
        if object_buffer_va == 0 {
            return ctx.finish(size);
        }
        // As much as fits: an old program may know a shorter structure.
        let wanted = size.min(buffer_byte_len & 0xFFFF_FFFF);
        let part = description.get(..usize::try_from(wanted)?);
        ctx.engine
            .mem_write(object_buffer_va, part.unwrap_or_default())
            .context("failed to write the object's description")?;
        return ctx.finish(wanted);
    }

    let can_write_bitmap =
        object_handle != 0 && object_buffer_va != 0 && buffer_byte_len >= BITMAP_STRUCT_SIZE;

    let return_value = if object_buffer_va == 0 && object_handle != 0 {
        BITMAP_STRUCT_SIZE
    } else if can_write_bitmap {
        // Win64 BITMAP (32 bytes, layout pinned by the Bitmap const-assert
        // table): LONG bmType @0 … WORD bmPlanes @16, WORD bmBitsPixel @18,
        // pad @20..23, LPVOID bmBits @24. The typed view zero-fills the pad
        // and leaves bmBits NULL, matching the old per-field writes.
        let dib = ctx
            .state
            .gdi_state()
            .find_dib(object_handle.into())
            .cloned();
        with_typed_write::<Bitmap, _, _>(engine, object_buffer_va, |bitmap| {
            bitmap.bm_type = 0;
            bitmap.bm_width = 16;
            bitmap.bm_height = 16;
            bitmap.bm_width_bytes = 64;
            bitmap.bm_planes = 1;
            bitmap.bm_bits_pixel = 32;
            bitmap.bm_bits = 0;
            if let Some(dib) = &dib {
                bitmap.bm_width = dib.width;
                bitmap.bm_height = dib.height.saturating_abs();
                bitmap.bm_width_bytes = dib.stride;
                bitmap.bm_bits_pixel = dib.bit_count;
                bitmap.bm_bits = if dib.device { 0 } else { dib.bits_va };
            }
            Ok(())
        })
        .context("failed to write BITMAP")?;
        match dib {
            Some(dib) if !dib.device && buffer_byte_len >= DIBSECTION_SIZE => {
                super::dib::write_dib_section_tail(
                    engine,
                    &dib,
                    object_buffer_va.saturating_add(BITMAP_STRUCT_SIZE),
                )?;
                DIBSECTION_SIZE
            }
            _ => BITMAP_STRUCT_SIZE,
        }
    } else {
        0
    };

    ctx.finish(return_value)
}

/// The `LOGFONT`, `LOGPEN` or `LOGBRUSH` of an object, `None` for a bitmap or an
/// unknown handle.
fn describe_object(state: &mut WinApiState, handle: u64, wide: bool) -> Option<Vec<u8>> {
    const BS_NULL: u32 = 1;
    const PS_NULL: u32 = 5;
    let words = |words: [u32; 4]| words.iter().flat_map(|word| word.to_le_bytes()).collect();
    let font = if handle == STOCK_SYSTEM_FONT_HANDLE {
        Some(records::stock_font_record(STOCK_SYSTEM_FONT))
    } else {
        state.gdi_state().find_font(handle.into()).cloned()
    };
    if let Some(font) = font {
        return Some(font.log_font(wide));
    }
    let object = GdiObject::classify(handle, state.gdi_state());
    let stock = stock_select_kind(handle);
    if stock == Some(StockSelectKind::Brush) || matches!(object, Some(GdiObject::Brush(_))) {
        // `UINT lbStyle`, `COLORREF lbColor` and, aligned to 8, `ULONG_PTR lbHatch`.
        let color = brush_color(state, handle.into());
        let style = if color.is_some() { 0 } else { BS_NULL };
        return Some(words([style, swap_colorref(color.unwrap_or(0)), 0, 0]));
    }
    if stock == Some(StockSelectKind::Pen) || matches!(object, Some(GdiObject::Pen(_))) {
        // `UINT lopnStyle`, `POINT lopnWidth`, `COLORREF lopnColor`.
        let color = pen_color(state, handle.into());
        let style = if color.is_some() { 0 } else { PS_NULL };
        return Some(words([style, 1, 0, swap_colorref(color.unwrap_or(0))]));
    }
    None
}

/// Stock object identifiers (wingdi.h). Verified against the Windows SDK:
/// WHITE_BRUSH 0, LTGRAY_BRUSH 1, GRAY_BRUSH 2, DKGRAY_BRUSH 3, BLACK_BRUSH 4,
/// NULL_BRUSH 5, WHITE_PEN 6, BLACK_PEN 7, NULL_PEN 8, SYSTEM_FONT 13,
/// DEFAULT_PALETTE 15. (The previous table mislabeled id 1 as BLACK_BRUSH —
/// id 1 is LTGRAY_BRUSH and BLACK_BRUSH is id 4 — which broke any guest that
/// requested `GetStockObject(BLACK_PEN)` = 7 or the true BLACK_BRUSH = 4.)
const STOCK_WHITE_BRUSH: u64 = 0;
const STOCK_LTGRAY_BRUSH: u64 = 1;
const STOCK_GRAY_BRUSH: u64 = 2;
const STOCK_DKGRAY_BRUSH: u64 = 3;
const STOCK_BLACK_BRUSH: u64 = 4;
const STOCK_NULL_BRUSH: u64 = 5;
const STOCK_WHITE_PEN: u64 = 6;
const STOCK_BLACK_PEN: u64 = 7;
const STOCK_NULL_PEN: u64 = 8;
const STOCK_SYSTEM_FONT: u64 = 13;
const STOCK_DEFAULT_PALETTE: u64 = 15;
const STOCK_DC_BRUSH: u64 = 18;
const STOCK_DC_PEN: u64 = 19;

/// Handles `GDI32.dll!GetStockObject` — returns predefined stock object handles.
pub fn handle_get_stock_object(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let stock_object_id = engine.read_rcx()? & 0xffff_ffff;
    let handle = match stock_object_id {
        STOCK_WHITE_BRUSH => STOCK_WHITE_BRUSH_HANDLE,
        STOCK_LTGRAY_BRUSH => STOCK_LTGRAY_BRUSH_HANDLE,
        STOCK_GRAY_BRUSH => STOCK_GRAY_BRUSH_HANDLE,
        STOCK_DKGRAY_BRUSH => STOCK_DKGRAY_BRUSH_HANDLE,
        STOCK_BLACK_BRUSH => STOCK_BLACK_BRUSH_HANDLE,
        STOCK_NULL_BRUSH => STOCK_NULL_BRUSH_HANDLE,
        STOCK_WHITE_PEN => STOCK_WHITE_PEN_HANDLE,
        STOCK_BLACK_PEN => STOCK_BLACK_PEN_HANDLE,
        STOCK_NULL_PEN => STOCK_NULL_PEN_HANDLE,
        STOCK_SYSTEM_FONT => STOCK_SYSTEM_FONT_HANDLE,
        STOCK_DC_BRUSH => STOCK_DC_BRUSH_HANDLE,
        STOCK_DC_PEN => STOCK_DC_PEN_HANDLE,
        10..=12 | 14 | 16 | 17 => ctx.state.gdi_state().stock_font(stock_object_id).as_u64(),
        STOCK_DEFAULT_PALETTE => 0x0000_0000_6800_5006,
        _ => 0, // NULL for unknown stock objects
    };
    ctx.finish(handle)
}

/// Handles `GDI32.dll!SelectObject`.
pub fn handle_select_object(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let dc_handle = read_arg(engine, ArgReg::Rcx, "SelectObject")?;

    let object_handle = read_arg(engine, ArgReg::Rdx, "SelectObject")?;

    // Scope the object-kind checks so the mutable borrow ends before find_dc_mut.
    let object_kind = GdiObject::classify(object_handle, state.gdi_state());
    // Stock brushes/pens never classify to `GdiObject` (0x6800_500x FAKE
    // range) but must still be recorded so the fill/stroke paths resolve the
    // DC's brush/pen color.
    let stock_kind = stock_select_kind(object_handle);

    let replaced =
        match (stock_kind, object_kind) {
            (Some(StockSelectKind::Brush), _) => state
                .gdi_state()
                .find_dc_mut(Hdc::from(dc_handle))
                .map(|dc| {
                    let old = dc.selected_brush.replace(Hbrush::from(object_handle));
                    Some(old.map_or(STOCK_WHITE_BRUSH_HANDLE, Hbrush::as_u64))
                }),
            (Some(StockSelectKind::Pen), _) => state
                .gdi_state()
                .find_dc_mut(Hdc::from(dc_handle))
                .map(|dc| {
                    let old = dc.selected_pen.replace(Hpen::from(object_handle));
                    Some(old.map_or(STOCK_BLACK_PEN_HANDLE, Hpen::as_u64))
                }),
            (None, Some(GdiObject::Dib(bitmap))) => state
                .gdi_state()
                .find_dc_mut(Hdc::from(dc_handle))
                .map(|dc| dc.selected_bitmap.replace(bitmap).map(Hbitmap::as_u64)),
            (None, Some(GdiObject::Brush(brush))) => state
                .gdi_state()
                .find_dc_mut(Hdc::from(dc_handle))
                .map(|dc| {
                    let old = dc.selected_brush.replace(brush);
                    Some(old.map_or(STOCK_WHITE_BRUSH_HANDLE, Hbrush::as_u64))
                }),
            (None, Some(GdiObject::Pen(pen))) => state
                .gdi_state()
                .find_dc_mut(Hdc::from(dc_handle))
                .map(|dc| {
                    let old = dc.selected_pen.replace(pen);
                    Some(old.map_or(STOCK_BLACK_PEN_HANDLE, Hpen::as_u64))
                }),
            (None, Some(GdiObject::Font(font))) => state
                .gdi_state()
                .find_dc_mut(Hdc::from(dc_handle))
                .map(|dc| {
                    let old = dc.selected_font.replace(font);
                    Some(old.map_or(STOCK_SYSTEM_FONT_HANDLE, Hfont::as_u64))
                }),
            // Back to what the DC began with.
            (None, None) if object_handle == STOCK_SYSTEM_FONT_HANDLE => state
                .gdi_state()
                .find_dc_mut(Hdc::from(dc_handle))
                .map(|dc| {
                    let old = dc.selected_font.take();
                    Some(old.map_or(STOCK_SYSTEM_FONT_HANDLE, Hfont::as_u64))
                }),
            (None, None) if object_handle == FAKE_PREVIOUS_GDI_OBJECT_HANDLE => state
                .gdi_state()
                .find_dc_mut(Hdc::from(dc_handle))
                .map(|dc| dc.selected_bitmap.take().map(Hbitmap::as_u64)),
            (None, None) => None,
        };
    tracing::debug!(
        target: "wie_gdi",
        dc = format_args!("0x{dc_handle:#x}"),
        object = format_args!("0x{object_handle:#x}"),
        replaced = replaced.is_some(),
        "SelectObject"
    );

    if let Some(replaced) = replaced {
        let return_value = replaced.unwrap_or(FAKE_PREVIOUS_GDI_OBJECT_HANDLE);
        return ctx.finish(return_value);
    }

    // For fonts and unknown DCs/objects, return the fake handle.
    ctx.finish(FAKE_PREVIOUS_GDI_OBJECT_HANDLE)
}

/// Handles `GDI32.dll!GetTextExtentPoint32A`.
pub fn handle_get_text_extent_point_32_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    handle_get_text_extent_point_32_impl(ctx, "GetTextExtentPoint32A", false)
}

/// Handles `GDI32.dll!GetTextExtentPoint32W`.
pub fn handle_get_text_extent_point_32_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    handle_get_text_extent_point_32_impl(ctx, "GetTextExtentPoint32W", true)
}

fn handle_get_text_extent_point_32_impl(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let device_context_handle = read_arg(engine, ArgReg::Rcx, api_name)?;

    let text_va = read_arg(engine, ArgReg::Rdx, api_name)?;

    let character_count = read_arg(engine, ArgReg::R8, api_name)?;

    let size_va = read_arg(engine, ArgReg::R9, api_name)?;

    let char_count = u32::try_from(character_count & u64::from(u32::MAX))
        .unwrap_or(0)
        .min(4096);

    // Width = the sum of the per-glyph advances of the resolved font (the
    // same advances the rasterizer uses, including the CJK fallback), so the
    // extent always matches the drawn text. Height = ascent + descent.
    let (width, height) = state.with_font_engine(|state, font_engine| -> Result<(i32, i32)> {
        let resolved = resolve_dc_font(state, device_context_handle, font_engine);
        match resolved {
            Some((key, resolved)) => {
                let chars = crate::gdi32::text::read_text_chars(engine, text_va, char_count, wide)?;
                // No String round trip: the advance lane takes the raw code
                // points directly (and reuses one cached lookup key across
                // all characters — no per-char allocations).
                let scaled = resolved.scaled();
                let width = font_engine.text_advance_codepoints(&scaled, &resolved, &key, &chars);
                Ok((width, resolved.line_height()))
            }
            None => Ok((0, 16)),
        }
    })?;

    let width = width.max(0);
    let height = height.max(0);

    if size_va != 0 {
        // SIZE is LONG cx @0, LONG cy @4 — one typed write (the values are
        // non-negative i32, so the i32 fields carry the exact guest bytes the
        // old u32 writes produced).
        with_typed_write::<Size, _, _>(engine, size_va, |size| {
            size.cx = width;
            size.cy = height;
            Ok(())
        })
        .with_context(|| format!("failed to write SIZE for {api_name}"))?;
    }

    let return_value = u64::from(size_va != 0);

    ctx.finish(return_value)
}

/// Handles `GDI32.dll!CreateCompatibleDC`.
pub fn handle_create_compatible_dc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let _source_device_context = read_arg(engine, ArgReg::Rcx, "CreateCompatibleDC")?;

    let dc_handle = state.gdi_state().alloc_dc(DcKind::Memory);

    ctx.finish(dc_handle.as_u64())
}

/// Handles `GDI32.dll!GetDeviceCaps`.
///
/// Returns plausible values for the session's DisplayMetrics desktop at
/// 96-dpi logical scale so Lunar Magic's display-mode probes succeed without
/// real GDI. Print DCs branch FIRST and report the print-job geometry (300
/// DPI, the paper size in device px) — the canvas always matches whatever
/// this reports.
pub fn handle_get_device_caps(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let hdc = read_arg(engine, ArgReg::Rcx, "GetDeviceCaps")?;

    let index = read_arg(engine, ArgReg::Rdx, "GetDeviceCaps")?;

    let is_print = matches!(
        state.gdi_state().find_dc(Hdc::from(hdc)).map(|dc| dc.kind),
        Some(DcKind::Print(_))
    );
    let return_value = if is_print {
        print_dc_caps(state, hdc, index)
    } else {
        screen_dc_caps(index, state.display)
    };

    tracing::debug!(index, return_value, "GetDeviceCaps");

    ctx.finish(return_value)
}

/// The fake screen caps table for the session's DisplayMetrics desktop
/// (shared by non-print DCs and the print fallback when a `Print`-typed
/// record has no job — a torn state).
fn screen_dc_caps(index: u64, display: DisplayMetrics) -> u64 {
    // Common GetDeviceCaps indices from wingdi.h.
    // Identical return values are intentionally merged (clippy match_same_arms).
    match index {
        0 => 0x4000,                               // DRIVERVERSION
        2 | 26 | 112 | 113 | 119 | 121 => 0, // TECHNOLOGY, PDEVICESIZE, offsets, BLTALIGNMENT, COLORMGMTCAPS
        4 => display.width_mm(),             // HORZSIZE mm at the 96-dpi logical baseline
        6 => display.height_mm(),            // VERTSIZE mm
        8 | 110 | 118 => display.width_metric(), // HORZRES / PHYSICALWIDTH / DESKTOPHORZRES
        10 | 111 | 117 => display.height_metric(), // VERTRES / PHYSICALHEIGHT / DESKTOPVERTRES
        12 => 32,                            // BITSPIXEL
        14 | 16 | 18 | 20 | 22 | 36 => 1,    // PLANES, NUMBRUSHES/PENS/MARKERS/FONTS, CLIPCAPS
        24 => u64::MAX,                      // NUMCOLORS (-1 for >8bpp, sign-extended int)
        28 => 0x1ff,                         // CURVECAPS
        30 => 0xfe,                          // LINECAPS
        32 => 0xff,                          // POLYGONALCAPS
        34 => 0x7007,                        // TEXTCAPS
        38 => 0x7e99,                        // RASTERCAPS
        40 | 42 => 36,                       // ASPECTX / ASPECTY
        44 => 51,                            // ASPECTXY
        88 | 90 => u64::from(crate::dpi::dpi()), // LOGPIXELSX / LOGPIXELSY
        104 => 256,                          // SIZEPALETTE
        106 => 20,                           // NUMRESERVED
        108 => 24,                           // COLORRES
        114 | 115 => 100,                    // SCALINGFACTORX / Y
        116 => 60,                           // VREFRESH
        120 => 3,                            // SHADEBLENDCAPS
        _ => {
            tracing::debug!(index, "GetDeviceCaps unknown index; returning 0");
            0
        }
    }
}

/// The print-device caps for a print DC: 300 DPI, the job's paper geometry,
/// no hardware margins (PHYSICALOFFSET = 0 — a documented P1a deviation).
/// Color/plane/caps values reuse the screen table's.
fn print_dc_caps(state: &mut WinApiState, hdc: u64, index: u64) -> u64 {
    let Some(job) = state.gdi_state().find_print_job(Hdc::from(hdc)) else {
        tracing::debug!(
            index,
            "GetDeviceCaps: print DC without a job; screen fallback"
        );
        return screen_dc_caps(index, state.display);
    };
    let (paper_w, paper_h) = job.paper_px;
    let (size_w, size_h) = job.paper_mm;
    match index {
        88 | 90 => u64::from(job.dpi),  // LOGPIXELSX / LOGPIXELSY
        8 | 110 => u64::from(paper_w),  // HORZRES / PHYSICALWIDTH
        10 | 111 => u64::from(paper_h), // VERTRES / PHYSICALHEIGHT
        112 | 113 => 0,                 // PHYSICALOFFSETX / PHYSICALOFFSETY
        4 => u64::from(size_w),         // HORZSIZE mm
        6 => u64::from(size_h),         // VERTSIZE mm
        12 => 32,                       // BITSPIXEL
        14 => 1,                        // PLANES
        24 => u64::MAX,                 // NUMCOLORS
        34 => 0x7007,                   // TEXTCAPS (screen value)
        38 => 0x7e99,                   // RASTERCAPS (screen value)
        _ => {
            tracing::debug!(index, "GetDeviceCaps(print) unknown index; returning 0");
            0
        }
    }
}

/// Handles `GDI32.dll!GetPixel`.
pub fn handle_get_pixel(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _device_context_handle = read_arg(engine, ArgReg::Rcx, "GetPixel")?;

    let _x = read_arg(engine, ArgReg::Rdx, "GetPixel")?;

    let _y = read_arg(engine, ArgReg::R8, "GetPixel")?;

    ctx.finish(FAKE_PIXEL_COLOR)
}

/// Handles `GDI32.dll!DeleteDC`.
pub fn handle_delete_dc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let device_context_handle = read_arg(engine, ArgReg::Rcx, "DeleteDC")?;

    // Print DCs own a job whose canvases can be ~34 MB each — drop it with
    // the DC so the pages do not leak for the session's lifetime.
    let is_print = matches!(
        state
            .gdi_state()
            .find_dc(Hdc::from(device_context_handle))
            .map(|dc| dc.kind),
        Some(DcKind::Print(_))
    );
    if is_print {
        state
            .gdi_state()
            .remove_print_job(Hdc::from(device_context_handle));
    }
    state
        .gdi_state()
        .remove_dc(Hdc::from(device_context_handle));

    let return_value = u64::from(device_context_handle != 0);

    ctx.finish(return_value)
}

/// Handles `GDI32.dll!DeleteObject`.
pub fn handle_delete_object(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let object_handle = read_arg(engine, ArgReg::Rcx, "DeleteObject")?;

    // Free known GDI objects; the return value preserves the historical
    // "any non-zero handle succeeds" behavior for unknown handles.
    let object = GdiObject::classify(object_handle, state.gdi_state());
    let existed = object.is_some();
    if existed {
        let gdi = state.gdi_state();
        match object {
            Some(GdiObject::Dib(bitmap)) => {
                let dib = gdi.find_dib(bitmap).cloned();
                gdi.remove_dib(bitmap);
                if let Some(dib) = dib.as_ref().filter(|dib| dib.view != 0) {
                    crate::kernel32::memory::unmap_view_of_file(engine, state, dib.view)?;
                }
                // Only `new_bitmap` makes these; a DIB section may lie in memory
                // the guest owns.
                if let Some(dib) = dib.filter(|dib| dib.device) {
                    let heap = &state.heap_state.heap;
                    let mut heap = heap.lock().unwrap_or_else(|e| e.into_inner());
                    let _freed = heap.free_coherent(engine, dib.bits_va);
                }
            }
            Some(GdiObject::Brush(brush)) => gdi.remove_brush(brush),
            Some(GdiObject::Pen(pen)) => gdi.remove_pen(pen),
            Some(GdiObject::Font(font)) => gdi.remove_font(font),
            None => {}
        }
    }

    let return_value = u64::from(existed || object_handle != 0);

    ctx.finish(return_value)
}

// --- Phase 2b: Real GDI handle table ---

/// Real (non-FAKE) DC handle base — disjoint from 0x6800_xxxx FAKE range.
const DC_HANDLE_BASE: u64 = 0x0000_0000_6810_0000;
const DC_HANDLE_STRIDE: u64 = 0x10;
/// Real (non-FAKE) bitmap/DIB handle base.
const BITMAP_HANDLE_BASE: u64 = 0x0000_0000_6820_0000;
const BITMAP_HANDLE_STRIDE: u64 = 0x10;
/// Real (non-FAKE) brush handle base.
const BRUSH_HANDLE_BASE: u64 = 0x0000_0000_6830_0000;
const BRUSH_HANDLE_STRIDE: u64 = 0x10;
/// Real (non-FAKE) pen handle base.
const PEN_HANDLE_BASE: u64 = 0x0000_0000_6840_0000;
const PEN_HANDLE_STRIDE: u64 = 0x10;
/// Real (non-FAKE) font handle base.
const FONT_HANDLE_BASE: u64 = 0x0000_0000_6850_0000;
const FONT_HANDLE_STRIDE: u64 = 0x10;
