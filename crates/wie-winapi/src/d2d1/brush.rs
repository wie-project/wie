//! Brushes, gradient stop collections and bitmaps.
//!
//! A brush is a *paint program*: given a point in brush space it answers the
//! premultiplied `0xAARRGGBB` word to composite there. Both renderers take that
//! answer — the CPU rasterizer per pixel, the GPU path as a per-draw binding
//! (a stop table it bakes into a 1D texture, or the bitmap itself as a
//! fragment texture) — so a brush cannot render differently on the two paths.

use std::sync::Arc;

use anyhow::{Context as _, Result};

use crate::guest_memory::{read_bytes, write_u32};
use crate::{HandlerContext, WinApiHandlerResult};

use super::{
    D2DObject, E_INVALIDARG, E_NOTIMPL, E_POINTER, IFACE_BITMAP, IFACE_BITMAP_BRUSH, IFACE_BITMAP1,
    IFACE_GRADIENT_STOP_COLLECTION, IFACE_LINEAR_GRADIENT_BRUSH, IFACE_RADIAL_GRADIENT_BRUSH,
    IFACE_SOLID_COLOR_BRUSH, Matrix, Point, S_OK, alloc_object, color_arg, f32_arg, matrix_arg,
    point_arg, ptr_arg, read_point, u32_arg, write_f32s, write_matrix, write_point,
};

/// `DXGI_FORMAT_B8G8R8A8_UNORM` — the pixel format of a Direct2D target and of
/// every bitmap this module creates.
pub(crate) const DXGI_FORMAT_B8G8R8A8_UNORM: u32 = 87;

/// `D2D1_ALPHA_MODE_PREMULTIPLIED`.
pub(crate) const ALPHA_MODE_PREMULTIPLIED: u32 = 1;

/// `D2D1_ALPHA_MODE_IGNORE`.
pub(crate) const ALPHA_MODE_IGNORE: u32 = 3;

/// `D2D1_EXTEND_MODE_CLAMP` / `_WRAP` / `_MIRROR`.
pub(crate) const EXTEND_MODE_CLAMP: u32 = 0;
/// `D2D1_EXTEND_MODE_WRAP`.
pub(crate) const EXTEND_MODE_WRAP: u32 = 1;
/// `D2D1_EXTEND_MODE_MIRROR`.
pub(crate) const EXTEND_MODE_MIRROR: u32 = 2;

/// `D2D1_COLOR_INTERPOLATION_MODE_STRAIGHT` / `_PREMULTIPLIED`.
const COLOR_INTERPOLATION_STRAIGHT: u32 = 0;

/// The largest bitmap a single `CreateBitmap` may carry, in pixels — 64 MiB of
/// `B8G8R8A8`. A guest asking for more is refused rather than allowed to
/// allocate unbounded host memory.
pub(crate) const MAX_BITMAP_PIXELS: usize = 16 * 1024 * 1024;

/// One gradient stop.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct GradientStop {
    pub(crate) position: f32,
    pub(crate) color: super::Color,
}

/// `ID2D1GradientStopCollection`.
#[derive(Debug, Clone)]
pub(crate) struct StopCollectionRecord {
    pub(crate) factory: u64,
    pub(crate) stops: Vec<GradientStop>,
    pub(crate) color_interpolation: u32,
    pub(crate) extend_mode: u32,
}

impl StopCollectionRecord {
    /// The stops in position order, so a sampler walks them once.
    #[must_use]
    pub(crate) fn sorted(&self) -> Vec<GradientStop> {
        let mut stops = self.stops.clone();
        stops.sort_by(|a, b| {
            a.position
                .partial_cmp(&b.position)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        stops
    }
}

/// `ID2D1Bitmap` / `ID2D1Bitmap1`: the texels plus the DPI they are measured
/// against.
#[derive(Debug, Clone)]
pub(crate) struct BitmapRecord {
    pub(crate) iface: u16,
    pub(crate) factory: u64,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) dpi_x: f32,
    pub(crate) dpi_y: f32,
    /// Premultiplied `0xAARRGGBB` texels, row-major, `width * height` of them.
    ///
    /// Shared rather than copied: a bitmap brush samples the same texels every
    /// frame, and the DAG hands the same image to several effect inputs.
    pub(crate) pixels: Arc<Vec<u32>>,
}

impl BitmapRecord {
    /// The interface id this bitmap answers for.
    #[must_use]
    pub(crate) fn iface(&self) -> u16 {
        self.iface
    }

