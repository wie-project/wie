use anyhow::{Context, Result};

use crate::guest_layout::{CHARS_A, CHARS_W, TextMetricA, TextMetricW};
use crate::guest_memory::with_typed_write;
use crate::handles::Hdc;
use crate::{HandlerContext, WinApiHandlerResult, WinApiState};

use super::objects::resolve_dc_font;
use super::records::swap_colorref;
use crate::kernel32::low_u32;
use crate::win64_args::{ArgReg, arg, read_arg};

/// Round an `f32` px metric to an `i32`.
fn round_i32(value: f32) -> i32 {
    value.round() as i32
}

/// The TEXTMETRIC fields both variants compute from the DC's resolved font.
struct TextMetrics {
    height: i32,
    ascent: i32,
    descent: i32,
    internal_leading: i32,
    external_leading: i32,
    avg_width: i32,
    max_width: i32,
    weight: i32,
    italic: bool,
    charset: u8,
}

/// Resolve the DC's selected font into the shared TEXTMETRIC fields.
///
/// Mirrors the A path exactly (same px metrics the rasterizer uses, same
/// fallback for an unresolved font), so `GetTextMetricsA` and `GetTextMetricsW`
/// can never disagree.
fn resolve_text_metrics(state: &mut WinApiState, hdc: u64) -> TextMetrics {
    let (resolved, charset, bold, italic) = state.with_font_engine(|state, font_engine| {
        let resolved = resolve_dc_font(state, hdc, font_engine);
        match resolved {
            Some((key, resolved)) => {
                let charset = state
                    .try_gdi_state()
                    .and_then(|gdi| gdi.find_dc(Hdc::from(hdc)))
                    .and_then(|dc| dc.selected_font)
                    .and_then(|font_handle| {
                        state
                            .try_gdi_state()
                            .and_then(|gdi| gdi.find_font(font_handle))
                    })
                    .map_or(0, |font| font.charset);
                (Some(resolved), charset, key.weight >= 600, key.italic)
            }
            None => (None, 0, false, false),
        }
    });

    let (height, ascent, descent, internal_leading, external_leading, avg_width, max_width) =
        match resolved {
            Some(resolved) => {
                let ascent = round_i32(resolved.ascent);
                // ab_glyph's descent is negative (below the baseline); GDI
                // reports the positive magnitude.
                let descent = 0_i32.saturating_sub(round_i32(resolved.descent));
                let external = round_i32(resolved.line_gap);
                // tmHeight = tmAscent + tmDescent (the Windows invariant).
                // The external leading is NOT folded in here — line
                // spacing is tmHeight + tmExternalLeading, which equals
                // the font engine's line_height() (ascent + |descent| +
                // gap), the value every line-based API uses.
                let height = ascent.saturating_add(descent);
                // Internal leading: the part of the line height above the
                // em square (zero for fonts whose typo span fits the em).
                let internal =
                    round_i32((resolved.ascent - resolved.descent - resolved.scale).max(0.0));
                (
                    height,
                    ascent,
                    descent,
                    internal,
                    external,
                    resolved.avg_advance,
                    resolved.max_advance,
                )
            }
            None => (16, 12, 3, 0, 0, 8, 8),
        };

    TextMetrics {
        height,
        ascent,
        descent,
        internal_leading,
        external_leading,
        avg_width,
        max_width,
        weight: if bold { 700 } else { 400 },
        italic,
        charset,
    }
}

