use crate::win64_args::arg;
use anyhow::{Context, Result};

use crate::gdi32::{FontEngine, FontKey, ResolvedFont, fontdb_weight_for, height_px_from_lf};
use crate::guest_layout::{BitmapInfoHeader, LogFontA, LogFontW};
use crate::guest_memory::{with_typed_read, write_u64 as write_guest_u64};
use crate::guest_string::{
    decode_ansi_lossy, decode_utf16_lossy, read_ansi_lossy as read_guest_ansi_lossy,
    read_utf16_lossy as read_guest_utf16_lossy,
};
use crate::handles::Hdc;
use crate::user32::low_i32;
use crate::win64_args::{ArgReg, read_arg};
use crate::{HandlerContext, WinApiHandlerResult, WinApiState};

use super::records::{DibSection, allocate_gdi_heap_block, swap_colorref};
use crate::kernel32::low_u32;

/// Handles `GDI32.dll!CreateSolidBrush`.
pub fn handle_create_solid_brush(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let color_raw = read_arg(engine, ArgReg::Rcx, "CreateSolidBrush")?;

    let color = swap_colorref(low_u32(color_raw, "CreateSolidBrush color")?);

    let handle = state.gdi_state().alloc_brush(color);

    tracing::debug!(handle = handle.as_u64(), color, "CreateSolidBrush");

    ctx.finish(handle.as_u64())
}

/// Handles `GDI32.dll!CreateBrushIndirect`: `LOGBRUSH` is `UINT lbStyle` @0,
/// `COLORREF lbColor` @4, `ULONG_PTR lbHatch` @8.
///
/// shortcut: a hatch or pattern brush fills with its plain color; draw the
/// pattern when an app shows one.
pub fn handle_create_brush_indirect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let brush_va = read_arg(ctx.engine, ArgReg::Rcx, "CreateBrushIndirect")?;
    let color = crate::guest_memory::read_u32(ctx.engine, brush_va.wrapping_add(4))
        .context("failed to read the CreateBrushIndirect LOGBRUSH color")?;
    let handle = ctx.state.gdi_state().alloc_brush(swap_colorref(color));
    ctx.finish(handle.as_u64())
}

/// Handles `GDI32.dll!CreatePatternBrush` — allocates a brush handle.
///
/// The bitmap is not retained — WIE's GDI has no pattern rasteriser — so the
/// record carries color 0 (black) and a fill with it paints that. Wine's
/// `comctl32` creates the toolbar background hatch this way and only ever
/// selects it.
pub fn handle_create_pattern_brush(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let bitmap = read_arg(engine, ArgReg::Rcx, "CreatePatternBrush")?;

    // shortcut: a brush has one color, so a pattern becomes its average; keep the
    // picture when a program needs to see the pattern itself.
    let mut sums = [0_u64; 3];
    let mut count = 0;
    if let Some(image) = crate::gdi32::canvas::Image::of_bitmap(state, bitmap) {
        for y in 0..image.height.min(MAX_PATTERN_ROWS) {
            for color in image.row(engine, y)? {
                let [blue, green, red, _] = color.to_le_bytes();
                for (sum, part) in sums.iter_mut().zip([red, green, blue]) {
                    *sum += u64::from(part);
                }
                count += 1;
            }
        }
    }
    let color = sums.iter().fold(0_u32, |color, sum| {
        color << 8 | u32::try_from(sum / count.max(1)).unwrap_or(0)
    });
    let handle = state.gdi_state().alloc_brush(color);

    tracing::debug!(handle = handle.as_u64(), "CreatePatternBrush");

    ctx.finish(handle.as_u64())
}

/// The rows of a pattern that count for its color.
const MAX_PATTERN_ROWS: i32 = 64;

/// Handles `GDI32.dll!CreatePen` (object allocated; stroke rendering deferred).
pub fn handle_create_pen(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let _style = read_arg(engine, ArgReg::Rcx, "CreatePen")?;
    let _width = read_arg(engine, ArgReg::Rdx, "CreatePen")?;
    let color_raw = read_arg(engine, ArgReg::R8, "CreatePen")?;

    let color = swap_colorref(low_u32(color_raw, "CreatePen color")?);

    let handle = state.gdi_state().alloc_pen(color);

    tracing::debug!(handle = handle.as_u64(), color, "CreatePen");

    ctx.finish(handle.as_u64())
}