    /// A texel with the brush's extend mode applied.
    #[must_use]
    pub(crate) fn texel(&self, x: i64, y: i64, extend: u32) -> u32 {
        if self.width == 0 || self.height == 0 {
            return 0;
        }
        let width = i64::from(self.width);
        let height = i64::from(self.height);
        let wrap = |value: i64, limit: i64| -> i64 {
            match extend {
                EXTEND_MODE_WRAP => value.rem_euclid(limit.max(1)),
                EXTEND_MODE_MIRROR => {
                    let period = (limit.max(1)) * 2;
                    let position = value.rem_euclid(period);
                    if position >= limit {
                        period - 1 - position
                    } else {
                        position
                    }
                }
                _ => value.clamp(0, limit - 1),
            }
        };
        let tx = wrap(x, width);
        let ty = wrap(y, height);
        let index = usize::try_from(ty.saturating_mul(width).saturating_add(tx)).unwrap_or(0);
        self.pixels.get(index).copied().unwrap_or(0)
    }
}

/// A brush, as the record the render target paints with.
#[derive(Debug, Clone)]
pub(crate) enum BrushRecord {
    /// `ID2D1SolidColorBrush`.
    Solid {
        factory: u64,
        color: super::Color,
        opacity: f32,
        transform: Matrix,
    },
    /// `ID2D1LinearGradientBrush`.
    Linear {
        factory: u64,
        collection: u64,
        stops: Vec<GradientStop>,
        start: Point,
        end: Point,
        opacity: f32,
        transform: Matrix,
    },
    /// `ID2D1RadialGradientBrush`.
    Radial {
        factory: u64,
        collection: u64,
        stops: Vec<GradientStop>,
        center: Point,
        origin_offset: Point,
        radius_x: f32,
        radius_y: f32,
        opacity: f32,
        transform: Matrix,
    },
    /// `ID2D1BitmapBrush`.
    Bitmap {
        factory: u64,
        bitmap: u64,
        extend_x: u32,
        extend_y: u32,
        interpolation: u32,
        opacity: f32,
        transform: Matrix,
    },
}

impl BrushRecord {
    /// The interface id this brush answers for.
    #[must_use]
    pub(crate) fn iface(&self) -> u16 {
        match self {
            Self::Solid { .. } => IFACE_SOLID_COLOR_BRUSH,
            Self::Linear { .. } => IFACE_LINEAR_GRADIENT_BRUSH,
            Self::Radial { .. } => IFACE_RADIAL_GRADIENT_BRUSH,
            Self::Bitmap { .. } => IFACE_BITMAP_BRUSH,
        }
    }

    /// The factory that created this brush.
    #[must_use]
    pub(crate) fn factory(&self) -> u64 {
        match self {
            Self::Solid { factory, .. }
            | Self::Linear { factory, .. }
            | Self::Radial { factory, .. }
            | Self::Bitmap { factory, .. } => *factory,
        }
    }

    /// The brush's opacity multiplier.
    #[must_use]
    pub(crate) fn opacity(&self) -> f32 {
        match self {
            Self::Solid { opacity, .. }
            | Self::Linear { opacity, .. }
            | Self::Radial { opacity, .. }
            | Self::Bitmap { opacity, .. } => *opacity,
        }
    }

    /// The brush's own transform, applied to the point before sampling.
    #[must_use]
    pub(crate) fn transform(&self) -> Matrix {
        match self {
            Self::Solid { transform, .. }
            | Self::Linear { transform, .. }
            | Self::Radial { transform, .. }
            | Self::Bitmap { transform, .. } => *transform,
        }
    }

