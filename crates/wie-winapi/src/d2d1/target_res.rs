//! The resource-creation slots a render target and a device context answer:
//! brushes, bitmaps, layers and the clips/opacity helpers around them.
//!
//! Split from [`super::render_target`] because a creation slot reads as a
//! constructor, not as a draw: the draw slots are one table and these are
//! another.

use anyhow::Result;

use crate::guest_memory::{read_bytes, read_u32, write_u64};
use crate::{HandlerContext, WinApiHandlerResult};

use super::brush::{
    EXTEND_MODE_CLAMP, GradientStop, MAX_BITMAP_PIXELS, create_bitmap, create_bitmap_brush,
    create_linear, create_radial, create_solid, create_stop_collection,
};
use super::render_target::{DIP_BASELINE_DPI, LayerFrame, LayerRecord, RenderTargetRecord};
use super::{
    D2DObject, E_INVALIDARG, E_OUTOFMEMORY, E_POINTER, S_OK, alloc_object, color_arg, ptr_arg,
    u32_arg,
};

// ── brushes ────────────────────────────────────────────────────────────────

/// `CreateSolidColorBrush(this, color, brushProperties, solidColorBrush)`.
pub(super) fn create_solid_brush_slot(
    ctx: &mut HandlerContext<'_>,
    this: u64,
) -> Result<WinApiHandlerResult> {
    let color = color_arg(ctx, 1)?;
    let out = ptr_arg(ctx, 3)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let factory = ctx
        .state
        .d2d1()
        .render_target(this)
        .map_or(0, |rt| rt.factory);
    let address = create_solid(ctx, factory, color)?;
    write_u64(&mut *ctx.engine, out, address)?;
    ctx.finish(if address == 0 { E_OUTOFMEMORY } else { S_OK })
}

/// `CreateGradientStopCollection(this, stops, count, colorInterpolationMode,
/// out)`.
pub(super) fn create_stop_collection_slot(
    ctx: &mut HandlerContext<'_>,
    this: u64,
) -> Result<WinApiHandlerResult> {
    let address = ptr_arg(ctx, 1)?;
    let count = u32_arg(ctx, 2)?;
    let out = ptr_arg(ctx, 4)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let mut stops = Vec::new();
    for index in 0..usize::try_from(count).unwrap_or(0).min(64) {
        let element = address.saturating_add((index as u64).saturating_mul(20));
        let mut bytes = [0_u8; 20];
        read_bytes(&mut *ctx.engine, element, &mut bytes)?;
        let value = |offset: usize| {
            f32::from_le_bytes([
                bytes[offset],
                bytes[offset + 1],
                bytes[offset + 2],
                bytes[offset + 3],
            ])
        };
        stops.push(GradientStop {
            position: value(0),
            color: super::Color {
                r: value(4),
                g: value(8),
                b: value(12),
                a: value(16),
            },
        });
    }
    let factory = ctx
        .state
        .d2d1()
        .render_target(this)
        .map_or(0, |rt| rt.factory);
    let created = create_stop_collection(ctx, factory, stops, EXTEND_MODE_CLAMP)?;
    write_u64(&mut *ctx.engine, out, created)?;
    ctx.finish(if created == 0 { E_OUTOFMEMORY } else { S_OK })
}

/// `CreateLinearGradientBrush(this, properties, brushProperties, collection,
/// out)`.
pub(super) fn create_linear_brush_slot(
    ctx: &mut HandlerContext<'_>,
    this: u64,
) -> Result<WinApiHandlerResult> {
    let properties = ptr_arg(ctx, 1)?;
    let collection = ptr_arg(ctx, 3)?;
    let out = ptr_arg(ctx, 4)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let points = super::read_f32s::<4>(&mut *ctx.engine, properties)?;
    let stops = ctx
        .state
        .d2d1()
        .stop_collection(collection)
        .map(|record| record.sorted())
        .unwrap_or_default();
    let factory = ctx
        .state
        .d2d1()
        .render_target(this)
        .map_or(0, |rt| rt.factory);
    let created = create_linear(
        ctx,
        factory,
        collection,
        stops,
        super::Point::new(points[0], points[1]),
        super::Point::new(points[2], points[3]),
    )?;
    write_u64(&mut *ctx.engine, out, created)?;
    ctx.finish(if created == 0 { E_OUTOFMEMORY } else { S_OK })
}