/// Handles `GDI32.dll!CreateDIBSection`.
///
/// The pixels are a view of `hSection`, or zeroed memory from the process heap
/// without one.
pub fn handle_create_dib_section(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let _hdc = read_arg(engine, ArgReg::Rcx, "CreateDIBSection")?;

    let bmi_va = read_arg(engine, ArgReg::Rdx, "CreateDIBSection")?;

    let _usage = read_arg(engine, ArgReg::R8, "CreateDIBSection")?;

    let bits_out_va = read_arg(engine, ArgReg::R9, "CreateDIBSection")?;

    let (width_abs, height_abs, bit_count, height_signed) = if bmi_va != 0 {
        // BITMAPINFOHEADER (the fixed 40-byte header of a BITMAPINFO):
        // biWidth@4, biHeight@8, biBitCount@14 — one typed read. The layout is
        // pinned by the BitmapInfoHeader const-assert table.
        let (bi_width, bi_height, bit_count) =
            with_typed_read::<BitmapInfoHeader, _, _>(engine, bmi_va, |header| {
                Ok((
                    header.bi_width,
                    header.bi_height,
                    u32::from(header.bi_bit_count),
                ))
            })
            .context("failed to read CreateDIBSection BITMAPINFOHEADER")?;
        // Preserve the signed height: negative = top-down DIB.
        // Use absolute values only for stride/allocation calculations, and
        // clamp a zero height to 1 so it stays consistent with `height_abs`.
        let height_signed = if bi_height == 0 { 1 } else { bi_height };
        (
            bi_width.unsigned_abs().max(1),
            bi_height.unsigned_abs().max(1),
            bit_count.max(1),
            height_signed,
        )
    } else {
        (16, 16, 32, -240) // default bottom-up 16x16
    };

    let width = i32::try_from(width_abs).unwrap_or(i32::MAX);
    let depth = u16::try_from(bit_count).unwrap_or(0);
    let size = (width, height_signed);
    let section = arg(engine, 4)?;
    let handle = if section == 0 {
        new_bitmap(engine, state, size, depth, false)
    } else {
        let offset = arg(engine, 5)? & 0xFFFF_FFFF;
        bitmap_in_section(ctx, size, depth, section, offset)?
    };
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let Some(handle) = handle else {
        tracing::warn!(width_abs, height_abs, bit_count, "CreateDIBSection failed");
        return ctx.finish(0);
    };
    let bits_va = state
        .gdi_state()
        .find_dib(handle.into())
        .map_or(0, |dib| dib.bits_va);
    if bits_out_va != 0 {
        write_guest_u64(engine, bits_out_va, bits_va)
            .context("failed to write CreateDIBSection *ppvBits")?;
    }
    tracing::debug!(
        handle,
        bits_va,
        width_abs,
        height_signed,
        bit_count,
        "CreateDIBSection"
    );
    ctx.finish(handle)
}

/// A black bitmap with its pixels on the process heap; a negative height puts
/// the top row first. `device` is explained at [`DibSection::device`].
pub(crate) fn new_bitmap(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    (width, height): (i32, i32),
    depth: u16,
    device: bool,
) -> Option<u64> {
    let (stride, byte_len) = bitmap_extent((width, height), depth)?;
    let zeros = vec![
        0;
        usize::try_from(byte_len)
            .ok()
            .filter(|&len| len < 1 << 31)?
    ];
    let bits_va = allocate_gdi_heap_block(engine, state, byte_len.max(16));
    if bits_va == 0 || engine.mem_write(bits_va, &zeros).is_err() {
        return None;
    }
    let handle = state.gdi_state().alloc_bitmap_handle();
    state.gdi_state().dibs.push(DibSection {
        handle,
        width,
        height,
        bit_count: depth,
        stride,
        bits_va,
        byte_len,
        // Palettised depths start at the default ramp; a guest's real colors
        // arrive through `SetDIBColorTable`.
        color_table: super::default_dib_color_table(depth),
        device,
        view: 0,
    });
    Some(handle.as_u64())
}