    /// The gradient stop collection object this brush came from, if any.
    #[must_use]
    pub(crate) fn collection(&self) -> u64 {
        match self {
            Self::Linear { collection, .. } | Self::Radial { collection, .. } => *collection,
            _ => 0,
        }
    }
}

/// Sample a stop table at `t` in `0.0..=1.0`.
///
/// A table with one stop is a flat colour; a table whose stops all sit to one
/// side of `t` extends the nearest stop, which is what Direct2D does before the
/// first and after the last stop.
#[must_use]
pub(crate) fn sample_stops(stops: &[GradientStop], t: f32, opacity: f32) -> u32 {
    let Some(first) = stops.first() else {
        return 0;
    };
    let t = if t.is_finite() {
        t.clamp(0.0, 1.0)
    } else {
        0.0
    };
    if t <= first.position {
        return first.color.scaled_alpha(opacity).to_argb();
    }
    let Some(last) = stops.last() else {
        return 0;
    };
    if t >= last.position {
        return last.color.scaled_alpha(opacity).to_argb();
    }
    for pair in stops.windows(2) {
        let [a, b] = pair else { continue };
        if t >= a.position && t <= b.position {
            let span = b.position - a.position;
            let local = if span.abs() <= f32::EPSILON {
                0.0
            } else {
                (t - a.position) / span
            };
            return a.color.lerp(b.color, local).scaled_alpha(opacity).to_argb();
        }
    }
    last.color.scaled_alpha(opacity).to_argb()
}

/// A texel with an opacity multiplier applied to every premultiplied channel.
#[must_use]
pub(crate) fn apply_opacity(texel: u32, opacity: f32) -> u32 {
    if opacity >= 1.0 {
        return texel;
    }
    let scale = opacity.clamp(0.0, 1.0);
    let channel = |shift: u32| -> u32 {
        let value = (texel >> shift) & 0xFF;
        ((value as f32) * scale).round() as u32 & 0xFF
    };
    (channel(24) << 24) | (channel(16) << 16) | (channel(8) << 8) | channel(0)
}

// ── dispatch ───────────────────────────────────────────────────────────────

/// Dispatch a brush, stop-collection or bitmap slot.
pub(crate) fn dispatch(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    this: u64,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    match iface {
        IFACE_GRADIENT_STOP_COLLECTION => dispatch_collection(ctx, this, slot),
        IFACE_BITMAP | IFACE_BITMAP1 => dispatch_bitmap(ctx, iface, this, slot),
        _ => dispatch_brush(ctx, iface, this, slot),
    }
}

/// The `ID2D1GradientStopCollection` slots.
fn dispatch_collection(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let Some(D2DObject::StopCollection(record)) = ctx.state.d2d1().get(this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let record = record.clone();
    match slot {
        // 3: GetFactory(this, factory)
        3 => {
            let out = ptr_arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            crate::guest_memory::write_u64(&mut *ctx.engine, out, record.factory)?;
            ctx.finish(S_OK)
        }
        // 4: GetGradientStopCount(this, count)
        4 => {
            let out = ptr_arg(ctx, 1)?;
            write_u32(
                &mut *ctx.engine,
                out,
                u32::try_from(record.stops.len()).unwrap_or(u32::MAX),
            )?;
            ctx.finish(S_OK)
        }
        // 5: GetGradientStops(this, gradientStops, gradientStopsCount)
        5 => {
            let out = ptr_arg(ctx, 1)?;
            let count = usize::try_from(u32_arg(ctx, 2)?).unwrap_or(0);
            let mut bytes = Vec::with_capacity(count * 20);
            for stop in record.stops.iter().take(count) {
                bytes.extend_from_slice(&stop.position.to_le_bytes());
                bytes.extend_from_slice(&stop.color.r.to_le_bytes());
                bytes.extend_from_slice(&stop.color.g.to_le_bytes());
                bytes.extend_from_slice(&stop.color.b.to_le_bytes());
                bytes.extend_from_slice(&stop.color.a.to_le_bytes());
            }
            crate::guest_memory::write_bytes(&mut *ctx.engine, out, &bytes)?;
            ctx.finish(S_OK)
        }
        // 6: GetColorInterpolationMode(this, mode)
        6 => {
            let out = ptr_arg(ctx, 1)?;
            write_u32(&mut *ctx.engine, out, record.color_interpolation)?;
            ctx.finish(S_OK)
        }
        // 7: GetExtendMode(this, mode)
        7 => {
            let out = ptr_arg(ctx, 1)?;
            write_u32(&mut *ctx.engine, out, record.extend_mode)?;
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// The `ID2D1Brush` half plus each brush's own slots.
fn dispatch_brush(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    this: u64,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if slot == 3 {
        let factory = ctx.state.d2d1().brush(this).map_or(0, BrushRecord::factory);
        let out = ptr_arg(ctx, 1)?;
        if out == 0 {
            return ctx.finish(E_POINTER);
        }
        crate::guest_memory::write_u64(&mut *ctx.engine, out, factory)?;
        return ctx.finish(S_OK);
    }
    match slot {
        // 4: SetOpacity(this, opacity)
        4 => {
            let opacity = f32_arg(ctx, 1)?.clamp(0.0, 1.0);
            if let Some(brush) = ctx.state.d2d1().brush_mut(this) {
                match brush {
                    BrushRecord::Solid { opacity: slot, .. }
                    | BrushRecord::Linear { opacity: slot, .. }
                    | BrushRecord::Radial { opacity: slot, .. }
                    | BrushRecord::Bitmap { opacity: slot, .. } => *slot = opacity,
                }
            }
            ctx.finish(S_OK)
        }
        // 5: GetOpacity(this, opacity)
        5 => {
            let extra = ctx
                .state
                .d2d1()
                .brush(this)
                .map_or(1.0, BrushRecord::opacity);
            let out = ptr_arg(ctx, 1)?;
            write_f32s(&mut *ctx.engine, out, &[extra])?;
            ctx.finish(S_OK)
        }
        // 6: SetTransform(this, transform)
        6 => {
            let matrix = matrix_arg(ctx, 1)?;
            if let Some(brush) = ctx.state.d2d1().brush_mut(this) {
                match brush {
                    BrushRecord::Solid { transform, .. }
                    | BrushRecord::Linear { transform, .. }
                    | BrushRecord::Radial { transform, .. }
                    | BrushRecord::Bitmap { transform, .. } => *transform = matrix,
                }
            }
            ctx.finish(S_OK)
        }
        // 7: GetTransform(this, transform)
        7 => {
            let matrix = ctx
                .state
                .d2d1()
                .brush(this)
                .map_or(Matrix::IDENTITY, BrushRecord::transform);
            let out = ptr_arg(ctx, 1)?;
            write_matrix(&mut *ctx.engine, out, matrix)?;
            ctx.finish(S_OK)
        }
        // 8..: the per-brush slots
        _ => match iface {
            IFACE_SOLID_COLOR_BRUSH => dispatch_solid(ctx, this, slot),
            IFACE_LINEAR_GRADIENT_BRUSH => dispatch_linear(ctx, this, slot),
            IFACE_RADIAL_GRADIENT_BRUSH => dispatch_radial(ctx, this, slot),
            IFACE_BITMAP_BRUSH => dispatch_bitmap_brush(ctx, this, slot),
            _ => ctx.finish(E_NOTIMPL),
        },
    }
}

/// `ID2D1SolidColorBrush`'s `SetColor` / `GetColor`.
fn dispatch_solid(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    match slot {
        // 8: SetColor(this, color)
        8 => {
            let color = color_arg(ctx, 1)?;
            if let Some(BrushRecord::Solid { color: slot, .. }) = ctx.state.d2d1().brush_mut(this) {
                *slot = color;
            }
            ctx.finish(S_OK)
        }
        // 9: GetColor(this, color)
        9 => {
            let color = match ctx.state.d2d1().brush(this) {
                Some(BrushRecord::Solid { color, .. }) => *color,
                _ => super::Color::TRANSPARENT,
            };
            let out = ptr_arg(ctx, 1)?;
            super::write_color(&mut *ctx.engine, out, color)?;
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `ID2D1LinearGradientBrush` slots 8..=12.
fn dispatch_linear(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    match slot {
        // 8: GetStartPoint
        8 | 10 => {
            let value = match ctx.state.d2d1().brush(this) {
                Some(BrushRecord::Linear { start, end, .. }) => {
                    if slot == 8 {
                        *start
                    } else {
                        *end
                    }
                }
                _ => Point::default(),
            };
            let out = ptr_arg(ctx, 1)?;
            write_point(&mut *ctx.engine, out, value)?;
            ctx.finish(S_OK)
        }
        // 9: SetStartPoint / 11: SetEndPoint
        9 | 11 => {
            let point = point_arg(ctx, 1)?;
            if let Some(BrushRecord::Linear { start, end, .. }) = ctx.state.d2d1().brush_mut(this) {
                if slot == 9 {
                    *start = point;
                } else {
                    *end = point;
                }
            }
            ctx.finish(S_OK)
        }
        // 12: GetGradientStopCollection
        12 => {
            let collection = ctx
                .state
                .d2d1()
                .brush(this)
                .map_or(0, BrushRecord::collection);
            let out = ptr_arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            crate::guest_memory::write_u64(&mut *ctx.engine, out, collection)?;
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `ID2D1RadialGradientBrush` slots 8..=16.
fn dispatch_radial(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    match slot {
        // 8/10/12/14: GetCenter, GetGradientOriginOffset, GetRadiusX/GetRadiusY
        8 | 10 => {
            let value = match ctx.state.d2d1().brush(this) {
                Some(BrushRecord::Radial {
                    center,
                    origin_offset,
                    ..
                }) => {
                    if slot == 8 {
                        *center
                    } else {
                        *origin_offset
                    }
                }
                _ => Point::default(),
            };
            let out = ptr_arg(ctx, 1)?;
            write_point(&mut *ctx.engine, out, value)?;
            ctx.finish(S_OK)
        }
        12 | 14 => {
            let value = match ctx.state.d2d1().brush(this) {
                Some(BrushRecord::Radial {
                    radius_x, radius_y, ..
                }) => {
                    if slot == 12 {
                        *radius_x
                    } else {
                        *radius_y
                    }
                }
                _ => 0.0,
            };
            let out = ptr_arg(ctx, 1)?;
            write_f32s(&mut *ctx.engine, out, &[value])?;
            ctx.finish(S_OK)
        }
        // 9/11: SetCenter / SetGradientOriginOffset
        9 | 11 => {
            let point = point_arg(ctx, 1)?;
            if let Some(BrushRecord::Radial {
                center,
                origin_offset,
                ..
            }) = ctx.state.d2d1().brush_mut(this)
            {
                if slot == 9 {
                    *center = point;
                } else {
                    *origin_offset = point;
                }
            }
            ctx.finish(S_OK)
        }
        // 13/15: SetRadiusX / SetRadiusY
        13 | 15 => {
            let value = f32_arg(ctx, 1)?;
            if let Some(BrushRecord::Radial {
                radius_x, radius_y, ..
            }) = ctx.state.d2d1().brush_mut(this)
            {
                if slot == 13 {
                    *radius_x = value;
                } else {
                    *radius_y = value;
                }
            }
            ctx.finish(S_OK)
        }
        // 16: GetGradientStopCollection
        16 => {
            let collection = ctx
                .state
                .d2d1()
                .brush(this)
                .map_or(0, BrushRecord::collection);
            let out = ptr_arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            crate::guest_memory::write_u64(&mut *ctx.engine, out, collection)?;
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `ID2D1BitmapBrush` slots 8..=15.
fn dispatch_bitmap_brush(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    match slot {
        // 8/9: SetExtendModeX/SetExtendModeY, 10: SetInterpolationMode
        8..=10 => {
            let value = u32_arg(ctx, 1)?;
            if let Some(BrushRecord::Bitmap {
                extend_x,
                extend_y,
                interpolation,
                ..
            }) = ctx.state.d2d1().brush_mut(this)
            {
                match slot {
                    8 => *extend_x = value,
                    9 => *extend_y = value,
                    _ => *interpolation = value,
                }
            }
            ctx.finish(S_OK)
        }
        // 11: SetBitmap(this, bitmap)
        11 => {
            let bitmap = ptr_arg(ctx, 1)?;
            if let Some(BrushRecord::Bitmap { bitmap: slot, .. }) = ctx.state.d2d1().brush_mut(this)
            {
                *slot = bitmap;
            }
            ctx.finish(S_OK)
        }
        // 12/13/14: GetExtendModeX/Y, GetInterpolationMode
        12..=14 => {
            let value = match ctx.state.d2d1().brush(this) {
                Some(BrushRecord::Bitmap {
                    extend_x,
                    extend_y,
                    interpolation,
                    ..
                }) => match slot {
                    12 => *extend_x,
                    13 => *extend_y,
                    _ => *interpolation,
                },
                _ => 0,
            };
            let out = ptr_arg(ctx, 1)?;
            write_u32(&mut *ctx.engine, out, value)?;
            ctx.finish(S_OK)
        }
        // 15: GetBitmap(this, bitmap)
        15 => {
            let bitmap = match ctx.state.d2d1().brush(this) {
                Some(BrushRecord::Bitmap { bitmap, .. }) => *bitmap,
                _ => 0,
            };
            let out = ptr_arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            crate::guest_memory::write_u64(&mut *ctx.engine, out, bitmap)?;
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `ID2D1Bitmap` / `ID2D1Bitmap1` slots.
fn dispatch_bitmap(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    this: u64,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let Some(D2DObject::Bitmap(record)) = ctx.state.d2d1().get(this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let record = record.clone();
    match slot {
        // 3: GetFactory
        3 => {
            let out = ptr_arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            crate::guest_memory::write_u64(&mut *ctx.engine, out, record.factory)?;
            ctx.finish(S_OK)
        }
        // 4: GetSize (DIPs)
        4 => {
            let (dpi_x, dpi_y) = (record.dpi_x.max(1.0), record.dpi_y.max(1.0));
            let out = ptr_arg(ctx, 1)?;
            write_f32s(
                &mut *ctx.engine,
                out,
                &[
                    record.width as f32 * 96.0 / dpi_x,
                    record.height as f32 * 96.0 / dpi_y,
                ],
            )?;
            ctx.finish(S_OK)
        }
        // 5: GetPixelSize
        5 => {
            let out = ptr_arg(ctx, 1)?;
            write_u32(&mut *ctx.engine, out, record.width)?;
            write_u32(&mut *ctx.engine, out.saturating_add(4), record.height)?;
            ctx.finish(S_OK)
        }
        // 6: GetPixelFormat(this, pixelFormat)
        6 => {
            let out = ptr_arg(ctx, 1)?;
            write_u32(&mut *ctx.engine, out, DXGI_FORMAT_B8G8R8A8_UNORM)?;
            write_u32(
                &mut *ctx.engine,
                out.saturating_add(4),
                ALPHA_MODE_PREMULTIPLIED,
            )?;
            ctx.finish(S_OK)
        }
        // 7: GetDpi
        7 => {
            let x_out = ptr_arg(ctx, 1)?;
            let y_out = ptr_arg(ctx, 2)?;
            write_f32s(&mut *ctx.engine, x_out, &[record.dpi_x])?;
            write_f32s(&mut *ctx.engine, y_out, &[record.dpi_y])?;
            ctx.finish(S_OK)
        }
        // 8: CopyFromBitmap(this, destPoint, bitmap, srcRect)
        8 => copy_from_bitmap(ctx, this, 1, 2, 3),
        // 9: CopyFromRenderTarget(this, destPoint, renderTarget, srcRect)
        9 => copy_from_render_target(ctx, this, 1, 2, 3),
        // 10: CopyFromMemory(this, dstRect, srcData, pitch)
        10 => copy_from_memory(ctx, this, iface, 2, 3),
        // 11..=16: ID2D1Bitmap1's colour context, options, properties and the
        // map/unmap pair. The bitmap this module keeps is already a CPU-visible
        // pixel buffer, and reporting the 1.1-only metadata as absent is
        // honest; `GetOptions` reports `CANNOT_DRAW` off, i.e. 0.
        11 => ctx.finish(E_NOTIMPL),
        12 => {
            let out = ptr_arg(ctx, 1)?;
            write_u32(&mut *ctx.engine, out, 0)?;
            ctx.finish(S_OK)
        }
        13 => {
            let out = ptr_arg(ctx, 1)?;
            if out != 0 {
                write_u32(&mut *ctx.engine, out, DXGI_FORMAT_B8G8R8A8_UNORM)?;
                write_u32(
                    &mut *ctx.engine,
                    out.saturating_add(4),
                    ALPHA_MODE_PREMULTIPLIED,
                )?;
                write_f32s(
                    &mut *ctx.engine,
                    out.saturating_add(8),
                    &[record.dpi_x, record.dpi_y],
                )?;
            }
            ctx.finish(S_OK)
        }
        14 => ctx.finish(E_NOTIMPL),
        15 | 16 => ctx.finish(E_NOTIMPL),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `CopyFromBitmap`: a region-to-region blit between two of our bitmaps.
fn copy_from_bitmap(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    dest_index: usize,
    source_index: usize,
    rect_index: usize,
) -> Result<WinApiHandlerResult> {
    let dest_pointer = ptr_arg(ctx, dest_index)?;
    let dest_point = read_point(&mut *ctx.engine, dest_pointer)?;
    let source_address = ptr_arg(ctx, source_index)?;
    let rect_address = ptr_arg(ctx, rect_index)?;
    let source = match ctx.state.d2d1().bitmap(source_address) {
        Some(record) => (record.width, record.height, Arc::clone(&record.pixels)),
        None => return ctx.finish(E_INVALIDARG),
    };
    let (left, top, right, bottom) = if rect_address == 0 {
        (0, 0, source.0 as i64, source.1 as i64)
    } else {
        let values = super::read_f32s::<4>(&mut *ctx.engine, rect_address)?;
        (
            values[0] as i64,
            values[1] as i64,
            values[2] as i64,
            values[3] as i64,
        )
    };
    blit_into(
        ctx,
        this,
        dest_point,
        (source.0, source.1, &source.2),
        (left, top, right, bottom),
    )
}

/// `CopyFromRenderTarget`: the same blit, with the render target's own buffer
/// as the source.
fn copy_from_render_target(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    dest_index: usize,
    source_index: usize,
    rect_index: usize,
) -> Result<WinApiHandlerResult> {
    let dest_pointer = ptr_arg(ctx, dest_index)?;
    let dest_point = read_point(&mut *ctx.engine, dest_pointer)?;
    let target_address = ptr_arg(ctx, source_index)?;
    let rect_address = ptr_arg(ctx, rect_index)?;
    let Some(target) = ctx.state.d2d1().render_target(target_address) else {
        return ctx.finish(E_INVALIDARG);
    };
    let width = target.width();
    let height = target.height();
    let pixels = Arc::new(target.pixel_snapshot());
    let (left, top, right, bottom) = if rect_address == 0 {
        (0, 0, i64::from(width), i64::from(height))
    } else {
        let values = super::read_f32s::<4>(&mut *ctx.engine, rect_address)?;
        (
            values[0] as i64,
            values[1] as i64,
            values[2] as i64,
            values[3] as i64,
        )
    };
    blit_into(
        ctx,
        this,
        dest_point,
        (width, height, &pixels),
        (left, top, right, bottom),
    )
}

/// `CopyFromMemory`: upload guest texels into a rectangle of this bitmap.
fn copy_from_memory(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    _iface: u16,
    rect_index: usize,
    data_index: usize,
) -> Result<WinApiHandlerResult> {
    let rect_address = ptr_arg(ctx, rect_index)?;
    let data = ptr_arg(ctx, data_index)?;
    let pitch = u32_arg(ctx, 4)?;
    let values = super::read_f32s::<4>(&mut *ctx.engine, rect_address)?;
    let (left, top, right, bottom) = (
        values[0] as i64,
        values[1] as i64,
        values[2] as i64,
        values[3] as i64,
    );
    let width = (right - left).max(0);
    let height = (bottom - top).max(0);
    if width == 0 || height == 0 || data == 0 || pitch == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let row_bytes = usize::try_from(width * 4).unwrap_or(0);
    let Some(D2DObject::Bitmap(record)) = ctx.state.d2d1().get_mut(this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let pixels = Arc::make_mut(&mut record.pixels);
    for row in 0..height {
        let source = data
            .saturating_add((row as u64).saturating_mul(u64::from(pitch)))
            .saturating_add((left as u64) * 4);
        let mut bytes = vec![0_u8; row_bytes];
        read_bytes(&mut *ctx.engine, source, &mut bytes).context("bitmap upload")?;
        for column in 0..width {
            let index = usize::try_from((top + row) * i64::from(record.width) + (left + column))
                .unwrap_or(usize::MAX);
            let start = usize::try_from(column * 4).unwrap_or(0);
            let mut word = [0_u8; 4];
            word.copy_from_slice(&bytes[start..start + 4]);
            if let Some(slot) = pixels.get_mut(index) {
                *slot = u32::from_le_bytes(word);
            }
        }
    }
    ctx.finish(S_OK)
}

/// Blit `source` (a region of a `width`×`height` buffer) onto `this` at
/// `dest_point`.
fn blit_into(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    dest_point: Point,
    source: (u32, u32, &Arc<Vec<u32>>),
    region: (i64, i64, i64, i64),
) -> Result<WinApiHandlerResult> {
    let (source_width, source_height, pixels) = source;
    let (left, top, right, bottom) = region;
    let Some(D2DObject::Bitmap(record)) = ctx.state.d2d1().get_mut(this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let target = Arc::make_mut(&mut record.pixels);
    let dest_x = dest_point.x as i64;
    let dest_y = dest_point.y as i64;
    let mut copied = 0_usize;
    for row in top.max(0)..bottom.min(i64::from(source_height)) {
        for column in left.max(0)..right.min(i64::from(source_width)) {
            let source_index = usize::try_from(row * i64::from(source_width) + column).unwrap_or(0);
            let Some(&texel) = pixels.get(source_index) else {
                continue;
            };
            let tx = dest_x + (column - left);
            let ty = dest_y + (row - top);
            if tx < 0 || ty < 0 {
                continue;
            }
            let target_index =
                usize::try_from(ty * i64::from(record.width) + tx).unwrap_or(usize::MAX);
            if let Some(slot) = target.get_mut(target_index) {
                *slot = texel;
                copied += 1;
            }
        }
    }
    let _ = copied;
    ctx.finish(S_OK)
}

// ── constructors the render target uses ────────────────────────────────────

/// Create a solid colour brush object.
pub(crate) fn create_solid(
    ctx: &mut HandlerContext<'_>,
    factory: u64,
    color: super::Color,
) -> Result<u64> {
    let record = BrushRecord::Solid {
        factory,
        color,
        opacity: 1.0,
        transform: Matrix::IDENTITY,
    };
    alloc_object(ctx, IFACE_SOLID_COLOR_BRUSH, D2DObject::Brush(record))
}

/// Create a linear gradient brush object.
pub(crate) fn create_linear(
    ctx: &mut HandlerContext<'_>,
    factory: u64,
    collection: u64,
    stops: Vec<GradientStop>,
    start: Point,
    end: Point,
) -> Result<u64> {
    let record = BrushRecord::Linear {
        factory,
        collection,
        stops,
        start,
        end,
        opacity: 1.0,
        transform: Matrix::IDENTITY,
    };
    alloc_object(ctx, IFACE_LINEAR_GRADIENT_BRUSH, D2DObject::Brush(record))
}

/// Create a radial gradient brush object.
#[allow(clippy::too_many_arguments)] // mirrors the Win32 signature it serves
pub(crate) fn create_radial(
    ctx: &mut HandlerContext<'_>,
    factory: u64,
    collection: u64,
    stops: Vec<GradientStop>,
    center: Point,
    origin_offset: Point,
    radius_x: f32,
    radius_y: f32,
) -> Result<u64> {
    let record = BrushRecord::Radial {
        factory,
        collection,
        stops,
        center,
        origin_offset,
        radius_x,
        radius_y,
        opacity: 1.0,
        transform: Matrix::IDENTITY,
    };
    alloc_object(ctx, IFACE_RADIAL_GRADIENT_BRUSH, D2DObject::Brush(record))
}

/// Create a bitmap brush object.
pub(crate) fn create_bitmap_brush(
    ctx: &mut HandlerContext<'_>,
    factory: u64,
    bitmap: u64,
    extend_x: u32,
    extend_y: u32,
    interpolation: u32,
) -> Result<u64> {
    let record = BrushRecord::Bitmap {
        factory,
        bitmap,
        extend_x,
        extend_y,
        interpolation,
        opacity: 1.0,
        transform: Matrix::IDENTITY,
    };
    alloc_object(ctx, IFACE_BITMAP_BRUSH, D2DObject::Brush(record))
}

/// Create a bitmap object holding `pixels`.
#[allow(clippy::too_many_arguments)] // mirrors the Win32 signature it serves
pub(crate) fn create_bitmap(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    factory: u64,
    width: u32,
    height: u32,
    dpi_x: f32,
    dpi_y: f32,
    pixels: Vec<u32>,
) -> Result<u64> {
    if pixels.len() > MAX_BITMAP_PIXELS {
        return Ok(0);
    }
    let record = BitmapRecord {
        iface,
        factory,
        width,
        height,
        dpi_x: if dpi_x > 0.0 { dpi_x } else { 96.0 },
        dpi_y: if dpi_y > 0.0 { dpi_y } else { 96.0 },
        pixels: Arc::new(pixels),
    };
    alloc_object(ctx, iface, D2DObject::Bitmap(record))
}

/// Create a gradient stop collection object.
pub(crate) fn create_stop_collection(
    ctx: &mut HandlerContext<'_>,
    factory: u64,
    stops: Vec<GradientStop>,
    extend_mode: u32,
) -> Result<u64> {
    let record = StopCollectionRecord {
        factory,
        stops,
        color_interpolation: COLOR_INTERPOLATION_STRAIGHT,
        extend_mode,
    };
    alloc_object(
        ctx,
        IFACE_GRADIENT_STOP_COLLECTION,
        D2DObject::StopCollection(record),
    )
}