/// Handles `GDI32.dll!GetTextMetricsA`.
///
/// Fills a `TEXTMETRICA` from the resolved system font (px metrics shared
/// with the rasterizer and `GetTextExtentPoint32`).
pub fn handle_get_text_metrics_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let hdc = read_arg(engine, ArgReg::Rcx, "GetTextMetricsA")?;

    let metrics_va = read_arg(engine, ArgReg::Rdx, "GetTextMetricsA")?;

    let success = metrics_va != 0;
    if success {
        let metrics = resolve_text_metrics(state, hdc);
        // Variable pitch (TMPF_FIXED_PITCH, which means the opposite). Not
        // TMPF_TRUETYPE: `GetFontData` serves no tables.
        let pitch_and_family: u8 = 0x01;

        // TEXTMETRICA: 11 LONGs, 9 BYTEs, 3 pad bytes = 56 bytes. The typed
        // view zero-fills first, so the char fields (44..52), overhang, and
        // digitized-aspect fields read as zero exactly like the old
        // per-field writes left them.
        with_typed_write::<TextMetricA, _, _>(engine, metrics_va, |tm| {
            tm.height = metrics.height;
            tm.ascent = metrics.ascent;
            tm.descent = metrics.descent;
            tm.internal_leading = metrics.internal_leading;
            tm.external_leading = metrics.external_leading;
            tm.avg_char_width = metrics.avg_width;
            tm.max_char_width = metrics.max_width;
            tm.weight = metrics.weight;
            tm.overhang = 0;
            tm.digitized_aspect_x = 0;
            tm.digitized_aspect_y = 0;
            tm.italic = u8::from(metrics.italic);
            tm.pitch_and_family = pitch_and_family;
            tm.charset = metrics.charset;
            (tm.first_char, tm.last_char, tm.default_char, tm.break_char) = CHARS_A;
            Ok(())
        })
        .context("failed to write TEXTMETRICA")?;
    }

    let return_value = u64::from(success);
    ctx.finish(return_value)
}

/// Handles `GDI32.dll!GetTextMetricsW`.
///
/// Same metrics as `GetTextMetricsA` in the `TEXTMETRICW` layout — the four
/// leading `WCHAR` character fields (tmFirstChar/tmLastChar/tmDefaultChar/
/// tmBreakChar) widen to 2 bytes and the BYTE flags shift to offset 52.
pub fn handle_get_text_metrics_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let hdc = read_arg(engine, ArgReg::Rcx, "GetTextMetricsW")?;

    let metrics_va = read_arg(engine, ArgReg::Rdx, "GetTextMetricsW")?;

    let success = metrics_va != 0;
    if success {
        let metrics = resolve_text_metrics(state, hdc);
        write_text_metrics_w(engine, metrics_va, &metrics)?;
    }

    let return_value = u64::from(success);
    ctx.finish(return_value)
}

/// Writes `metrics` as a `TEXTMETRICW` at `metrics_va`.
fn write_text_metrics_w(
    engine: &mut dyn wie_cpu::CpuEngine,
    metrics_va: u64,
    metrics: &TextMetrics,
) -> Result<()> {
    // Variable pitch (TMPF_FIXED_PITCH, which means the opposite). Not
    // TMPF_TRUETYPE: `GetFontData` serves no tables.
    let pitch_and_family: u8 = 0x01;

    // TEXTMETRICW: 11 LONGs, 4 WCHARs, 5 BYTEs, 3 pad bytes = 60 bytes.
    // The char fields widen to WCHAR (44..51) and the flags shift to
    // 52..56 — the layout verified by the TextMetricW const-assert table.
    with_typed_write::<TextMetricW, _, _>(engine, metrics_va, |tm| {
        tm.height = metrics.height;
        tm.ascent = metrics.ascent;
        tm.descent = metrics.descent;
        tm.internal_leading = metrics.internal_leading;
        tm.external_leading = metrics.external_leading;
        tm.avg_char_width = metrics.avg_width;
        tm.max_char_width = metrics.max_width;
        tm.weight = metrics.weight;
        tm.overhang = 0;
        tm.digitized_aspect_x = 0;
        tm.digitized_aspect_y = 0;
        tm.italic = u8::from(metrics.italic);
        tm.pitch_and_family = pitch_and_family;
        tm.charset = metrics.charset;
        (tm.first_char, tm.last_char, tm.default_char, tm.break_char) = CHARS_W;
        Ok(())
    })
    .context("failed to write TEXTMETRICW")
}

/// Handles `GDI32.dll!GdiGetCharDimensions` (comctl32 v6 dialog-unit sizing).
///
/// Wine's definition: the average width is the extent of the 52 ASCII letters,
/// `(cx / 26 + 1) / 2`; `height` receives `tmHeight`. Returns 0 on failure.
pub fn handle_gdi_get_char_dimensions(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const ALPHABET: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let hdc = read_arg(engine, ArgReg::Rcx, "GdiGetCharDimensions")?;
    let metrics_va = read_arg(engine, ArgReg::Rdx, "GdiGetCharDimensions")?;
    let height_va = read_arg(engine, ArgReg::R8, "GdiGetCharDimensions")?;

    let metrics = resolve_text_metrics(state, hdc);
    let extent = state.with_font_engine(|state, font_engine| {
        resolve_dc_font(state, hdc, font_engine).map(|(key, resolved)| {
            let chars: Vec<u32> = ALPHABET.chars().map(u32::from).collect();
            font_engine.text_advance_codepoints(&resolved.scaled(), &resolved, &key, &chars)
        })
    });
    // No resolvable font: fall back to the metric average for 52 glyphs.
    let cx = extent
        .unwrap_or(metrics.avg_width.saturating_mul(52))
        .max(0);

    if metrics_va != 0 {
        write_text_metrics_w(engine, metrics_va, &metrics)?;
    }
    if height_va != 0 {
        crate::guest_memory::write_i32(engine, height_va, metrics.height)
            .context("GdiGetCharDimensions height")?;
    }
    let average = (cx / 26 + 1) / 2;
    ctx.finish(u64::from(average.unsigned_abs()))
}

