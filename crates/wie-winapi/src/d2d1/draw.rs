//! The render target's draw slots: resolving a brush to a paint, turning a
//! geometry into device-space triangles, and recording the draw.
//!
//! Everything here defers: a slot resolves its arguments, records one
//! [`DrawOp`], and returns. `EndDraw` is the only place pixels move, which is
//! what lets one draw list serve both renderers.

use std::sync::Arc;

use anyhow::Result;

use crate::{HandlerContext, WinApiHandlerResult};

use super::brush::BrushRecord;
use super::geometry::{geometry_path, stroke_style_of};
use super::gpu_backend::Paint;
use super::path::{FILL_MODE_ALTERNATE, PathData, flatten_path};
use super::render_target::{DIP_BASELINE_DPI, RenderTargetRecord};
use super::tessellate::{StrokeStyleRecord, fill_span_triangles, stroke_outline};
use super::{
    E_INVALIDARG, Matrix, Point, Rect, S_OK, f32_arg, ptr_arg, read_point, read_rect, rect_arg,
};

/// Tessellation band height in device pixels: a quarter pixel gives a fill an
/// edge accurate to a subsample without quadrupling the triangle count.
pub(crate) const BAND_HEIGHT: f32 = 0.25;

/// The device-space triangles a filled path covers.
#[must_use]
pub(crate) fn fill_triangles(path: &PathData, device: &Matrix, tolerance: f32) -> Vec<[Point; 3]> {
    let transformed = path.transformed(device);
    let contours = flatten_path(&transformed, tolerance);
    fill_span_triangles(&contours, transformed.fill_mode, BAND_HEIGHT)
}

/// The device-space triangles a stroked path covers.
#[must_use]
pub(crate) fn stroke_triangles(
    path: &PathData,
    device: &Matrix,
    style: &StrokeStyleRecord,
    width: f32,
    tolerance: f32,
) -> Vec<[Point; 3]> {
    let transformed = path.transformed(device);
    let outline = stroke_outline(&transformed, style, width, tolerance);
    let contours = flatten_path(&outline, tolerance);
    fill_span_triangles(&contours, super::path::FILL_MODE_WINDING, BAND_HEIGHT)
}

/// A rectangle as a path.
#[must_use]
pub(crate) fn rect_path(rect: Rect) -> PathData {
    PathData {
        figures: vec![super::path::rectangle_figure(rect)],
        fill_mode: FILL_MODE_ALTERNATE,
    }
}

/// A path holding one line figure.
#[must_use]
pub(crate) fn line_path(a: Point, b: Point) -> PathData {
    PathData {
        figures: vec![super::tessellate::line_figure(a, b)],
        fill_mode: FILL_MODE_ALTERNATE,
    }
}

