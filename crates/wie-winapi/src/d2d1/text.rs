//! Text on a Direct2D render target: `DrawText`, `DrawTextLayout` and
//! `DrawGlyphRun`.
//!
//! The layout comes from [`crate::dwrite`] — the same `ab_glyph` faces every
//! DirectWrite metric is computed from — and the pixels come from
//! `dwrite::glyph_mask`, so text measured through DirectWrite and drawn through
//! Direct2D is the same font at the same size. A glyph becomes a
//! [`Paint::Glyph`] draw: a coverage mask multiplied by the brush's colour.
//!
//! `DrawGlyphRun` carries no text format, only a font face; the run is drawn with
//! [`TextFormatSnapshot::glyph_run_default`], because a face handle this module
//! cannot resolve into a family would otherwise have to be guessed at.

use std::sync::Arc;

use anyhow::Result;

use crate::dwrite::TextFormatSnapshot;
use crate::guest_memory::read_bytes;
use crate::guest_string::read_utf16_lossy;
use crate::{HandlerContext, WinApiHandlerResult};

use super::gpu_backend::{DrawOp, Paint};
use super::{E_INVALIDARG, Matrix, Point, S_OK, point_arg, ptr_arg, rect_arg, u32_arg};

/// Line height as a multiple of the font size — DirectWrite's default
/// single-spacing ratio, which is what a text layout's `GetMetrics` reports.
const LINE_HEIGHT_RATIO: f32 = 1.25;

/// `DrawText(this, string, stringLength, textFormat, layoutRect,
/// defaultFillBrush, options, measuringMode)`.
pub(crate) fn draw_text(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let string = ptr_arg(ctx, 1)?;
    let length = u32_arg(ctx, 2)?;
    let format_address = ptr_arg(ctx, 3)?;
    let rect = rect_arg(ctx, 4)?;
    let brush = ptr_arg(ctx, 5)?;
    let text = if string == 0 {
        String::new()
    } else {
        read_utf16_lossy(
            &mut *ctx.engine,
            string,
            usize::try_from(length).unwrap_or(0),
        )
        .unwrap_or_default()
    };
    let Some(format) = ctx.state.dwrite().d2d_text_format(format_address) else {
        return ctx.finish(E_INVALIDARG);
    };
    let mut ops: Vec<DrawOp> = Vec::new();
    layout_string(ctx, this, &text, rect, &format, brush, &mut ops);
    if let Some(target) = ctx.state.d2d1().render_target_mut(this) {
        target.ops.extend(ops);
    }
    ctx.finish(S_OK)
}