/// Handles `GDI32.dll!SetTextColor` (stores on the DC, returns previous color).
pub fn handle_set_text_color(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let hdc = read_arg(engine, ArgReg::Rcx, "SetTextColor")?;
    let color_raw = read_arg(engine, ArgReg::Rdx, "SetTextColor")?;

    let color = swap_colorref(low_u32(color_raw, "SetTextColor color")?);

    let previous = state
        .gdi_state()
        .find_dc_mut(Hdc::from(hdc))
        .map_or(0, |dc| std::mem::replace(&mut dc.text_color, color));

    ctx.finish(u64::from(swap_colorref(previous)))
}

/// Handles `GDI32.dll!SetBkColor` (stores on the DC, returns previous color).
pub fn handle_set_bk_color(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let hdc = read_arg(engine, ArgReg::Rcx, "SetBkColor")?;
    let color_raw = read_arg(engine, ArgReg::Rdx, "SetBkColor")?;

    let color = swap_colorref(low_u32(color_raw, "SetBkColor color")?);

    let previous = state
        .gdi_state()
        .find_dc_mut(Hdc::from(hdc))
        .map_or(0x00ff_ffff, |dc| std::mem::replace(&mut dc.bk_color, color));

    ctx.finish(u64::from(swap_colorref(previous)))
}

/// Handles `GDI32.dll!GetBkColor`: `CLR_INVALID` for what is no DC.
pub fn handle_get_bk_color(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let hdc = read_arg(ctx.engine, ArgReg::Rcx, "GetBkColor")?;
    let dc = ctx.state.gdi_state().find_dc_mut(Hdc::from(hdc));
    let color = dc.map_or(u32::MAX, |dc| swap_colorref(dc.bk_color));
    ctx.finish(u64::from(color))
}

/// Handles `GDI32.dll!SetBkMode` (stores on the DC, returns previous mode).
///
/// `TRANSPARENT = 1`, `OPAQUE = 2` (wingdi.h).
pub fn handle_set_bk_mode(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let hdc = read_arg(engine, ArgReg::Rcx, "SetBkMode")?;
    let mode_raw = read_arg(engine, ArgReg::Rdx, "SetBkMode")?;

    let mode = low_u32(mode_raw, "SetBkMode mode")?;

    let previous = state
        .gdi_state()
        .find_dc_mut(Hdc::from(hdc))
        .map_or(2, |dc| std::mem::replace(&mut dc.bk_mode, mode));

    ctx.finish(u64::from(previous))
}

/// Handles `GDI32.dll!SetTextAlign` — stores the flags on the DC and returns the
/// previous ones, `GDI_ERROR` for a handle that names no DC.
pub fn handle_set_text_align(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let hdc = read_arg(&mut *ctx.engine, ArgReg::Rcx, "SetTextAlign")?;
    let align = low_u32(
        read_arg(&mut *ctx.engine, ArgReg::Rdx, "SetTextAlign")?,
        "align",
    )?;
    let previous = ctx
        .state
        .gdi_state()
        .find_dc_mut(Hdc::from(hdc))
        .map_or(GDI_ERROR, |dc| {
            u64::from(std::mem::replace(&mut dc.text_align, align))
        });
    ctx.finish(previous)
}

/// Handles `GDI32.dll!SetLayout` — stores the flags on the DC and returns the
/// previous ones, `GDI_ERROR` for a handle that names no DC.
pub fn handle_set_layout(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let hdc = read_arg(&mut *ctx.engine, ArgReg::Rcx, "SetLayout")?;
    let layout = low_u32(
        read_arg(&mut *ctx.engine, ArgReg::Rdx, "SetLayout")?,
        "layout",
    )?;
    let previous = ctx
        .state
        .gdi_state()
        .find_dc_mut(Hdc::from(hdc))
        .map_or(GDI_ERROR, |dc| {
            u64::from(std::mem::replace(&mut dc.layout, layout))
        });
    ctx.finish(previous)
}