/// The row stride and the size in bytes of a bitmap GDI can make.
fn bitmap_extent((width, height): (i32, i32), depth: u16) -> Option<(i32, u64)> {
    if width <= 0 || height == 0 || !matches!(depth, 1 | 4 | 8 | 16 | 24 | 32) {
        return None;
    }
    let stride = i32::try_from(crate::gdi32::canvas::row_stride(width, depth, 32)).ok()?;
    let byte_len = u64::from(stride.unsigned_abs()) * u64::from(height.unsigned_abs());
    Some((stride, byte_len))
}

/// A bitmap whose pixels lie `offset` bytes into a file mapping: a program and
/// its GPU process draw into one picture this way.
fn bitmap_in_section(
    ctx: &mut HandlerContext<'_>,
    (width, height): (i32, i32),
    depth: u16,
    section: u64,
    offset: u64,
) -> Result<Option<u64>> {
    const FILE_MAP_READ_WRITE: u64 = 2 | 4;
    let Some((stride, byte_len)) = bitmap_extent((width, height), depth) else {
        return Ok(None);
    };
    // A view starts at a multiple of 64 KiB, the pixels at any multiple of 4.
    let into = offset & 0xFFFF;
    let view = crate::kernel32::memory::map_view_of_file(
        ctx,
        section,
        FILE_MAP_READ_WRITE,
        0,
        offset - into,
        into + byte_len,
        0,
    )?;
    if view == 0 {
        return Ok(None);
    }
    let gdi = ctx.state.gdi_state();
    let handle = gdi.alloc_bitmap_handle();
    gdi.dibs.push(DibSection {
        handle,
        width,
        height,
        bit_count: depth,
        stride,
        bits_va: view + into,
        byte_len,
        color_table: super::default_dib_color_table(depth),
        device: false,
        view,
    });
    Ok(Some(handle.as_u64()))
}

/// Handles `GDI32.dll!CreateCompatibleBitmap(dc, width, height)`: as deep as the
/// screen, or monochrome for a DC that holds such a bitmap.
pub fn handle_create_compatible_bitmap(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let hdc = read_arg(engine, ArgReg::Rcx, "CreateCompatibleBitmap")?;
    let width = low_i32(
        read_arg(engine, ArgReg::Rdx, "CreateCompatibleBitmap")?,
        "cx",
    )?;
    let height = low_i32(
        read_arg(engine, ArgReg::R8, "CreateCompatibleBitmap")?,
        "cy",
    )?;
    let gdi = state.gdi_state();
    let selected = gdi
        .find_dc(Hdc::from(hdc))
        .and_then(|dc| dc.selected_bitmap);
    let selected = selected.and_then(|bitmap| gdi.find_dib(bitmap));
    let depth = selected.map_or(32, |dib| if dib.bit_count == 1 { 1 } else { 32 });
    let size = (width, height.saturating_neg());
    let handle = new_bitmap(engine, state, size, depth, true);
    ctx.finish(handle.unwrap_or(0))
}

/// Handles `GDI32.dll!CreateFontA`.
pub fn handle_create_font_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_create_font_impl(ctx, "CreateFontA", false)
}

/// Handles `GDI32.dll!CreateFontW`.
pub fn handle_create_font_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_create_font_impl(ctx, "CreateFontW", true)
}

