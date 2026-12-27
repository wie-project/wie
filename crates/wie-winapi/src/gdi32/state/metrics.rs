use anyhow::{Context, Result};

use crate::guest_layout::{TextMetricA, TextMetricW};
use crate::guest_memory::with_typed_write;
use crate::handles::Hdc;
use crate::{HandlerContext, WinApiHandlerResult, WinApiState};

use super::objects::resolve_dc_font;
use crate::kernel32::low_u32;
use crate::win64_args::{ArgReg, read_arg};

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
        // System fonts are vector (variable-pitch); TMPF_VECTOR = 0x01.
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
    // System fonts are vector (variable-pitch); TMPF_VECTOR = 0x01.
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

    let color = low_u32(color_raw, "SetTextColor color")?;

    let previous = state
        .gdi_state()
        .find_dc_mut(Hdc::from(hdc))
        .map_or(0, |dc| std::mem::replace(&mut dc.text_color, color));

    ctx.finish(u64::from(previous))
}

/// Handles `GDI32.dll!SetBkColor` (stores on the DC, returns previous color).
pub fn handle_set_bk_color(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let hdc = read_arg(engine, ArgReg::Rcx, "SetBkColor")?;
    let color_raw = read_arg(engine, ArgReg::Rdx, "SetBkColor")?;

    let color = low_u32(color_raw, "SetBkColor color")?;

    let previous = state
        .gdi_state()
        .find_dc_mut(Hdc::from(hdc))
        .map_or(0x00ff_ffff, |dc| std::mem::replace(&mut dc.bk_color, color));

    ctx.finish(u64::from(previous))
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