/// `GDI_ERROR` — the `DWORD` a GDI query returns when it has no data to hand
/// back (wingdi.h).
const GDI_ERROR: u64 = 0xFFFF_FFFF;

/// The advance `GetCharWidthW` reports for every glyph of a DC without a font.
const CHAR_WIDTH_PX: i32 = 8;

/// Cap on the characters one `GetCharWidthW` fills: the range comes straight
/// from the guest, and a hostile `[0, 0xFFFF_FFFF]` must not size a host loop.
const MAX_CHAR_WIDTHS: u32 = 4096;

/// The face `GetTextFaceA` reports for a DC with no font of its own — the
/// shell's default UI face.
const DEFAULT_FACE_NAME: &str = "Segoe UI";

/// The advances of `[first, last]` in the DC's font, for the calls that take
/// `(hdc, first, last, buffer)`, with the buffer. `None` for a bad range.
fn char_widths(ctx: &mut HandlerContext<'_>, api_name: &str) -> Result<Option<(u64, Vec<i32>)>> {
    let engine = &mut *ctx.engine;
    let hdc = read_arg(engine, ArgReg::Rcx, api_name)?;
    let first = low_u32(read_arg(engine, ArgReg::Rdx, api_name)?, api_name)?;
    let last = low_u32(read_arg(engine, ArgReg::R8, api_name)?, api_name)?;
    let buffer_va = read_arg(engine, ArgReg::R9, api_name)?;
    if last < first || buffer_va == 0 {
        return Ok(None);
    }
    let last = last.min(first.saturating_add(MAX_CHAR_WIDTHS - 1));
    let codes: Vec<u32> = (first..=last).collect();
    Ok(Some((buffer_va, advances(ctx, hdc, &codes))))
}

fn advances(ctx: &mut HandlerContext<'_>, hdc: u64, codes: &[u32]) -> Vec<i32> {
    ctx.state.with_font_engine(|state, font_engine| {
        let font = resolve_dc_font(state, hdc, font_engine);
        let width = |code| match &font {
            Some((key, resolved)) => {
                font_engine.text_advance_codepoints(&resolved.scaled(), resolved, key, &[code])
            }
            None => CHAR_WIDTH_PX,
        };
        codes.iter().copied().map(width).collect()
    })
}

/// Handles `GDI32.dll!GetCharWidthI(hdc, first, count, glyphs, int *)` and
/// `GetCharABCWidthsI`, whose last argument takes an `ABC` each. A glyph has the
/// number of its character, as `GetGlyphIndicesW` hands them out.
pub fn handle_get_glyph_widths<const ABC: bool>(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let hdc = arg(ctx.engine, 0)?;
    let first = low_u32(arg(ctx.engine, 1)?, "GetCharWidthI first")?;
    let count = low_u32(arg(ctx.engine, 2)?, "GetCharWidthI count")?.min(MAX_CHAR_WIDTHS);
    let glyphs = arg(ctx.engine, 3)?;
    let out = arg(ctx.engine, 4)?;
    if out == 0 {
        return ctx.finish(0);
    }
    let codes = if glyphs == 0 {
        (first..first.saturating_add(count)).collect()
    } else {
        let mut bytes = vec![0; usize::try_from(count)? * 2];
        crate::guest_memory::read_bytes(ctx.engine, glyphs, &mut bytes)?;
        let glyphs = bytes.as_chunks().0.iter();
        glyphs
            .map(|glyph| u32::from(u16::from_le_bytes(*glyph)))
            .collect::<Vec<_>>()
    };
    let widths = advances(ctx, hdc, &codes).into_iter();
    let fields: Vec<i32> = if ABC {
        widths.flat_map(|width| [0, width, 0]).collect()
    } else {
        widths.collect()
    };
    let bytes: Vec<u8> = fields
        .iter()
        .flat_map(|field| field.to_le_bytes())
        .collect();
    crate::guest_memory::write_bytes(ctx.engine, out, &bytes)?;
    ctx.finish(1)
}