/// `CreateRadialGradientBrush(this, properties, brushProperties, collection,
/// out)`.
pub(super) fn create_radial_brush_slot(
    ctx: &mut HandlerContext<'_>,
    this: u64,
) -> Result<WinApiHandlerResult> {
    let properties = ptr_arg(ctx, 1)?;
    let collection = ptr_arg(ctx, 3)?;
    let out = ptr_arg(ctx, 4)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let values = super::read_f32s::<6>(&mut *ctx.engine, properties)?;
    let stops = ctx
        .state
        .d2d1()
        .stop_collection(collection)
        .map(|record| record.sorted())
        .unwrap_or_default();
    let factory = ctx
        .state
        .d2d1()
        .render_target(this)
        .map_or(0, |rt| rt.factory);
    let created = create_radial(
        ctx,
        factory,
        collection,
        stops,
        super::Point::new(values[0], values[1]),
        super::Point::new(values[2], values[3]),
        values[4],
        values[5],
    )?;
    write_u64(&mut *ctx.engine, out, created)?;
    ctx.finish(if created == 0 { E_OUTOFMEMORY } else { S_OK })
}

/// `CreateBitmapBrush(this, bitmap, bitmapBrushProperties, brushProperties,
/// out)`.
pub(super) fn create_bitmap_brush_slot(
    ctx: &mut HandlerContext<'_>,
    this: u64,
) -> Result<WinApiHandlerResult> {
    let bitmap = ptr_arg(ctx, 1)?;
    let properties = ptr_arg(ctx, 2)?;
    let out = ptr_arg(ctx, 4)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let (extend_x, extend_y, interpolation) = if properties == 0 {
        (EXTEND_MODE_CLAMP, EXTEND_MODE_CLAMP, 0)
    } else {
        let mut values = [0_u32; 3];
        for (index, slot) in values.iter_mut().enumerate() {
            let element = properties.saturating_add((index as u64).saturating_mul(4));
            *slot = read_u32(&mut *ctx.engine, element).unwrap_or(0);
        }
        (values[0], values[1], values[2])
    };
    let factory = ctx
        .state
        .d2d1()
        .render_target(this)
        .map_or(0, |rt| rt.factory);
    let created = create_bitmap_brush(ctx, factory, bitmap, extend_x, extend_y, interpolation)?;
    write_u64(&mut *ctx.engine, out, created)?;
    ctx.finish(if created == 0 { E_OUTOFMEMORY } else { S_OK })
}

// ── bitmaps ────────────────────────────────────────────────────────────────

/// `CreateBitmap(size, srcData, pitch, bitmapProperties, bitmap)`.
///
/// `D2D1_SIZE_U` is a two-`UINT32` aggregate, so it travels by value in the
/// second argument register rather than through a pointer.
pub(super) fn create_bitmap_slot(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    iface: u16,
) -> Result<WinApiHandlerResult> {
    let packed = crate::win64_args::arg(&mut *ctx.engine, 1)?;
    let width = u32::try_from(packed & u64::from(u32::MAX)).unwrap_or(0);
    let height = u32::try_from(packed >> 32).unwrap_or(0);
    let source = ptr_arg(ctx, 2)?;
    let pitch = u32_arg(ctx, 3)?;
    let properties = ptr_arg(ctx, 4)?;
    let out = ptr_arg(ctx, 5)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let pixel_count = (width as usize)
        .saturating_mul(height as usize)
        .min(MAX_BITMAP_PIXELS);
    let mut pixels = vec![0_u32; pixel_count];
    if source != 0 && pitch > 0 {
        let row_bytes = usize::try_from(width.saturating_mul(4))
            .unwrap_or(0)
            .min(pitch as usize);
        for row in 0..height {
            let address = source.saturating_add(u64::from(row).saturating_mul(u64::from(pitch)));
            let start = (row as usize).saturating_mul(width as usize);
            if start >= pixels.len() {
                break;
            }
            let mut bytes = vec![0_u8; row_bytes];
            read_bytes(&mut *ctx.engine, address, &mut bytes)?;
            for column in 0..(row_bytes / 4) {
                let offset = column * 4;
                let mut word = [0_u8; 4];
                word.copy_from_slice(&bytes[offset..offset + 4]);
                if let Some(slot) = pixels.get_mut(start.saturating_add(column)) {
                    *slot = u32::from_le_bytes(word);
                }
            }
        }
    }
    let (dpi_x, dpi_y) = if properties == 0 {
        (DIP_BASELINE_DPI, DIP_BASELINE_DPI)
    } else {
        let values = super::read_f32s::<2>(&mut *ctx.engine, properties.saturating_add(8))?;
        (values[0], values[1])
    };
    let factory = ctx
        .state
        .d2d1()
        .render_target(this)
        .map_or(0, |rt| rt.factory);
    let created = create_bitmap(ctx, iface, factory, width, height, dpi_x, dpi_y, pixels)?;
    write_u64(&mut *ctx.engine, out, created)?;
    ctx.finish(if created == 0 { E_OUTOFMEMORY } else { S_OK })
}

// ── layers and clips ───────────────────────────────────────────────────────

