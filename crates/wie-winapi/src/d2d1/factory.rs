//! `ID2D1Factory` / `ID2D1Factory1`, `ID2D1Device` and `ID2D1StrokeStyle`:
//! the object graph's roots and the factory's `Create*` slots.

use anyhow::Result;

use crate::guest_memory::{read_bytes, read_u32, write_u32, write_u64};
use crate::{HandlerContext, WinApiHandlerResult};

use super::geometry::{GeometryKind, GeometryRecord};
use super::render_target::{RenderTargetRecord, SurfaceLink};
use super::tessellate::StrokeStyleRecord;
use super::{
    D2DERR_UNSUPPORTED_PIXEL_FORMAT, D2DObject, DEVICE_SLOTS, E_INVALIDARG, E_NOTIMPL,
    E_OUTOFMEMORY, E_POINTER, IFACE_DEVICE, IFACE_DEVICE_CONTEXT, IFACE_ELLIPSE_GEOMETRY,
    IFACE_FACTORY1, IFACE_GEOMETRY_GROUP, IFACE_PATH_GEOMETRY, IFACE_RECTANGLE_GEOMETRY,
    IFACE_ROUNDED_RECTANGLE_GEOMETRY, IFACE_STROKE_STYLE, IFACE_STROKE_STYLE1,
    IFACE_TRANSFORMED_GEOMETRY, Matrix, Point, Rect, S_OK, alloc_object, f32_arg, matrix_arg,
    ptr_arg, read_f32s, read_matrix, read_rect, rect_arg, u32_arg, write_object_out,
};

/// The factory's own settings — nothing a guest can observe beyond the interface
/// id it was created as.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FactoryRecord {
    iface: u16,
}

impl FactoryRecord {
    /// A factory created as `iface` (`ID2D1Factory` or `ID2D1Factory1`).
    #[must_use]
    pub(crate) fn new(iface: u16) -> Self {
        Self { iface }
    }

    /// The interface id this factory answers for.
    #[must_use]
    pub(crate) fn iface(self) -> u16 {
        self.iface
    }
}

/// `ID2D1Device`: the DXGI device's Direct2D side, holding the texture-memory
/// budget a guest may set and read back.
/// Direct2D 1.1's documented default texture budget is 0, meaning "unbounded by
/// the guest"; a renderer that sets one gets it back unchanged, which is what
/// the derived `Default` gives a fresh device.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct DeviceRecord {
    maximum_texture_memory: u32,
}

impl DeviceRecord {
    /// A fresh device.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }
}

// ── dispatch ───────────────────────────────────────────────────────────────

/// Dispatch a factory, device or stroke-style slot.
pub(crate) fn dispatch(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    this: u64,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    match iface {
        IFACE_DEVICE => dispatch_device(ctx, this, slot),
        IFACE_STROKE_STYLE | IFACE_STROKE_STYLE1 => dispatch_stroke_style(ctx, this, slot),
        _ => dispatch_factory(ctx, iface, this, slot),
    }
}