/// Handles `GDI32.dll!GetCharWidthW` and `GetCharWidth32W`: one advance per
/// character of `[first, last]`, or the documented failure `0` for an inverted
/// range.
pub fn handle_get_char_width_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let Some((buffer_va, widths)) = char_widths(ctx, "GetCharWidthW")? else {
        return ctx.finish(0);
    };
    let bytes: Vec<u8> = widths
        .iter()
        .flat_map(|width| width.to_le_bytes())
        .collect();
    crate::guest_memory::write_bytes(ctx.engine, buffer_va, &bytes)
        .context("failed to write the GetCharWidthW widths")?;
    ctx.finish(1)
}

/// Handles `GDI32.dll!GetCharABCWidthsW` and `GetCharABCWidthsFloatW`: an `ABC`
/// or `ABCFLOAT` per character, three 4-byte fields each.
///
/// shortcut: the whole advance is `B`; split it into bearings and black box
/// when a program lays glyphs out by those.
pub fn handle_get_char_abc_widths_w<const FLOAT: bool>(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let Some((buffer_va, widths)) = char_widths(ctx, "GetCharABCWidthsW")? else {
        return ctx.finish(0);
    };
    let field = |width: i32| {
        if FLOAT {
            // Advances are pixels, far below what an `f32` holds exactly.
            f32::from(i16::try_from(width).unwrap_or(i16::MAX)).to_le_bytes()
        } else {
            width.to_le_bytes()
        }
    };
    let bytes: Vec<u8> = widths
        .iter()
        .flat_map(|width| [field(0), field(*width), field(0)])
        .flatten()
        .collect();
    crate::guest_memory::write_bytes(ctx.engine, buffer_va, &bytes)
        .context("failed to write the GetCharABCWidthsW widths")?;
    ctx.finish(1)
}

/// Handles `GDI32.dll!GetTextExtentExPointA/W`: `(hdc, text, count, max
/// extent, int *fit, int *widths, SIZE *)`, how much of a text fits and where
/// each character ends.
pub fn handle_get_text_extent_ex_point<const WIDE: bool>(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    const API: &str = "GetTextExtentExPoint";
    let engine = &mut *ctx.engine;
    let hdc = arg(engine, 0)?;
    let text_va = arg(engine, 1)?;
    let count = low_u32(arg(engine, 2)?, API)?;
    let max_extent = crate::user32::low_i32(arg(engine, 3)?, API)?;
    let (fit_va, widths_va, size_va) = (arg(engine, 4)?, arg(engine, 5)?, arg(engine, 6)?);
    let chars = crate::gdi32::text::read_text_chars(engine, text_va, count, WIDE)?;
    let (ends, height) = ctx.state.with_font_engine(|state, font_engine| {
        let font = resolve_dc_font(state, hdc, font_engine);
        let mut end = 0_i32;
        let mut ends = Vec::with_capacity(chars.len());
        for code in &chars {
            end = end.saturating_add(match &font {
                Some((key, resolved)) => {
                    let scaled = resolved.scaled();
                    font_engine.text_advance_codepoints(&scaled, resolved, key, &[*code])
                }
                None => CHAR_WIDTH_PX,
            });
            ends.push(end);
        }
        let height = font.map_or(16, |(_, resolved)| resolved.line_height());
        (ends, height)
    });
    if fit_va != 0 {
        let fit = ends.iter().take_while(|end| **end <= max_extent).count();
        crate::guest_memory::write_i32(ctx.engine, fit_va, i32::try_from(fit)?)?;
    }
    if widths_va != 0 {
        let bytes: Vec<u8> = ends.iter().flat_map(|end| end.to_le_bytes()).collect();
        crate::guest_memory::write_bytes(ctx.engine, widths_va, &bytes)?;
    }
    if size_va != 0 {
        let width = ends.last().copied().unwrap_or(0);
        crate::guest_memory::write_i32(ctx.engine, size_va, width)?;
        crate::guest_memory::write_i32(ctx.engine, size_va.wrapping_add(4), height)?;
    }
    ctx.finish(1)
}

/// Handles `GDI32.dll!GetFontData` — [`GDI_ERROR`]: no TrueType table is
/// served, so the guest takes its own font-file fallback.
pub fn handle_get_font_data(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    crate::gdi32::finish_after_discarding(ctx, 5, GDI_ERROR)
}

/// Handles `GDI32.dll!GetOutlineTextMetricsW` — `0`: there are no outline
/// metrics to copy.
pub fn handle_get_outline_text_metrics_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    crate::gdi32::finish_after_discarding(ctx, 3, 0)
}