/// `PushLayer(this, layerParameters, layer)`.
pub(super) fn push_layer(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let parameters = ptr_arg(ctx, 1)?;
    let layer = ptr_arg(ctx, 2)?;
    let opacity = if parameters == 0 {
        1.0
    } else {
        // `D2D1_LAYER_PARAMETERS` is `{contentBounds (16), geometricMask (8),
        // maskAntialiasMode (4), maskTransform (24), opacity (4),
        // layerOptions (4)}`, so the opacity sits at 44.
        super::read_f32s::<1>(&mut *ctx.engine, parameters.saturating_add(44))?[0]
    };
    if layer != 0
        && let Some(D2DObject::Layer(record)) = ctx.state.d2d1().get_mut(layer)
    {
        record.width = 0;
        record.height = 0;
    }
    if let Some(target) = ctx.state.d2d1().render_target_mut(this) {
        target.layers.push(LayerFrame {
            ops: Vec::new(),
            opacity: if opacity.is_nan() { 1.0 } else { opacity },
        });
    }
    ctx.finish(S_OK)
}

/// `PushAxisAlignedClip(this, clipRect, antialiasMode)`.
pub(super) fn push_clip(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let rect = super::rect_arg(ctx, 1)?;
    let Some(target) = ctx.state.d2d1().render_target_mut(this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let device = target.device_transform();
    let corners = [
        super::Point::new(rect.left, rect.top).transform(&device),
        super::Point::new(rect.right, rect.top).transform(&device),
        super::Point::new(rect.right, rect.bottom).transform(&device),
        super::Point::new(rect.left, rect.bottom).transform(&device),
    ];
    let mut clip = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
    for corner in corners {
        clip = (
            clip.0.min(corner.x.floor() as i32),
            clip.1.min(corner.y.floor() as i32),
            clip.2.max(corner.x.ceil() as i32),
            clip.3.max(corner.y.ceil() as i32),
        );
    }
    if let Some(outer) = target.clips.last().copied() {
        clip = (
            clip.0.max(outer.0),
            clip.1.max(outer.1),
            clip.2.min(outer.2),
            clip.3.min(outer.3),
        );
    }
    target.clips.push(clip);
    ctx.finish(S_OK)
}

/// The slots that answer without a draw: compatible targets, layers and the
/// maximum bitmap size.
pub(super) fn dispatch_misc(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    match slot {
        // 12: CreateCompatibleRenderTarget(this, desiredSize, desiredPixelSize,
        //     desiredFormat, options, out)
        12 => {
            let desired_pixel_size = ptr_arg(ctx, 2)?;
            let out = ptr_arg(ctx, 5)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let (width, height) = ctx
                .state
                .d2d1()
                .render_target(this)
                .map_or((0, 0), |rt| (rt.width, rt.height));
            let (width, height) = if desired_pixel_size == 0 {
                (width, height)
            } else {
                (
                    read_u32(&mut *ctx.engine, desired_pixel_size).unwrap_or(width),
                    read_u32(&mut *ctx.engine, desired_pixel_size.saturating_add(4))
                        .unwrap_or(height),
                )
            };
            let record =
                RenderTargetRecord::bitmap(width, height, DIP_BASELINE_DPI, DIP_BASELINE_DPI);
            let iface = record.iface();
            let address = alloc_object(ctx, iface, D2DObject::RenderTarget(Box::new(record)))?;
            write_u64(&mut *ctx.engine, out, address)?;
            ctx.finish(if address == 0 { E_OUTOFMEMORY } else { S_OK })
        }
        // 13: CreateLayer(this, size, layer)
        13 => {
            let size = ptr_arg(ctx, 1)?;
            let out = ptr_arg(ctx, 2)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let (width, height) = if size == 0 {
                (0, 0)
            } else {
                (
                    super::read_f32s::<1>(&mut *ctx.engine, size)?[0] as u32,
                    super::read_f32s::<1>(&mut *ctx.engine, size.saturating_add(4))?[0] as u32,
                )
            };
            let address = alloc_object(
                ctx,
                super::IFACE_LAYER,
                D2DObject::Layer(LayerRecord { width, height }),
            )?;
            write_u64(&mut *ctx.engine, out, address)?;
            ctx.finish(if address == 0 { E_OUTOFMEMORY } else { S_OK })
        }
        // 14: CreateMesh(this, ID2D1Mesh **mesh) — an empty triangle list the
        // guest fills through `Open`'s tessellation sink.
        14 => {
            let out = ptr_arg(ctx, 1)?;
            super::mesh::create_mesh(ctx, out)
        }
        // 55: GetMaximumBitmapSize(this, size)
        _ => {
            let out = ptr_arg(ctx, 1)?;
            crate::guest_memory::write_u32(&mut *ctx.engine, out, 16_384)?;
            ctx.finish(S_OK)
        }
    }
}