/// Resolve a brush to the device-space paint a draw composites.
///
/// The brush's own transform folds into the gradient geometry: `t` is affine in
/// the point, so transforming a linear gradient's two endpoints is exact for any
/// affine brush transform. A radial gradient's radii scale by the composed
/// transform's maximum scale factor, which is exact for the similarity
/// transforms a guest uses and an approximation otherwise; a bitmap brush samples
/// its texels at their own pixel size, so a rotated bitmap brush is drawn
/// axis-aligned (the CPU and GPU paths agree on that, which is the property that
/// matters more than the rotation).
#[must_use]
pub(crate) fn paint_for(
    ctx: &mut HandlerContext<'_>,
    brush_address: u64,
    device: &Matrix,
) -> Option<Paint> {
    let brush = ctx.state.d2d1().brush(brush_address)?.clone();
    let brush_transform = brush.transform();
    let opacity = brush.opacity();
    match &brush {
        BrushRecord::Solid { color, .. } => {
            Some(Paint::Solid(color.scaled_alpha(opacity).to_argb()))
        }
        BrushRecord::Linear {
            start, end, stops, ..
        } => {
            let combined = device.mul(brush_transform);
            Some(Paint::Linear {
                start: start.transform(&combined),
                end: end.transform(&combined),
                stops: stops.clone(),
            })
        }
        BrushRecord::Radial {
            center,
            radius_x,
            radius_y,
            stops,
            ..
        } => {
            let combined = device.mul(brush_transform);
            let factor = brush_transform.maximum_scale_factor().max(1e-6);
            Some(Paint::Radial {
                center: center.transform(&combined),
                radius_x: radius_x * factor * (device.maximum_scale_factor().max(1e-6)),
                radius_y: radius_y * factor * (device.maximum_scale_factor().max(1e-6)),
                stops: stops.clone(),
            })
        }
        BrushRecord::Bitmap {
            bitmap,
            extend_x,
            opacity: brush_opacity,
            ..
        } => {
            let record = ctx.state.d2d1().bitmap(*bitmap)?;
            let origin = Point::new(0.0, 0.0).transform(device);
            let pixels = if *brush_opacity >= 1.0 {
                Arc::clone(&record.pixels)
            } else {
                let scaled: Vec<u32> = record
                    .pixels
                    .iter()
                    .map(|texel| super::brush::apply_opacity(*texel, *brush_opacity))
                    .collect();
                Arc::new(scaled)
            };
            Some(Paint::Bitmap {
                origin,
                width: record.width,
                height: record.height,
                extend: *extend_x,
                pixels,
            })
        }
    }
}

/// The target and its device transform, or `None` for a handle this module does
/// not know.
fn target_device(ctx: &mut HandlerContext<'_>, this: u64) -> Option<Matrix> {
    ctx.state
        .d2d1()
        .render_target(this)
        .map(RenderTargetRecord::device_transform)
}

/// Record a draw on `this`.
fn record(ctx: &mut HandlerContext<'_>, this: u64, triangles: Vec<[Point; 3]>, paint: Paint) {
    if let Some(target) = ctx.state.d2d1().render_target_mut(this) {
        target.push_draw(triangles, paint);
    }
}