/// Handles `GDI32.dll!GetTextFaceA` — the DC's font face as an ANSI string,
/// NUL terminated, returning the characters copied (NUL included).
///
/// A NULL buffer asks for the length the copy would need, as MSDN documents.
pub fn handle_get_text_face_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let hdc = read_arg(engine, ArgReg::Rcx, "GetTextFaceA")?;
    let buffer_chars = read_arg(engine, ArgReg::Rdx, "GetTextFaceA")?;
    let name_va = read_arg(engine, ArgReg::R8, "GetTextFaceA")?;

    // Owned: the name borrows the DC records, and `ctx.finish` needs `ctx`.
    let face = dc_face_name(state, hdc).to_owned();
    if name_va == 0 {
        return ctx.finish(u64::try_from(face.len()).unwrap_or(0).saturating_add(1));
    }
    let capacity = usize::try_from(buffer_chars & 0xFFFF_FFFF).unwrap_or(0);
    if capacity == 0 {
        return ctx.finish(0);
    }
    // `face` is ASCII by construction (see `dc_face_name`), so a byte prefix is
    // a character prefix.
    let copied = face.len().min(capacity.saturating_sub(1));
    let mut bytes = Vec::with_capacity(copied.saturating_add(1));
    bytes.extend_from_slice(face.as_bytes().get(..copied).unwrap_or_default());
    bytes.push(0);
    crate::guest_memory::write_bytes(engine, name_va, &bytes)
        .context("failed to write the GetTextFaceA name")?;
    ctx.finish(u64::try_from(bytes.len()).unwrap_or(0))
}

/// Handles `GDI32.dll!GetTextFaceW` — [`handle_get_text_face_a`] in UTF-16:
/// the characters copied (NUL included), or the length needed for a NULL buffer.
pub fn handle_get_text_face_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let hdc = read_arg(engine, ArgReg::Rcx, "GetTextFaceW")?;
    let buffer_chars = read_arg(engine, ArgReg::Rdx, "GetTextFaceW")?;
    let name_va = read_arg(engine, ArgReg::R8, "GetTextFaceW")?;

    let face: Vec<u16> = dc_face_name(state, hdc).encode_utf16().collect();
    if name_va == 0 {
        return ctx.finish(u64::try_from(face.len()).unwrap_or(0).saturating_add(1));
    }
    let capacity = usize::try_from(buffer_chars & 0xFFFF_FFFF).unwrap_or(0);
    if capacity == 0 {
        return ctx.finish(0);
    }
    let copied = face.len().min(capacity.saturating_sub(1));
    let mut units = face.get(..copied).unwrap_or_default().to_vec();
    units.push(0);
    let bytes: Vec<u8> = units.iter().flat_map(|unit| unit.to_le_bytes()).collect();
    crate::guest_memory::write_bytes(engine, name_va, &bytes)
        .context("failed to write the GetTextFaceW name")?;
    ctx.finish(u64::try_from(units.len()).unwrap_or(0))
}