/// Shared `CreateFontA/W` implementation.
///
/// Reads the 14 Win32 arguments (4 register args + 10 stack slots). Keeps the
/// attributes the font engine resolves: `cHeight` → px height, `cWeight` →
/// 400/700, `bItalic`, `iCharSet`, and `pszFaceName`. `lfWidth` is ignored
/// (proportional fonts).
fn handle_create_font_impl(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let height_raw = read_arg(engine, ArgReg::Rcx, api_name)?;
    // Arg 4 (`cWeight`) is the first stack slot, then bItalic, iCharSet and
    // iPitchAndFamily at their ABI indices.
    let weight_raw = low_u32(arg(engine, 4)?, "cWeight")
        .with_context(|| format!("failed to read {api_name} cWeight"))?;
    let italic_raw = low_u32(arg(engine, 5)?, "bItalic")
        .with_context(|| format!("failed to read {api_name} bItalic"))?;
    let charset_raw = low_u32(arg(engine, 8)?, "iCharSet")
        .with_context(|| format!("failed to read {api_name} iCharSet"))?;
    let pitch_and_family = low_u32(arg(engine, 12)?, "iPitchAndFamily")
        .with_context(|| format!("failed to read {api_name} iPitchAndFamily"))?;
    let face_name_va =
        arg(engine, 13).with_context(|| format!("failed to read {api_name} pszFaceName"))?;

    let face_name = if wide {
        read_guest_utf16_lossy(engine, face_name_va, 64)
    } else {
        read_guest_ansi_lossy(engine, face_name_va, 64)
    }
    .with_context(|| format!("failed to read {api_name} face name"))?;

    let height = low_i32(height_raw, api_name)?;
    let weight = fontdb_weight_for(i32::from_le_bytes(weight_raw.to_le_bytes()));
    let italic = italic_raw != 0;
    let charset = u8::try_from(charset_raw & 0xFF).unwrap_or(0);
    let pitch = u8::try_from(pitch_and_family & 0xFF).unwrap_or(0);

    let handle = state
        .gdi_state()
        .alloc_font(face_name.clone(), height, weight, italic, charset);
    state.gdi_state().set_font_pitch(handle, pitch);

    tracing::debug!(
        handle = handle.as_u64(),
        height,
        weight,
        italic,
        charset,
        pitch,
        face_name,
        api_name
    );

    ctx.finish(handle.as_u64())
}

/// Handles `GDI32.dll!CreateFontIndirectA`.
pub fn handle_create_font_indirect_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_create_font_indirect_impl(ctx, "CreateFontIndirectA", false)
}

/// Handles `GDI32.dll!CreateFontIndirectW`.
pub fn handle_create_font_indirect_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_create_font_indirect_impl(ctx, "CreateFontIndirectW", true)
}

/// Shared `CreateFontIndirectA/W` implementation.
///
/// Reads the guest LOGFONT in one typed view. `LOGFONTA` (60 bytes) and
/// `LOGFONTW` (92 bytes) share the header layout — `lfHeight` @0 …
/// `lfPitchAndFamily` @27 — and differ only in `lfFaceName` at offset 28
/// (`char[32]` for A, `wchar_t[32]` for W). The face name is decoded from the
/// struct's inline bytes, so the guest memory is touched once.
fn handle_create_font_indirect_impl(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let logfont_va = read_arg(engine, ArgReg::Rcx, api_name)?;

    if logfont_va == 0 {
        return ctx.finish(0);
    }

    let (height, weight, italic, charset, pitch, underline, strike_out, face_name) = if wide {
        with_typed_read::<LogFontW, _, _>(engine, logfont_va, |lf| {
            Ok((
                lf.height,
                lf.weight,
                lf.italic != 0,
                lf.charset,
                lf.pitch_and_family,
                lf.underline != 0,
                lf.strike_out != 0,
                decode_utf16_lossy(&lf.face_name),
            ))
        })
    } else {
        with_typed_read::<LogFontA, _, _>(engine, logfont_va, |lf| {
            Ok((
                lf.height,
                lf.weight,
                lf.italic != 0,
                lf.charset,
                lf.pitch_and_family,
                lf.underline != 0,
                lf.strike_out != 0,
                decode_ansi_lossy(&lf.face_name),
            ))
        })
    }
    .with_context(|| format!("failed to read {api_name} LOGFONT"))?;

    let weight = fontdb_weight_for(weight);
    let handle = state
        .gdi_state()
        .alloc_font(face_name.clone(), height, weight, italic, charset);
    state.gdi_state().set_font_pitch(handle, pitch);
    state
        .gdi_state()
        .set_font_effects(handle, strike_out, underline);

    tracing::debug!(
        handle = handle.as_u64(),
        height,
        weight,
        italic,
        strike_out,
        underline,
        charset,
        pitch,
        face_name,
        api_name
    );

    ctx.finish(handle.as_u64())
}

/// Resolve the font currently selected into `dc_handle` through the font
/// engine, returning the [`FontKey`] and the resolved px metrics.
///
/// A DC with no selected font (or an unknown DC/font) resolves the system
/// default: sans-serif, 16 px, regular. Returns `None` only when the system
/// font lookup itself fails.
pub(crate) fn resolve_dc_font(
    state: &WinApiState,
    dc_handle: u64,
    font_engine: &mut FontEngine,
) -> Option<(FontKey, ResolvedFont)> {
    let gdi = state.try_gdi_state()?;
    let font_handle = gdi.find_dc(Hdc::from(dc_handle))?.selected_font;
    resolve_stored_font(state, font_handle, font_engine)
}