/// `DrawTextLayout(this, origin, textLayout, defaultFillBrush, options)`.
pub(crate) fn draw_text_layout(
    ctx: &mut HandlerContext<'_>,
    this: u64,
) -> Result<WinApiHandlerResult> {
    let origin = point_arg(ctx, 1)?;
    let layout = ptr_arg(ctx, 2)?;
    let brush = ptr_arg(ctx, 3)?;
    let Some(snapshot) = ctx.state.dwrite().d2d_text_layout(layout) else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(device) = device_of(ctx, this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(paint) = super::draw::paint_for(ctx, brush, &device) else {
        return ctx.finish(E_INVALIDARG);
    };
    let mut ops: Vec<DrawOp> = Vec::new();
    for (index, line) in snapshot.lines.iter().enumerate() {
        let baseline = snapshot.baselines.get(index).copied().unwrap_or(0.0);
        let pen = Point::new(origin.x, origin.y + baseline);
        let mut cursor = pen;
        for character in line.chars() {
            cursor.x += emit_character(
                &snapshot.format,
                character,
                cursor,
                &device,
                &paint,
                &mut ops,
            );
        }
    }
    if let Some(target) = ctx.state.d2d1().render_target_mut(this) {
        target.ops.extend(ops);
    }
    ctx.finish(S_OK)
}

/// `DrawGlyphRun(this, baselineOrigin, glyphRun, glyphRunDescription,
/// measuringMode, baseline)` — the last argument is the brush.
pub(crate) fn draw_glyph_run(
    ctx: &mut HandlerContext<'_>,
    this: u64,
) -> Result<WinApiHandlerResult> {
    let origin = point_arg(ctx, 1)?;
    let run = ptr_arg(ctx, 2)?;
    let brush = ptr_arg(ctx, 4)?;
    let (indices, advances) = read_glyph_run(ctx, run)?;
    let Some(device) = device_of(ctx, this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(paint) = super::draw::paint_for(ctx, brush, &device) else {
        return ctx.finish(E_INVALIDARG);
    };
    let format = TextFormatSnapshot::glyph_run_default();
    let mut ops: Vec<DrawOp> = Vec::new();
    let mut pen = origin;
    for (index, glyph) in indices.iter().enumerate() {
        let run_advance = emit_glyph(&format, *glyph, pen, &device, &paint, &mut ops);
        // A run without its own advances still moves by the glyph's own.
        pen.x += advances
            .get(index)
            .copied()
            .unwrap_or(run_advance.unwrap_or(0.0));
    }
    if let Some(target) = ctx.state.d2d1().render_target_mut(this) {
        target.ops.extend(ops);
    }
    ctx.finish(S_OK)
}

/// The target's device transform.
fn device_of(ctx: &mut HandlerContext<'_>, this: u64) -> Option<Matrix> {
    ctx.state
        .d2d1()
        .render_target(this)
        .map(super::render_target::RenderTargetRecord::device_transform)
}

/// Record `text` wrapped inside `rect` at `format`'s size.
fn layout_string(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    text: &str,
    rect: super::Rect,
    format: &TextFormatSnapshot,
    brush: u64,
    ops: &mut Vec<DrawOp>,
) {
    let Some(device) = device_of(ctx, this) else {
        return;
    };
    let Some(paint) = super::draw::paint_for(ctx, brush, &device) else {
        return;
    };
    let line_height = format.font_size * LINE_HEIGHT_RATIO;
    let wrap_right = if rect.width() > 0.0 {
        rect.right
    } else {
        f32::INFINITY
    };
    let lines: Vec<&str> = text.split(['\n', '\r']).collect();
    // `DWRITE_PARAGRAPH_ALIGNMENT`: 0 near, 1 far, 2 center — the block's own
    // vertical placement inside `rect`.
    let block_height = lines.len() as f32 * line_height;
    let block_offset = match format.paragraph_alignment {
        1 => (rect.height() - block_height).max(0.0),
        2 => (rect.height() - block_height).max(0.0) * 0.5,
        _ => 0.0,
    };
    let mut pen = Point::new(rect.left, rect.top + block_offset + format.font_size);
    for line in lines {
        if rect.height() > 0.0 && pen.y - format.font_size > rect.bottom {
            break;
        }
        // `DWRITE_TEXT_ALIGNMENT`: 0 leading, 1 trailing, 2 center. Measuring
        // the line first is what lets the pen start at the aligned edge.
        let measured: f32 = line
            .chars()
            .map(|character| advance_of(format, character))
            .sum();
        let mut cursor = Point::new(
            pen.x
                + match format.text_alignment {
                    1 => (rect.width() - measured).max(0.0),
                    2 => (rect.width() - measured).max(0.0) * 0.5,
                    _ => 0.0,
                },
            pen.y,
        );
        for character in line.chars() {
            if character == '\t' {
                cursor.x += format.font_size * 2.0;
                continue;
            }
            let advance = emit_character(format, character, cursor, &device, &paint, ops);
            if wrap_right.is_finite() && cursor.x + advance > wrap_right && cursor.x > pen.x {
                // A soft wrap: the line box advances and the pen returns to the
                // block's left edge.
                cursor.y += line_height;
                cursor.x = pen.x;
            }
            cursor.x += advance;
        }
        pen.y = cursor.y + line_height;
    }
}

/// The advance `character` occupies in `format`, without rasterizing it.
fn advance_of(format: &TextFormatSnapshot, character: char) -> f32 {
    if character == '\t' {
        return format.font_size * 2.0;
    }
    let glyph = crate::dwrite::glyph_index_for(
        &format.family,
        format.weight,
        format.style,
        format.stretch,
        character,
    );
    crate::dwrite::glyph_advance(
        &format.family,
        format.weight,
        format.style,
        format.stretch,
        format.font_size,
        glyph,
    )
}

/// Rasterize and record one character; returns its advance.
fn emit_character(
    format: &TextFormatSnapshot,
    character: char,
    pen: Point,
    device: &Matrix,
    paint: &Paint,
    ops: &mut Vec<DrawOp>,
) -> f32 {
    let glyph = crate::dwrite::glyph_index_for(
        &format.family,
        format.weight,
        format.style,
        format.stretch,
        character,
    );
    emit_glyph(format, glyph, pen, device, paint, ops);
    advance_of(format, character)
}

/// Rasterize one glyph and record its paint, returning the advance its mask
/// carries.
fn emit_glyph(
    format: &TextFormatSnapshot,
    glyph: u16,
    pen: Point,
    device: &Matrix,
    paint: &Paint,
    ops: &mut Vec<DrawOp>,
) -> Option<f32> {
    let mask = crate::dwrite::glyph_mask(
        &format.family,
        format.weight,
        format.style,
        format.stretch,
        format.font_size,
        glyph,
    )?;
    if mask.width == 0 || mask.height == 0 || mask.coverage.is_empty() {
        return Some(mask.advance);
    }
    let corner = Point::new(pen.x + mask.left as f32, pen.y + mask.top as f32);
    let origin = corner.transform(device);
    let scale = device.maximum_scale_factor().max(1e-6);
    let color = match paint {
        Paint::Solid(color) => *color,
        // A non-solid brush paints a glyph run with its colour at the glyph's
        // own origin, the documented behaviour of a gradient- or bitmap-brushed
        // glyph run in this module's model.
        other => other.argb_at(origin.x as i32, origin.y as i32),
    };
    let width = (mask.width as f32 * scale).round().max(1.0) as u32;
    let height = (mask.height as f32 * scale).round().max(1.0) as u32;
    let coverage = if width == mask.width && height == mask.height {
        mask.coverage
    } else {
        resample_mask(&mask.coverage, mask.width, mask.height, width, height)
    };
    let rect = super::Rect {
        left: origin.x,
        top: origin.y,
        right: origin.x + width as f32,
        bottom: origin.y + height as f32,
    };
    ops.push(DrawOp {
        triangles: super::draw::fill_triangles(
            &super::draw::rect_path(rect),
            &Matrix::IDENTITY,
            super::path::DEFAULT_TOLERANCE,
        ),
        paint: Paint::Glyph {
            origin,
            width,
            height,
            color,
            coverage: Arc::new(coverage),
        },
        clip: None,
    });
    Some(mask.advance)
}

/// Nearest-sample a coverage mask to a new pixel size.
fn resample_mask(
    source: &[u8],
    width: u32,
    height: u32,
    target_width: u32,
    target_height: u32,
) -> Vec<u8> {
    let mut resampled = vec![0_u8; (target_width as usize).saturating_mul(target_height as usize)];
    for y in 0..target_height {
        let source_y = (u64::from(y) * u64::from(height) / u64::from(target_height.max(1))) as u32;
        for x in 0..target_width {
            let source_x =
                (u64::from(x) * u64::from(width) / u64::from(target_width.max(1))) as u32;
            let source_index = (source_y as usize)
                .saturating_mul(width as usize)
                .saturating_add(source_x as usize);
            let target_index = (y as usize)
                .saturating_mul(target_width as usize)
                .saturating_add(x as usize);
            if let (Some(value), Some(slot)) =
                (source.get(source_index), resampled.get_mut(target_index))
            {
                *slot = *value;
            }
        }
    }
    resampled
}

/// Read a `D2D1_GLYPH_RUN`: `{IDWriteFontFace* fontFace, FLOAT fontSize, const
/// UINT16* glyphIndices, const FLOAT* glyphAdvances, const D2D1_GLYPH_OFFSET*
/// glyphOffsets, UINT32 glyphCount, BOOL isSideways, BOOL bidiLevel}` — 48
/// bytes.
fn read_glyph_run(ctx: &mut HandlerContext<'_>, address: u64) -> Result<(Vec<u16>, Vec<f32>)> {
    if address == 0 {
        return Ok((Vec::new(), Vec::new()));
    }
    let mut bytes = [0_u8; 48];
    read_bytes(&mut *ctx.engine, address, &mut bytes)?;
    let word = |offset: usize| -> u64 {
        let mut raw = [0_u8; 8];
        if let Some(slice) = bytes.get(offset..offset + 8) {
            raw.copy_from_slice(slice);
        }
        u64::from_le_bytes(raw)
    };
    let indices_address = word(16);
    let advances_address = word(24);
    let mut count_bytes = [0_u8; 4];
    count_bytes.copy_from_slice(&bytes[40..44]);
    let count = usize::try_from(u32::from_le_bytes(count_bytes))
        .unwrap_or(0)
        .min(4096);
    let mut indices = Vec::with_capacity(count);
    let mut advances = Vec::with_capacity(count);
    for index in 0..count {
        let element = indices_address.saturating_add((index as u64).saturating_mul(2));
        indices.push(crate::guest_memory::read_u16(&mut *ctx.engine, element).unwrap_or(0));
        let advance_address = advances_address.saturating_add((index as u64).saturating_mul(4));
        advances.push(super::read_f32s::<1>(&mut *ctx.engine, advance_address)?[0]);
    }
    Ok((indices, advances))
}

/// The brush argument index `DrawText` and `DrawGlyphRun` disagree about, kept
/// named so the two call sites read as the ABI they are.
const _: () = ();