/// The ANSI face name of the DC's selected font, or [`DEFAULT_FACE_NAME`] when
/// the DC has none — or one whose name is not ASCII and so cannot be spelled in
/// an ANSI buffer.
fn dc_face_name(state: &WinApiState, hdc: u64) -> &str {
    state
        .try_gdi_state()
        .and_then(|gdi| {
            let dc = gdi.find_dc(Hdc::from(hdc))?;
            gdi.find_font(dc.selected_font?)
        })
        .map(|font| font.family.as_str())
        .filter(|family| !family.is_empty() && family.is_ascii())
        .unwrap_or(DEFAULT_FACE_NAME)
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use wie_cpu::{CpuEngine, IcedCpu};

    /// A guest scratch page inside the mapped test pages.
    const SCRATCH: u64 = 0x8000;
    const STACK_TOP: u64 = 0x100_FF00;
    /// A DC handle that names no record — the handlers in this module answer
    /// for it exactly as they do for a NULL one.
    const UNKNOWN_DC: u64 = 0x6810_0000;

    /// Dispatch `handler` with register arguments `args` and return its RAX.
    fn call(
        engine: &mut IcedCpu,
        state: &mut WinApiState,
        handler: fn(&mut HandlerContext<'_>) -> Result<WinApiHandlerResult>,
        args: &[u64],
    ) -> u64 {
        engine
            .write_rcx(args.first().copied().unwrap_or(0))
            .expect("rcx");
        engine
            .write_rdx(args.get(1).copied().unwrap_or(0))
            .expect("rdx");
        engine
            .write_r8(args.get(2).copied().unwrap_or(0))
            .expect("r8");
        engine
            .write_r9(args.get(3).copied().unwrap_or(0))
            .expect("r9");
        engine.write_rsp(STACK_TOP).expect("rsp");
        handler(&mut HandlerContext::new(engine, test_environment(), state))
            .expect("handler should succeed")
            .return_value
    }

    /// `GetCharWidthW` writes one `i32` advance per character of the range and
    /// stops there.
    #[test]
    fn get_char_width_w_fills_one_width_per_character() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        // Sentinel fill: a write past the requested range would show up below.
        engine
            .mem_write(SCRATCH, &[0xFF_u8; 128])
            .expect("seed scratch");
        let (first, last) = (u64::from(b'A'), u64::from(b'Z'));
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_get_char_width_w,
                &[UNKNOWN_DC, first, last, SCRATCH]
            ),
            1,
            "GetCharWidthW succeeds"
        );
        let count = usize::try_from(last - first + 1).expect("26 characters");
        let mut bytes = vec![0_u8; count.saturating_mul(4)];
        engine.mem_read(SCRATCH, &mut bytes).expect("read widths");
        for width in bytes.as_chunks::<4>().0 {
            assert_eq!(
                i32::from_le_bytes(*width),
                CHAR_WIDTH_PX,
                "one advance each"
            );
        }
        let mut past = [0_u8; 4];
        engine
            .mem_read(
                SCRATCH.saturating_add(u64::try_from(bytes.len()).expect("byte length")),
                &mut past,
            )
            .expect("read past the widths");
        assert_eq!(past, [0xFF; 4], "nothing written past the range");
    }

    #[test]
    fn abc_widths_are_three_fields_that_add_up_to_the_advance() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let args = [UNKNOWN_DC, u64::from(b'A'), u64::from(b'B'), SCRATCH];
        type Handler = fn(&mut HandlerContext<'_>) -> Result<WinApiHandlerResult>;
        for (handler, field) in [
            (
                handle_get_char_abc_widths_w::<false> as Handler,
                8_i32.to_le_bytes(),
            ),
            (handle_get_char_abc_widths_w::<true>, 8_f32.to_le_bytes()),
        ] {
            assert_eq!(call(&mut engine, &mut state, handler, &args), 1);
            let mut bytes = [0xFF_u8; 24];
            engine.mem_read(SCRATCH, &mut bytes).expect("read widths");
            let expected = [[0; 4], field, [0; 4], [0; 4], field, [0; 4]];
            assert_eq!(bytes.as_slice(), expected.as_flattened());
        }
    }

    /// An inverted character range reports failure instead of filling a buffer.
    #[test]
    fn get_char_width_w_rejects_an_inverted_range() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_get_char_width_w,
                &[UNKNOWN_DC, u64::from(b'Z'), u64::from(b'A'), SCRATCH]
            ),
            0,
            "an inverted range is a failure"
        );
    }

    /// `GetTextFaceA` names the default face for a DC with no font selected,
    /// and answers the required length for a NULL buffer.
    #[test]
    fn get_text_face_a_writes_the_default_face() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let written = call(
            &mut engine,
            &mut state,
            handle_get_text_face_a,
            &[UNKNOWN_DC, 32, SCRATCH],
        );
        let expected = u64::try_from(DEFAULT_FACE_NAME.len()).expect("length") + 1;
        assert_eq!(written, expected, "characters copied, NUL included");
        let mut name = vec![0_u8; usize::try_from(expected).expect("length")];
        engine.mem_read(SCRATCH, &mut name).expect("read the face");
        assert_eq!(
            name,
            DEFAULT_FACE_NAME
                .as_bytes()
                .iter()
                .copied()
                .chain([0])
                .collect::<Vec<u8>>(),
            "NUL-terminated face name"
        );
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_get_text_face_a,
                &[UNKNOWN_DC, 0, SCRATCH]
            ),
            0,
            "a zero-length buffer copies nothing"
        );
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_get_text_face_a,
                &[UNKNOWN_DC, 0, 0]
            ),
            expected,
            "a NULL buffer asks for the required length"
        );
    }
}