/// Resolve the HFONT a window's `WM_SETFONT` stored (task 2.7) through the
/// font engine, returning the [`FontKey`] and the resolved px metrics.
///
/// A window with no stored font — or with an HFONT that is not in the GDI
/// font table — resolves the system default (sans-serif, 16 px, regular),
/// matching what the control paint paths drew before `WM_SETFONT` existed.
/// Returns `None` only when the system font lookup itself fails.
pub(crate) fn window_font_resolution(
    state: &WinApiState,
    hwnd: u64,
    font_engine: &mut FontEngine,
) -> Option<(FontKey, ResolvedFont)> {
    let stored = state
        .try_window_state()?
        .windows
        .iter()
        .find(|window| window.handle == crate::handles::Hwnd::from(hwnd))
        .map_or(crate::handles::Hfont::NULL, |window| window.font_handle);
    // A window with no stored font — or with an HFONT that is not in the GDI
    // font table (NULL / never set / stale / foreign) — resolves the system
    // default: sans-serif, 16 px, regular. A bad handle must never fail the
    // whole control paint.
    let (family, height, weight, italic, fixed_pitch, strike_out, underline) = state
        .try_gdi_state()
        .and_then(|gdi| gdi.find_font(stored))
        .map_or(
            (String::new(), 0, 400, false, false, false, false),
            |font| {
                (
                    font.family.clone(),
                    font.height,
                    font.weight,
                    font.italic,
                    font.pitch & 0x01 != 0,
                    font.strike_out,
                    font.underline,
                )
            },
        );
    let key = FontKey {
        family: family.to_ascii_lowercase(),
        weight,
        italic,
        fixed_pitch,
        strike_out,
        underline,
    };
    let resolved = font_engine.resolve(&key, height_px_from_lf(height))?;
    Some((key, resolved))
}

/// Resolve a window's stored font through [`window_font_resolution`], falling
/// back to the system default (sans-serif, 16 px, regular) when the stored
/// font cannot be resolved. Returns `None` only when the default lookup itself
/// fails — the resolution every control paint/measure/hit-test path needs, so
/// the per-site `match` + `FontKey::default()` fallback is folded here.
pub(crate) fn window_font_resolution_or_default(
    state: &WinApiState,
    hwnd: u64,
    font_engine: &mut FontEngine,
) -> Option<(FontKey, ResolvedFont)> {
    match window_font_resolution(state, hwnd, font_engine) {
        Some(key_and_resolved) => Some(key_and_resolved),
        None => {
            let default_key = FontKey::default();
            font_engine
                .resolve(&default_key, 16)
                .map(|resolved| (default_key, resolved))
        }
    }
}

/// Resolve an optional stored HFONT (or the system default when `None`) into
/// a [`FontKey`] + resolved px metrics. An HFONT absent from the GDI font
/// table fails the lookup (`None`) — the per-window path turns that into the
/// default fallback; the DC path surfaces it as an unresolved font. Shared by
/// the DC selected-font path and the per-window `WM_SETFONT` path.
fn resolve_stored_font(
    state: &WinApiState,
    font_handle: Option<crate::handles::Hfont>,
    font_engine: &mut FontEngine,
) -> Option<(FontKey, ResolvedFont)> {
    let gdi = state.try_gdi_state()?;
    let (family, height, weight, italic, fixed_pitch, strike_out, underline) = match font_handle {
        Some(font_handle) => {
            let font = gdi.find_font(font_handle)?;
            (
                font.family.clone(),
                font.height,
                font.weight,
                font.italic,
                font.pitch & 0x01 != 0,
                font.strike_out,
                font.underline,
            )
        }
        None => (String::new(), 0, 400, false, false, false, false),
    };
    let key = FontKey {
        family: family.to_ascii_lowercase(),
        weight,
        italic,
        fixed_pitch,
        strike_out,
        underline,
    };
    let resolved = font_engine.resolve(&key, height_px_from_lf(height))?;
    Some((key, resolved))
}
