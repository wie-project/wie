//! Text on a Direct2D render target: `DrawText`, `DrawTextLayout` and
//! `DrawGlyphRun`.
//!
//! The layout comes from [`crate::dwrite`] — the same `ab_glyph` faces every
//! DirectWrite metric is computed from — and the pixels come from
//! `dwrite::glyph_mask`, so text measured through DirectWrite and drawn through
//! Direct2D is the same font at the same size. A glyph becomes a
//! [`Paint::Glyph`] draw: a coverage mask multiplied by the brush's colour.
//!
//! `DrawGlyphRun` carries no text format, only a font face, which may be of a
//! font file that the guest brought along.

use std::sync::Arc;

use anyhow::Result;

use crate::dwrite::{GlyphMask, TextFormatSnapshot};
use crate::guest_memory::{read_u16, read_u32, read_u64};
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

/// `DrawGlyphRun(this, baselineOrigin, glyphRun, foregroundBrush,
/// measuringMode)`; `ID2D1DeviceContext`'s own one has the run's description
/// before the brush.
///
/// shortcut: a sideways run is drawn upright.
pub(crate) fn draw_glyph_run(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    brush_index: usize,
) -> Result<WinApiHandlerResult> {
    let origin = point_arg(ctx, 1)?;
    let run = ptr_arg(ctx, 2)?;
    let brush = ptr_arg(ctx, brush_index)?;
    let run = read_glyph_run(ctx, run)?;
    let Some(device) = device_of(ctx, this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(paint) = super::draw::paint_for(ctx, brush, &device) else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(font) = ctx.state.dwrite().d2d_face_font(run.face) else {
        return ctx.finish(E_INVALIDARG);
    };
    let mut ops: Vec<DrawOp> = Vec::new();
    let mut pen = origin;
    for glyph in run.glyphs {
        let mask = crate::dwrite::font_glyph_mask(&font, run.em_size, glyph.id);
        // A run without its own advances still moves by the glyph's own.
        let advance = glyph
            .advance
            .or(mask.as_ref().map(|mask| mask.advance))
            .unwrap_or(0.0);
        // The even levels run to the right, the odd ones to the left of the
        // origin.
        if run.leftward {
            pen.x -= advance;
        }
        if let Some(mask) = mask {
            let along = if run.leftward {
                -glyph.offset.x
            } else {
                glyph.offset.x
            };
            // `ascenderOffset` is positive above the baseline.
            let at = Point::new(pen.x + along, pen.y - glyph.offset.y);
            emit_mask(mask, at, &device, &paint, &mut ops);
        }
        if !run.leftward {
            pen.x += advance;
        }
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
    let mask = crate::dwrite::glyph_mask(
        &format.family,
        format.weight,
        format.style,
        format.stretch,
        format.font_size,
        glyph,
    );
    if let Some(mask) = mask {
        emit_mask(mask, pen, device, paint, ops);
    }
    advance_of(format, character)
}

/// Record the paint of one rasterized glyph.
fn emit_mask(mask: GlyphMask, pen: Point, device: &Matrix, paint: &Paint, ops: &mut Vec<DrawOp>) {
    if mask.width == 0 || mask.height == 0 || mask.coverage.is_empty() {
        return;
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

struct GlyphRun {
    face: u64,
    em_size: f32,
    glyphs: Vec<RunGlyph>,
    /// An odd `bidiLevel`.
    leftward: bool,
}

struct RunGlyph {
    id: u16,
    advance: Option<f32>,
    /// `advanceOffset` and `ascenderOffset`.
    offset: Point,
}

/// Read the `DWRITE_GLYPH_RUN` (`dwrite.h`) at `address`: `fontFace`,
/// `fontEmSize` at 8, `glyphCount` at 12, `glyphIndices` at 16,
/// `glyphAdvances` at 24, `glyphOffsets` at 32 (both may be NULL),
/// `isSideways` at 40 and `bidiLevel` at 44.
fn read_glyph_run(ctx: &mut HandlerContext<'_>, address: u64) -> Result<GlyphRun> {
    let engine = &mut *ctx.engine;
    let field = |offset: u64| address.wrapping_add(offset);
    let indices = read_u64(engine, field(16))?;
    let advances = read_u64(engine, field(24))?;
    let offsets = read_u64(engine, field(32))?;
    let count = u64::from(read_u32(engine, field(12))?).min(4096);
    let mut glyphs = Vec::new();
    for index in 0..count {
        let advance = match advances {
            0 => None,
            at => Some(super::read_f32s::<1>(engine, at.wrapping_add(index * 4))?[0]),
        };
        let [x, y] = match offsets {
            0 => [0.0; 2],
            at => super::read_f32s::<2>(engine, at.wrapping_add(index * 8))?,
        };
        glyphs.push(RunGlyph {
            id: read_u16(engine, indices.wrapping_add(index * 2))?,
            advance,
            offset: Point::new(x, y),
        });
    }
    Ok(GlyphRun {
        face: read_u64(engine, address)?,
        em_size: super::read_f32s::<1>(engine, field(8))?[0],
        glyphs,
        leftward: read_u32(engine, field(44))? & 1 != 0,
    })
}