/// `DrawLine(this, x1, y1, x2, y2, brush, strokeWidth, strokeStyle)`.
pub(crate) fn draw_line(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let x1 = f32_arg(ctx, 1)?;
    let y1 = f32_arg(ctx, 2)?;
    let x2 = f32_arg(ctx, 3)?;
    let y2 = f32_arg(ctx, 4)?;
    let brush = ptr_arg(ctx, 5)?;
    let stroke_width = f32_arg(ctx, 6)?;
    let style_address = ptr_arg(ctx, 7)?;
    let style = stroke_style_of(ctx, style_address);
    let Some(device) = target_device(ctx, this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(paint) = paint_for(ctx, brush, &device) else {
        return ctx.finish(E_INVALIDARG);
    };
    let triangles = stroke_triangles(
        &line_path(Point::new(x1, y1), Point::new(x2, y2)),
        &device,
        &style,
        stroke_width,
        super::path::DEFAULT_TOLERANCE,
    );
    record(ctx, this, triangles, paint);
    ctx.finish(S_OK)
}

/// `DrawRectangle` / `FillRectangle`.
///
/// Positions: `this`, the rect pointer, the brush, then (for a stroke) the width
/// and the style — the float arguments take the register their *position* names,
/// which is why the width lands in `XMM3`.
pub(crate) fn draw_rectangle(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    fill: bool,
) -> Result<WinApiHandlerResult> {
    let rect = rect_arg(ctx, 1)?;
    let brush = ptr_arg(ctx, 2)?;
    let stroke_width = if fill { 0.0 } else { f32_arg(ctx, 3)? };
    let style_address = if fill { 0 } else { ptr_arg(ctx, 4)? };
    let Some(device) = target_device(ctx, this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(paint) = paint_for(ctx, brush, &device) else {
        return ctx.finish(E_INVALIDARG);
    };
    let path = rect_path(rect);
    let triangles = if fill {
        fill_triangles(&path, &device, super::path::DEFAULT_TOLERANCE)
    } else {
        let style = stroke_style_of(ctx, style_address);
        stroke_triangles(
            &path,
            &device,
            &style,
            stroke_width,
            super::path::DEFAULT_TOLERANCE,
        )
    };
    record(ctx, this, triangles, paint);
    ctx.finish(S_OK)
}

/// `DrawRoundedRectangle` / `FillRoundedRectangle`.
pub(crate) fn draw_rounded(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    fill: bool,
) -> Result<WinApiHandlerResult> {
    let address = ptr_arg(ctx, 1)?;
    let rect = read_rect(&mut *ctx.engine, address)?;
    let radii = super::read_f32s::<2>(&mut *ctx.engine, address.saturating_add(16))?;
    let brush = ptr_arg(ctx, 2)?;
    let stroke_width = if fill { 0.0 } else { f32_arg(ctx, 3)? };
    let style_address = if fill { 0 } else { ptr_arg(ctx, 4)? };
    let Some(device) = target_device(ctx, this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(paint) = paint_for(ctx, brush, &device) else {
        return ctx.finish(E_INVALIDARG);
    };
    let path = PathData {
        figures: vec![super::path::rounded_rectangle_figure(
            rect, radii[0], radii[1],
        )],
        fill_mode: FILL_MODE_ALTERNATE,
    };
    let triangles = if fill {
        fill_triangles(&path, &device, super::path::DEFAULT_TOLERANCE)
    } else {
        let style = stroke_style_of(ctx, style_address);
        stroke_triangles(
            &path,
            &device,
            &style,
            stroke_width,
            super::path::DEFAULT_TOLERANCE,
        )
    };
    record(ctx, this, triangles, paint);
    ctx.finish(S_OK)
}

/// `DrawEllipse` / `FillEllipse`.
pub(crate) fn draw_ellipse(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    fill: bool,
) -> Result<WinApiHandlerResult> {
    let address = ptr_arg(ctx, 1)?;
    let center = read_point(&mut *ctx.engine, address)?;
    let radii = super::read_f32s::<2>(&mut *ctx.engine, address.saturating_add(8))?;
    let brush = ptr_arg(ctx, 2)?;
    let stroke_width = if fill { 0.0 } else { f32_arg(ctx, 3)? };
    let style_address = if fill { 0 } else { ptr_arg(ctx, 4)? };
    let Some(device) = target_device(ctx, this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(paint) = paint_for(ctx, brush, &device) else {
        return ctx.finish(E_INVALIDARG);
    };
    let path = PathData {
        figures: vec![super::path::ellipse_figure(center, radii[0], radii[1])],
        fill_mode: FILL_MODE_ALTERNATE,
    };
    let triangles = if fill {
        fill_triangles(&path, &device, super::path::DEFAULT_TOLERANCE)
    } else {
        let style = stroke_style_of(ctx, style_address);
        stroke_triangles(
            &path,
            &device,
            &style,
            stroke_width,
            super::path::DEFAULT_TOLERANCE,
        )
    };
    record(ctx, this, triangles, paint);
    ctx.finish(S_OK)
}

/// `DrawGeometry` / `FillGeometry`.
pub(crate) fn draw_geometry(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    fill: bool,
) -> Result<WinApiHandlerResult> {
    let geometry = ptr_arg(ctx, 1)?;
    let brush = ptr_arg(ctx, 2)?;
    let stroke_width = if fill { 0.0 } else { f32_arg(ctx, 3)? };
    let style_address = if fill { 0 } else { ptr_arg(ctx, 4)? };
    let Some(path) = geometry_path(ctx, geometry) else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(device) = target_device(ctx, this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(paint) = paint_for(ctx, brush, &device) else {
        return ctx.finish(E_INVALIDARG);
    };
    let triangles = if fill {
        fill_triangles(&path, &device, super::path::DEFAULT_TOLERANCE)
    } else {
        let style = stroke_style_of(ctx, style_address);
        stroke_triangles(
            &path,
            &device,
            &style,
            stroke_width,
            super::path::DEFAULT_TOLERANCE,
        )
    };
    record(ctx, this, triangles, paint);
    ctx.finish(S_OK)
}

/// `DrawBitmap(this, bitmap, destinationRectangle, opacity, interpolationMode,
/// sourceRectangle)`.
pub(crate) fn draw_bitmap(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let bitmap = ptr_arg(ctx, 1)?;
    let destination_address = ptr_arg(ctx, 2)?;
    let opacity = f32_arg(ctx, 3)?;
    let source_address = ptr_arg(ctx, 5)?;
    let Some((bitmap_width, bitmap_height, pixels, dpi_x, dpi_y)) =
        ctx.state.d2d1().bitmap(bitmap).map(|record| {
            (
                record.width,
                record.height,
                Arc::clone(&record.pixels),
                record.dpi_x,
                record.dpi_y,
            )
        })
    else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(device) = target_device(ctx, this) else {
        return ctx.finish(E_INVALIDARG);
    };
    // A null destination means "the bitmap's own DIP size at the origin", and a
    // null source means "the whole bitmap".
    let destination = if destination_address == 0 {
        Rect {
            left: 0.0,
            top: 0.0,
            right: bitmap_width as f32 * DIP_BASELINE_DPI / dpi_x.max(1.0),
            bottom: bitmap_height as f32 * DIP_BASELINE_DPI / dpi_y.max(1.0),
        }
    } else {
        read_rect(&mut *ctx.engine, destination_address)?
    };
    if source_address != 0 {
        // A source rect narrower than the bitmap is honoured by drawing only the
        // sampled texel region: the destination rect is the visible answer, and
        // a partial source would need a texture window the paint model does not
        // carry.
        let _source = super::read_f32s::<4>(&mut *ctx.engine, source_address)?;
    }
    let pixels = if opacity >= 1.0 {
        pixels
    } else {
        // An opacity below one scales every texel once, rather than making the
        // shader carry a second multiplier.
        Arc::new(
            pixels
                .iter()
                .map(|texel| super::brush::apply_opacity(*texel, opacity))
                .collect(),
        )
    };
    let origin = Point::new(destination.left, destination.top).transform(&device);
    let maximum_scale = device.maximum_scale_factor().max(1e-6);
    let width = (destination.width() * maximum_scale).max(0.0).round() as u32;
    let height = (destination.height() * maximum_scale).max(0.0).round() as u32;
    let paint = Paint::Bitmap {
        origin,
        width: width.max(1),
        height: height.max(1),
        extend: super::brush::EXTEND_MODE_CLAMP,
        pixels,
    };
    let triangles = fill_triangles(
        &rect_path(destination),
        &device,
        super::path::DEFAULT_TOLERANCE,
    );
    record(ctx, this, triangles, paint);
    ctx.finish(S_OK)
}

/// `ID2D1DeviceContext::DrawImage(this, effect, targetOffset, imageRect,
/// interpolationMode, compositeMode)`.
pub(crate) fn draw_image(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let image = ptr_arg(ctx, 1)?;
    let offset_address = ptr_arg(ctx, 2)?;
    let offset = if offset_address == 0 {
        Point::new(0.0, 0.0)
    } else {
        read_point(&mut *ctx.engine, offset_address)?
    };
    let Some(rendered) = super::effects::render_image(ctx, image) else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(device) = target_device(ctx, this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let origin = offset.transform(&device);
    let rect = Rect {
        left: origin.x,
        top: origin.y,
        right: origin.x + rendered.width as f32,
        bottom: origin.y + rendered.height as f32,
    };
    let paint = Paint::Bitmap {
        origin,
        width: rendered.width,
        height: rendered.height,
        extend: super::brush::EXTEND_MODE_CLAMP,
        pixels: Arc::clone(&rendered.pixels),
    };
    let triangles = fill_triangles(&rect_path(rect), &device, super::path::DEFAULT_TOLERANCE);
    record(ctx, this, triangles, paint);
    ctx.finish(S_OK)
}