/// The `ID2D1Factory` slots, shared by `ID2D1Factory1`'s inherited half.
fn dispatch_factory(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    this: u64,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    match slot {
        // 3: ReloadSystemMetrics(this)
        3 => ctx.finish(S_OK),
        // 4: GetDesktopDpi(this, dpiX, dpiY)
        4 => {
            let x_out = ptr_arg(ctx, 1)?;
            let y_out = ptr_arg(ctx, 2)?;
            let (x, y) = desktop_dpi();
            super::write_f32s(&mut *ctx.engine, x_out, &[x])?;
            super::write_f32s(&mut *ctx.engine, y_out, &[y])?;
            ctx.finish(S_OK)
        }
        // 5: CreateRectangleGeometry(this, rectangle, geometry)
        5 => {
            let rect = rect_arg(ctx, 1)?;
            let out = ptr_arg(ctx, 2)?;
            let record = GeometryRecord {
                factory: this,
                iface: IFACE_RECTANGLE_GEOMETRY,
                kind: GeometryKind::Rectangle(rect),
            };
            create_geometry(ctx, record, out)
        }
        // 6: CreateRoundedRectangleGeometry(this, roundedRectangle, geometry)
        6 => {
            let address = ptr_arg(ctx, 1)?;
            let rect = read_rect(&mut *ctx.engine, address)?;
            let radii = read_f32s::<2>(&mut *ctx.engine, address.saturating_add(16))?;
            let out = ptr_arg(ctx, 2)?;
            let record = GeometryRecord {
                factory: this,
                iface: IFACE_ROUNDED_RECTANGLE_GEOMETRY,
                kind: GeometryKind::RoundedRectangle {
                    rect,
                    radius_x: radii[0],
                    radius_y: radii[1],
                },
            };
            create_geometry(ctx, record, out)
        }
        // 7: CreateEllipseGeometry(this, ellipse, geometry)
        7 => {
            let address = ptr_arg(ctx, 1)?;
            let center = super::read_point(&mut *ctx.engine, address)?;
            let radii = read_f32s::<2>(&mut *ctx.engine, address.saturating_add(8))?;
            let out = ptr_arg(ctx, 2)?;
            let record = GeometryRecord {
                factory: this,
                iface: IFACE_ELLIPSE_GEOMETRY,
                kind: GeometryKind::Ellipse {
                    center,
                    radius_x: radii[0],
                    radius_y: radii[1],
                },
            };
            create_geometry(ctx, record, out)
        }
        // 8: CreateGeometryGroup(this, fillMode, geometries, geometriesCount,
        //    geometryGroup)
        8 => {
            let fill_mode = u32_arg(ctx, 1)?;
            let addresses = ptr_arg(ctx, 2)?;
            let count = u32_arg(ctx, 3)?;
            let out = ptr_arg(ctx, 4)?;
            let mut members = Vec::new();
            for index in 0..usize::try_from(count).unwrap_or(0) {
                let element = addresses.saturating_add((index as u64).saturating_mul(8));
                let mut bytes = [0_u8; 8];
                read_bytes(&mut *ctx.engine, element, &mut bytes)?;
                let member = u64::from_le_bytes(bytes);
                if let Some(path) = super::geometry::geometry_path(ctx, member) {
                    members.push(path);
                }
            }
            let record = GeometryRecord {
                factory: this,
                iface: IFACE_GEOMETRY_GROUP,
                kind: GeometryKind::Group { members, fill_mode },
            };
            create_geometry(ctx, record, out)
        }
        // 9: CreateTransformedGeometry(this, sourceGeometry, transform,
        //    transformedGeometry)
        9 => {
            let source = ptr_arg(ctx, 1)?;
            let matrix = matrix_arg(ctx, 2)?;
            let out = ptr_arg(ctx, 3)?;
            let path = super::geometry::geometry_path(ctx, source).unwrap_or_default();
            let record = GeometryRecord {
                factory: this,
                iface: IFACE_TRANSFORMED_GEOMETRY,
                kind: GeometryKind::Transformed {
                    matrix,
                    source: path,
                },
            };
            create_geometry(ctx, record, out)
        }
        // 10: CreatePathGeometry(this, pathGeometry)
        10 => {
            let out = ptr_arg(ctx, 1)?;
            let record = GeometryRecord {
                factory: this,
                iface: IFACE_PATH_GEOMETRY,
                kind: GeometryKind::Path(super::path::PathData::default()),
            };
            create_geometry(ctx, record, out)
        }
        // 11: CreateStrokeStyle(this, strokeStyleProperties, dashes,
        //     dashesCount, strokeStyle)
        11 => create_stroke_style(ctx, IFACE_STROKE_STYLE, 1, 2, 3, 4),
        // 12: CreateDrawingStateBlock — a state block is a layer this module
        // does not have.
        12 => ctx.finish(E_NOTIMPL),
        // 13: CreateWicBitmapRenderTarget(this, wicBitmap, renderTargetProperties,
        //     wicBitmapRenderTarget)
        13 => super::wic::create_render_target(ctx),
        // 15: CreateDxgiSurfaceRenderTarget(this, dxgiSurface,
        //     renderTargetProperties, dxgiSurfaceRenderTarget)
        15 => create_dxgi_surface_render_target(ctx, 1, 2, 3),
        // 14: CreateHwndRenderTarget(this, renderTargetProperties,
        //     hwndRenderTargetProperties, hwndRenderTarget)
        14 => create_hwnd_render_target(ctx, 1, 2, 3),
        // 16: CreateDCRenderTarget(this, renderTargetProperties, dcRenderTarget)
        16 => create_dc_render_target(ctx, 1, 2),
        _ if iface == IFACE_FACTORY1 => dispatch_factory1(ctx, this, slot),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// The `ID2D1Factory1` additions (slots 17 and up).
fn dispatch_factory1(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    match slot {
        // 17: CreateDevice(this, dxgiDevice, d2dDevice)
        17 => {
            let out = ptr_arg(ctx, 2)?;
            let address = alloc_object(
                ctx,
                IFACE_DEVICE,
                D2DObject::Device(DeviceRecord::default()),
            )?;
            write_object_out(ctx, out, address)
        }
        // 18: CreateStrokeStyle(this, properties1, dashes, dashesCount,
        //     strokeStyle) — the same shape as slot 11, one enum wider.
        18 => create_stroke_style(ctx, IFACE_STROKE_STYLE1, 1, 2, 3, 4),
        // 19: CreatePathGeometry(this, pathGeometry)
        19 => {
            let out = ptr_arg(ctx, 1)?;
            let record = GeometryRecord {
                factory: this,
                iface: IFACE_PATH_GEOMETRY,
                kind: GeometryKind::Path(super::path::PathData::default()),
            };
            create_geometry(ctx, record, out)
        }
        // 20..=26: CreateDrawingStateBlock1, CreateGdiMetafile, the two
        // effect-registration doors, UnregisterEffect, GetRegisteredEffects
        // and GetEffectProperties.
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `ID2D1Device`'s eight slots.
fn dispatch_device(
    ctx: &mut HandlerContext<'_>,
    _this: u64,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    match slot {
        // 3: CreateDeviceContext(this, options, deviceContext)
        3 => {
            let _options = u32_arg(ctx, 1)?;
            let out = ptr_arg(ctx, 2)?;
            let record = RenderTargetRecord::device_context(0, 0);
            let address = alloc_object(
                ctx,
                IFACE_DEVICE_CONTEXT,
                D2DObject::RenderTarget(Box::new(record)),
            )?;
            write_object_out(ctx, out, address)
        }
        // 4: CreatePrintControl — no print pipeline in this module.
        4 => ctx.finish(E_NOTIMPL),
        // 5: SetMaximumTextureMemory(this, megabytes)
        5 => {
            let megabytes = f32_arg(ctx, 1)?.max(0.0);
            if let Some(D2DObject::Device(device)) = ctx.state.d2d1().get_mut(_this) {
                device.maximum_texture_memory = megabytes as u32;
            }
            ctx.finish(S_OK)
        }
        // 6: GetMaximumTextureMemory(this) — a FLOAT return, in XMM0.
        6 => {
            let megabytes = match ctx.state.d2d1().get(_this) {
                Some(D2DObject::Device(device)) => device.maximum_texture_memory,
                _ => 0,
            };
            super::finish_f32(ctx, megabytes as f32)
        }
        // 7: ClearResources(this, millisecondsSinceUse)
        7 => {
            let _ = u32_arg(ctx, 1)?;
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `ID2D1StrokeStyle` (and `ID2D1StrokeStyle1`) getters.
pub(crate) fn dispatch_stroke_style(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let Some(D2DObject::StrokeStyle(style)) = ctx.state.d2d1().get(this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let style = style.clone();
    match slot {
        // 3..=6: GetStartCap, GetEndCap, GetDashCap, GetMiterLimit
        3..=5 => {
            let out = ptr_arg(ctx, 1)?;
            let value = match slot {
                3 => style.start_cap,
                4 => style.end_cap,
                _ => style.dash_cap,
            };
            write_u32(&mut *ctx.engine, out, value)?;
            ctx.finish(S_OK)
        }
        6 => {
            let out = ptr_arg(ctx, 1)?;
            super::write_f32s(&mut *ctx.engine, out, &[style.miter_limit])?;
            ctx.finish(S_OK)
        }
        // 7: GetLineJoin(this, lineJoin)
        7 => {
            let out = ptr_arg(ctx, 1)?;
            write_u32(&mut *ctx.engine, out, style.line_join)?;
            ctx.finish(S_OK)
        }
        // 8: GetDashOffset(this, dashOffset)
        8 => {
            let out = ptr_arg(ctx, 1)?;
            super::write_f32s(&mut *ctx.engine, out, &[style.dash_offset])?;
            ctx.finish(S_OK)
        }
        // 9: GetDashStyle(this, dashStyle)
        9 => {
            let out = ptr_arg(ctx, 1)?;
            write_u32(&mut *ctx.engine, out, style.dash_style)?;
            ctx.finish(S_OK)
        }
        // 10: GetDashesCount(this, dashesCount)
        10 => {
            let out = ptr_arg(ctx, 1)?;
            let count = u32::try_from(style.dashes.len()).unwrap_or(u32::MAX);
            write_u32(&mut *ctx.engine, out, count)?;
            ctx.finish(S_OK)
        }
        // 11: GetDashes(this, dashes, dashesCount)
        11 => {
            let out = ptr_arg(ctx, 1)?;
            let count = usize::try_from(u32_arg(ctx, 2)?).unwrap_or(0);
            let dashes: Vec<f32> = style.dashes.iter().copied().take(count).collect();
            super::write_f32s(&mut *ctx.engine, out, &dashes)?;
            ctx.finish(S_OK)
        }
        // 12: ID2D1StrokeStyle1::GetStrokeTransformType
        12 => {
            let out = ptr_arg(ctx, 1)?;
            write_u32(&mut *ctx.engine, out, style.transform_type)?;
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// Finish a geometry creation: allocate, record, hand back.
fn create_geometry(
    ctx: &mut HandlerContext<'_>,
    record: GeometryRecord,
    out: u64,
) -> Result<WinApiHandlerResult> {
    let iface = record.iface;
    let address = alloc_object(ctx, iface, D2DObject::Geometry(record))?;
    write_object_out(ctx, out, address)
}

/// `CreateStrokeStyle`: `props` holds `D2D1_STROKE_STYLE_PROPERTIES`.
///
/// The layout is `startCap, endCap, dashCap, lineJoin, miterLimit (float),
/// dashStyle, dashOffset (float)` — 28 bytes, packed with no padding because
/// every member is 4 bytes and the two floats sit where they fall.
fn create_stroke_style(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    props_index: usize,
    dashes_index: usize,
    count_index: usize,
    out_index: usize,
) -> Result<WinApiHandlerResult> {
    let props = ptr_arg(ctx, props_index)?;
    let dashes_address = ptr_arg(ctx, dashes_index)?;
    let dash_count = u32_arg(ctx, count_index)?;
    let out = ptr_arg(ctx, out_index)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let mut bytes = [0_u8; 28];
    if props != 0 {
        read_bytes(&mut *ctx.engine, props, &mut bytes)?;
    }
    let word = |offset: usize| -> u32 {
        let mut raw = [0_u8; 4];
        if let Some(slice) = bytes.get(offset..offset + 4) {
            raw.copy_from_slice(slice);
        }
        u32::from_le_bytes(raw)
    };
    let mut dashes = Vec::new();
    for index in 0..usize::try_from(dash_count).unwrap_or(0).min(64) {
        let element = dashes_address.saturating_add((index as u64).saturating_mul(4));
        let values = read_f32s::<1>(&mut *ctx.engine, element)?;
        dashes.push(values[0]);
    }
    let record = StrokeStyleRecord {
        iface,
        start_cap: word(0),
        end_cap: word(4),
        dash_cap: word(8),
        line_join: word(12),
        miter_limit: f32::from_bits(word(16)),
        dash_style: word(20),
        dash_offset: f32::from_bits(word(24)),
        dashes,
        transform_type: 0,
    };
    let address = alloc_object(ctx, iface, D2DObject::StrokeStyle(record))?;
    if address == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    crate::guest_memory::write_u64(&mut *ctx.engine, out, address)?;
    ctx.finish(S_OK)
}

/// The desktop DPI `GetDesktopDpi` reports.
///
/// The host window is created in logical points, so the guest's DIP and the
/// host's point are the same unit and the honest answer is the 96-dpi baseline;
/// the display's own pixel size is what `user32`'s metrics report, not a scale
/// factor this factory could apply.
fn desktop_dpi() -> (f32, f32) {
    (DEFAULT_DPI, DEFAULT_DPI)
}

/// The DPI Direct2D reports when nothing else is known.
const DEFAULT_DPI: f32 = 96.0;

/// Read a `D2D1_RENDER_TARGET_PROPERTIES`'s two DPIs, defaulting to 96.
pub(crate) fn read_target_dpi(ctx: &mut HandlerContext<'_>, address: u64) -> Result<(f32, f32)> {
    if address == 0 {
        return Ok((DEFAULT_DPI, DEFAULT_DPI));
    }
    let dpi = read_f32s::<2>(&mut *ctx.engine, address.saturating_add(16))?;
    let x = if dpi[0].is_finite() && dpi[0] > 0.0 {
        dpi[0]
    } else {
        DEFAULT_DPI
    };
    let y = if dpi[1].is_finite() && dpi[1] > 0.0 {
        dpi[1]
    } else {
        DEFAULT_DPI
    };
    Ok((x, y))
}

/// `CreateHwndRenderTarget(this, renderTargetProperties,
/// hwndRenderTargetProperties, hwndRenderTarget)`.
fn create_hwnd_render_target(
    ctx: &mut HandlerContext<'_>,
    props_index: usize,
    hwnd_index: usize,
    out_index: usize,
) -> Result<WinApiHandlerResult> {
    let props = ptr_arg(ctx, props_index)?;
    let hwnd_props = ptr_arg(ctx, hwnd_index)?;
    let out = ptr_arg(ctx, out_index)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let (dpi_x, dpi_y) = read_target_dpi(ctx, props)?;
    let hwnd = if hwnd_props == 0 {
        0
    } else {
        crate::guest_memory::read_u64(&mut *ctx.engine, hwnd_props)?
    };
    let size = if hwnd_props == 0 {
        (0, 0)
    } else {
        let width = read_u32(&mut *ctx.engine, hwnd_props.saturating_add(8))?;
        let height = read_u32(&mut *ctx.engine, hwnd_props.saturating_add(12))?;
        (width, height)
    };
    let record = RenderTargetRecord::hwnd(hwnd, size.0, size.1, dpi_x, dpi_y);
    let iface = record.iface();
    let address = alloc_object(ctx, iface, D2DObject::RenderTarget(Box::new(record)))?;
    write_object_out(ctx, out, address)
}

/// `CreateDCRenderTarget(this, renderTargetProperties, dcRenderTarget)`.
fn create_dc_render_target(
    ctx: &mut HandlerContext<'_>,
    props_index: usize,
    out_index: usize,
) -> Result<WinApiHandlerResult> {
    let props = ptr_arg(ctx, props_index)?;
    let out = ptr_arg(ctx, out_index)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let (dpi_x, dpi_y) = read_target_dpi(ctx, props)?;
    let record = RenderTargetRecord::dc(dpi_x, dpi_y);
    let iface = record.iface();
    let address = alloc_object(ctx, iface, D2DObject::RenderTarget(Box::new(record)))?;
    write_object_out(ctx, out, address)
}

/// `CreateDxgiSurfaceRenderTarget(this, dxgiSurface, renderTargetProperties,
/// dxgiSurfaceRenderTarget)`.
///
/// The surface decides the target: its width, its height and its pixel layout
/// come from the surface's own description, and `EndDraw` hands the frame back
/// to the buffer the surface is. A swap chain back buffer therefore shows what
/// Direct2D drew at the next `Present`.
fn create_dxgi_surface_render_target(
    ctx: &mut HandlerContext<'_>,
    surface_index: usize,
    props_index: usize,
    out_index: usize,
) -> Result<WinApiHandlerResult> {
    let surface = ptr_arg(ctx, surface_index)?;
    let props = ptr_arg(ctx, props_index)?;
    let out = ptr_arg(ctx, out_index)?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, out, 0)?;
    let Some(record) = ctx.state.dxgi().surface(surface) else {
        // Not a surface WIE handed out: there is nothing to draw into, and
        // guessing a size would hand the guest a target over no memory.
        return ctx.finish(E_INVALIDARG);
    };
    // Direct2D draws premultiplied 8-bit colour and nothing else; a 10-bit or
    // depth surface is refused the way the real factory refuses it.
    if !super::render_target::drawable_surface_format(record.format) {
        return ctx.finish(D2DERR_UNSUPPORTED_PIXEL_FORMAT);
    }
    if record.width == 0 || record.height == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let (dpi_x, dpi_y) = read_target_dpi(ctx, props)?;
    let link = SurfaceLink {
        surface,
        chain: record.chain,
        buffer: record.buffer,
    };
    let target = RenderTargetRecord::dxgi_surface(link, record.width, record.height, dpi_x, dpi_y);
    let iface = target.iface();
    let address = alloc_object(ctx, iface, D2DObject::RenderTarget(Box::new(target)))?;
    write_object_out(ctx, out, address)
}

/// A rectangle from two `f32` pairs, for the call sites that read a size rather
/// than a rect.
#[allow(dead_code)]
pub(crate) fn rect_from_size(origin: Point, width: f32, height: f32) -> Rect {
    Rect {
        left: origin.x,
        top: origin.y,
        right: origin.x + width,
        bottom: origin.y + height,
    }
}

/// The matrix a `D2D1_MATRIX_3X2_F*` argument holds, or the identity when the
/// pointer is null.
#[allow(dead_code)]
pub(crate) fn optional_matrix(ctx: &mut HandlerContext<'_>, index: usize) -> Result<Matrix> {
    let address = ptr_arg(ctx, index)?;
    if address == 0 {
        Ok(Matrix::IDENTITY)
    } else {
        read_matrix(&mut *ctx.engine, address)
    }
}

/// `ID2D1Device`'s slot count is asserted against the table in `mod.rs`; this
/// keeps the constant referenced from the module that owns the interface.
const _: () = assert!(DEVICE_SLOTS == 8);
