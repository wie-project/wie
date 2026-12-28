//! Render targets: the pixel buffer, the draw list, the clip and layer stacks,
//! and `BeginDraw`/`EndDraw` publishing through [`crate::present`].
//!
//! ## Deferred drawing
//!
//! A draw records a [`DrawOp`] — a device-space triangle list plus a resolved
//! paint — instead of touching pixels. `EndDraw` replays the list through the
//! GPU when a Metal device exists and through the CPU rasterizer otherwise, so
//! both paths see the same geometry and the same paints, and a layer's opacity
//! is applied when `PopLayer` arrives rather than guessed at `PushLayer` time.
//!
//! ## Coordinates
//!
//! A geometry is in DIPs; the target's transform maps DIPs to device pixels and
//! the DPI scales DIPs to pixels a second time (`pixels = dip * dpi / 96`). Both
//! happen before tessellation, so a band height is already in pixels.
//!
//! ## What a guest cannot see
//!
//! `EndDraw` reports `S_OK`. A target that lost its surface would report
//! `D2DERR_RECREATE_TARGET`; every surface here is host memory the emulator
//! owns, so it cannot be lost.

use std::sync::Arc;

use anyhow::Result;
use wie_cpu::CpuEngine;

use crate::{HandlerContext, WinApiHandlerResult};

use super::brush::create_bitmap;
use super::gpu_backend::{self, DrawOp, GpuTarget, Paint};
use super::target_res::{
    create_bitmap_brush_slot, create_bitmap_slot, create_linear_brush_slot,
    create_radial_brush_slot, create_solid_brush_slot, create_stop_collection_slot, dispatch_misc,
    push_clip, push_layer,
};
use super::wic::WicFormat;
use super::{
    D2DERR_WRONG_STATE, D2DObject, E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER,
    IFACE_BITMAP_RENDER_TARGET, IFACE_DC_RENDER_TARGET, IFACE_DEVICE_CONTEXT,
    IFACE_DXGI_SURFACE_RENDER_TARGET, IFACE_HWND_RENDER_TARGET, IFACE_RENDER_TARGET, Matrix, S_OK,
    f32_arg, matrix_arg, ptr_arg, read_color, slots, u32_arg, write_f32s, write_matrix,
};
use crate::guest_memory::write_u64;

/// The DPI a DIP is one pixel at.
pub(crate) const DIP_BASELINE_DPI: f32 = 96.0;

/// `DXGI_FORMAT_R8G8B8A8_UNORM` — the other pixel layout a DXGI surface a
/// guest renders into can have.
const DXGI_FORMAT_R8G8B8A8_UNORM: u32 = 28;

/// Whether Direct2D can draw into a surface of `format`: the two 8-bit
/// premultiplied layouts `CreateDxgiSurfaceRenderTarget` accepts.
#[must_use]
pub(crate) fn drawable_surface_format(format: u32) -> bool {
    matches!(
        format,
        super::brush::DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM
    )
}

/// Where a DXGI-surface target's frame goes: the surface it was created over.
///
/// The mapped block and the pixel format are read off the live surface record at
/// `EndDraw`, not captured here: a guest that `Map`s the surface after creating
/// the target still gets its frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SurfaceLink {
    /// The `IDXGISurface` object the target draws into.
    pub(crate) surface: u64,
    /// The swap chain the surface is a back buffer of, or 0 for a surface that
    /// never came from one.
    pub(crate) chain: u64,
    /// Which of the chain's back buffers the surface is.
    pub(crate) buffer: u32,
}

/// What a render target is bound to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetKind {
    /// An `HWND` target: `EndDraw` publishes the pixels through `present`.
    Hwnd(u64),
    /// A device-context target bound to a guest DC by `BindDC`.
    Dc(u64),
    /// An offscreen bitmap target.
    Bitmap,
    /// A target bound to a DXGI surface: `EndDraw` hands the frame back to the
    /// surface's chain, which the next `Present` publishes.
    DxgiSurface(SurfaceLink),
    /// A guest `IWICBitmap`: `EndDraw` copies the pixels into it through its own
    /// COM vtable, which is guest code (see [`super::wic`]).
    Wic {
        /// Guest `IWICBitmap *` this target holds a reference on.
        bitmap: u64,
        /// The bitmap's pixel format, which decides the byte layout of the copy.
        format: WicFormat,
    },
    /// A `ID2D1DeviceContext`, whose target `SetTarget` names.
    DeviceContext,
}

/// `ID2D1Layer`.
#[derive(Debug, Clone, Default)]
pub(crate) struct LayerRecord {
    /// Pixel size the guest asked for, or `(0, 0)` for "the target's size".
    pub(crate) width: u32,
    pub(crate) height: u32,
}

/// One open layer: the draws collected inside it and the opacity to composite
/// them with.
pub(crate) struct LayerFrame {
    pub(crate) ops: Vec<DrawOp>,
    pub(crate) opacity: f32,
}

/// One render target: its pixels, its state and its deferred draw list.
pub(crate) struct RenderTargetRecord {
    iface: u16,
    pub(crate) factory: u64,
    pub(crate) kind: TargetKind,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) dpi_x: f32,
    pub(crate) dpi_y: f32,
    pub(crate) transform: Matrix,
    antialias: u32,
    text_antialias: u32,
    /// Premultiplied `0xAARRGGBB` pixels, `width * height` of them.
    pixels: Vec<u32>,
    /// The draw list `EndDraw` replays.
    pub(crate) ops: Vec<DrawOp>,
    /// Layers, innermost last.
    pub(crate) layers: Vec<LayerFrame>,
    /// Axis-aligned clips in device pixels, innermost last.
    pub(crate) clips: Vec<(i32, i32, i32, i32)>,
    /// `BeginDraw` was called and `EndDraw` has not.
    in_draw: bool,
    /// The GPU surface, created on the first flush of a target that draws.
    gpu: Option<GpuTarget>,
    /// The bitmap a `ID2D1BitmapRenderTarget` exposes.
    pub(crate) bitmap_object: u64,
    /// The image a device context draws through `SetTarget`.
    pub(crate) target_image: u64,
}

impl std::fmt::Debug for RenderTargetRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenderTargetRecord")
            .field("iface", &format_args!("{:#06x}", self.iface))
            .field("kind", &self.kind)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("ops", &self.ops.len())
            .field("in_draw", &self.in_draw)
            .finish_non_exhaustive()
    }
}

impl RenderTargetRecord {
    /// An `HWND` render target of `width`×`height` pixels.
    #[must_use]
    pub(crate) fn hwnd(hwnd: u64, width: u32, height: u32, dpi_x: f32, dpi_y: f32) -> Self {
        Self::with(TargetKind::Hwnd(hwnd), width, height, dpi_x, dpi_y)
            .with_iface(IFACE_HWND_RENDER_TARGET)
    }

    /// A DC render target, whose surface `BindDC` supplies.
    #[must_use]
    pub(crate) fn dc(dpi_x: f32, dpi_y: f32) -> Self {
        Self::with(TargetKind::Dc(0), 0, 0, dpi_x, dpi_y).with_iface(IFACE_DC_RENDER_TARGET)
    }

    /// A render target over a DXGI surface, sized from the surface's own
    /// description.
    #[must_use]
    pub(crate) fn dxgi_surface(
        link: SurfaceLink,
        width: u32,
        height: u32,
        dpi_x: f32,
        dpi_y: f32,
    ) -> Self {
        Self::with(TargetKind::DxgiSurface(link), width, height, dpi_x, dpi_y)
            .with_iface(IFACE_DXGI_SURFACE_RENDER_TARGET)
    }

    /// An offscreen bitmap render target.
    #[must_use]
    pub(crate) fn bitmap(width: u32, height: u32, dpi_x: f32, dpi_y: f32) -> Self {
        Self::with(TargetKind::Bitmap, width, height, dpi_x, dpi_y)
            .with_iface(IFACE_BITMAP_RENDER_TARGET)
    }

    /// A `IWICBitmap` target of `width`×`height` pixels in `format`.
    #[must_use]
    pub(crate) fn wic(
        bitmap: u64,
        format: WicFormat,
        width: u32,
        height: u32,
        dpi_x: f32,
        dpi_y: f32,
    ) -> Self {
        // A WIC target answers `ID2D1RenderTarget` and nothing wider: Direct2D
        // has no separate WIC-render-target interface.
        Self::with(
            TargetKind::Wic { bitmap, format },
            width,
            height,
            dpi_x,
            dpi_y,
        )
    }

    /// A device context, whose target `SetTarget` supplies.
    #[must_use]
    pub(crate) fn device_context(width: u32, height: u32) -> Self {
        Self::with(
            TargetKind::DeviceContext,
            width,
            height,
            DIP_BASELINE_DPI,
            DIP_BASELINE_DPI,
        )
        .with_iface(IFACE_DEVICE_CONTEXT)
    }

    fn with(kind: TargetKind, width: u32, height: u32, dpi_x: f32, dpi_y: f32) -> Self {
        let dpi_x = if dpi_x.is_finite() && dpi_x > 0.0 {
            dpi_x
        } else {
            DIP_BASELINE_DPI
        };
        let dpi_y = if dpi_y.is_finite() && dpi_y > 0.0 {
            dpi_y
        } else {
            DIP_BASELINE_DPI
        };
        Self {
            iface: IFACE_RENDER_TARGET,
            factory: 0,
            kind,
            width,
            height,
            dpi_x,
            dpi_y,
            transform: Matrix::IDENTITY,
            antialias: 0,
            text_antialias: 0,
            // A new target starts transparent, which is what a real
            // `CreateHwndRenderTarget` leaves until the guest clears it.
            pixels: vec![0; (width as usize).saturating_mul(height as usize)],
            ops: Vec::new(),
            layers: Vec::new(),
            clips: Vec::new(),
            in_draw: false,
            gpu: None,
            bitmap_object: 0,
            target_image: 0,
        }
    }

    fn with_iface(mut self, iface: u16) -> Self {
        self.iface = iface;
        self
    }

    /// The interface id this target answers for.
    #[must_use]
    pub(crate) fn iface(&self) -> u16 {
        self.iface
    }

    /// Pixel width.
    #[must_use]
    pub(crate) fn width(&self) -> u32 {
        self.width
    }

    /// Pixel height.
    #[must_use]
    pub(crate) fn height(&self) -> u32 {
        self.height
    }

    /// The guest `IWICBitmap` this target draws into, or `0` for every other
    /// kind of target.
    #[must_use]
    pub(crate) fn wic_bitmap(&self) -> u64 {
        match self.kind {
            TargetKind::Wic { bitmap, .. } => bitmap,
            _ => 0,
        }
    }

    /// The WIC pixel format, when this is a WIC target.
    #[must_use]
    pub(crate) fn wic_format(&self) -> Option<WicFormat> {
        match self.kind {
            TargetKind::Wic { format, .. } => Some(format),
            _ => None,
        }
    }

    /// The target's antialias mode.
    #[must_use]
    pub(crate) fn antialias(&self) -> u32 {
        self.antialias
    }

    /// The target's text antialias mode.
    #[must_use]
    pub(crate) fn text_antialias(&self) -> u32 {
        self.text_antialias
    }

    /// The pixels, for the tests that assert on what a draw landed.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn pixels(&self) -> &[u32] {
        &self.pixels
    }

    /// The pixel at `(x, y)`, or `None` outside the target.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn pixel(&self, x: u32, y: u32) -> Option<u32> {
        if x >= self.width || y >= self.height {
            return None;
        }
        self.pixels
            .get(
                (y as usize)
                    .saturating_mul(self.width as usize)
                    .saturating_add(x as usize),
            )
            .copied()
    }

    /// A copy of the current pixels — what `CopyFromRenderTarget` reads.
    #[must_use]
    pub(crate) fn pixel_snapshot(&self) -> Vec<u32> {
        self.pixels.clone()
    }

    /// Replace the pixels wholesale, which is how a bitmap render target's
    /// `GetBitmap` is kept current.
    #[allow(dead_code)]
    pub(crate) fn set_pixels(&mut self, pixels: Vec<u32>, width: u32, height: u32) {
        self.pixels = pixels;
        self.width = width;
        self.height = height;
    }

    /// Resize the target, discarding pixels that no longer fit.
    pub(crate) fn resize(&mut self, width: u32, height: u32) {
        if width == self.width && height == self.height {
            return;
        }
        self.width = width;
        self.height = height;
        self.pixels = vec![0; (width as usize).saturating_mul(height as usize)];
        self.ops.clear();
        self.clips.clear();
        self.layers.clear();
        self.gpu = None;
    }

    /// Mark `BeginDraw`/`EndDraw` state.
    pub(crate) fn set_in_draw(&mut self, in_draw: bool) {
        self.in_draw = in_draw;
    }

    /// Whether a draw is currently open.
    #[must_use]
    pub(crate) fn in_draw(&self) -> bool {
        self.in_draw
    }

    /// Set the antialias modes.
    pub(crate) fn set_antialias(&mut self, antialias: u32, text: u32) {
        self.antialias = antialias;
        self.text_antialias = text;
    }

    /// The device-space transform: the guest's world transform followed by the
    /// DPI scale, which is the order Direct2D composes them in.
    #[must_use]
    pub(crate) fn device_transform(&self) -> Matrix {
        let scale_x = self.dpi_x / DIP_BASELINE_DPI;
        let scale_y = self.dpi_y / DIP_BASELINE_DPI;
        self.transform
            .mul(Matrix([scale_x, 0.0, 0.0, scale_y, 0.0, 0.0]))
    }

    /// Replace every pixel with `color`.
    pub(crate) fn fill(&mut self, color: u32) {
        self.pixels.fill(color);
        self.ops.clear();
    }

    /// Record `triangles` painted with `paint`, inside the innermost layer when
    /// one is open.
    pub(crate) fn push_draw(&mut self, triangles: Vec<[super::Point; 3]>, paint: Paint) {
        if triangles.is_empty() {
            return;
        }
        let op = DrawOp {
            triangles,
            paint,
            clip: self.clips.last().copied(),
        };
        match self.layers.last_mut() {
            Some(layer) => layer.ops.push(op),
            None => self.ops.push(op),
        }
    }

    /// Replay the draw list: GPU first, CPU as the answer when the GPU is
    /// absent or refuses.
    pub(crate) fn flush(&mut self) {
        if self.ops.is_empty() || self.width == 0 || self.height == 0 {
            return;
        }
        let ops = std::mem::take(&mut self.ops);
        if self.gpu.is_none() {
            self.gpu = GpuTarget::new(self.width, self.height);
        }
        if let Some(gpu) = &self.gpu {
            let mut pixels = std::mem::take(&mut self.pixels);
            match gpu.render(&mut pixels, &ops) {
                Ok(()) => {
                    self.pixels = pixels;
                    return;
                }
                Err(error) => {
                    tracing::warn!(
                        target: "wiegui",
                        %error,
                        "d2d1: the GPU draw failed, using the CPU rasterizer"
                    );
                    self.pixels = pixels;
                }
            }
            // The surface is unusable; drop it so the next frame does not pay
            // the same failure again.
            self.gpu = None;
        }
        gpu_backend::rasterize(&mut self.pixels, self.width, self.height, &ops);
    }

    /// Composite `layer`'s draws into the target with its opacity.
    pub(crate) fn composite_layer(&mut self, layer: LayerFrame) {
        if layer.ops.is_empty() {
            return;
        }
        let opacity = if layer.opacity.is_nan() {
            1.0
        } else {
            layer.opacity.clamp(0.0, 1.0)
        };
        if opacity <= 0.0 {
            return;
        }
        // The layer gets its own buffer and is composited once — that is what a
        // layer is for (group opacity, not per-draw opacity).
        let mut scratch = vec![0_u32; (self.width as usize).saturating_mul(self.height as usize)];
        gpu_backend::rasterize(&mut scratch, self.width, self.height, &layer.ops);
        let scale = (opacity * 255.0).round() as u8;
        for (index, source) in scratch.iter().enumerate() {
            if *source == 0 {
                continue;
            }
            let source = gpu_backend::modulate(*source, scale);
            if let Some(slot) = self.pixels.get_mut(index) {
                *slot = gpu_backend::over(source, *slot);
            }
        }
    }
}

/// Publish a finished `HWND` frame into the window's present surface.
///
/// A free function rather than a [`RenderTargetRecord`] method: publishing takes
/// the present state, which the object table that owns the record is also behind,
/// so the target's pixels are copied out first and the borrow never overlaps.
fn publish_hwnd(
    state: &mut crate::WinApiState,
    hwnd: u64,
    width: u32,
    height: u32,
    pixels: &[u32],
) {
    if hwnd == 0 || width == 0 || height == 0 {
        return;
    }
    let window = crate::handles::Hwnd::from(hwnd);
    // A child shows on the surface of the window it is inside of.
    let has_parent = crate::user32::find_window(state, hwnd)
        .is_some_and(|window| window.parent_handle.as_u64() != 0);
    if has_parent {
        if let Some(target) = crate::gdi32::resolve_drawn_window(state, hwnd) {
            let rows: Vec<Vec<u32>> = pixels
                .chunks(width as usize)
                .map(|row| {
                    row.iter()
                        .map(|&pixel| gpu_backend::flatten_to_rgb(pixel, 0))
                        .collect()
                })
                .collect();
            crate::gdi32::canvas::put_on_window(state, &target, (0, 0), &rows);
        }
        return;
    }
    let present = state.present();
    present.ensure_surface(window, width, height);
    if let Some(surface) = present.surfaces.get_mut(&window) {
        let stride = surface.stride as usize;
        let surface_width = surface.width as usize;
        let surface_height = surface.height as usize;
        for y in 0..(height as usize).min(surface_height) {
            for x in 0..(width as usize).min(surface_width) {
                let source = pixels
                    .get(y.saturating_mul(width as usize).saturating_add(x))
                    .copied()
                    .unwrap_or(0);
                let index = y.saturating_mul(stride).saturating_add(x);
                if let Some(slot) = surface.pixels.get_mut(index) {
                    // `present` carries `0RGB`; the host presenter clears with the
                    // window's own background colour, so the alpha is flattened
                    // onto black here and the RGB is what survives.
                    *slot = gpu_backend::flatten_to_rgb(source, 0);
                }
            }
        }
    }
    let present = state.present();
    present.mark_dirty(
        window,
        crate::gdi32::IRect {
            left: 0,
            top: 0,
            right: i32::try_from(width).unwrap_or(0),
            bottom: i32::try_from(height).unwrap_or(0),
        },
    );
    present.publish_deferred(window);
}

// ── slot dispatch ──────────────────────────────────────────────────────────

/// Dispatch a render-target slot.
pub(crate) fn dispatch(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    this: u64,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if slot >= super::RENDER_TARGET_SLOTS {
        return dispatch_derived(ctx, iface, this, slot);
    }
    match slot {
        // 3: GetFactory(this, factory)
        slots::GET_FACTORY => {
            let out = ptr_arg(ctx, 1)?;
            let factory = ctx
                .state
                .d2d1()
                .render_target(this)
                .map_or(0, |rt| rt.factory);
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u64(&mut *ctx.engine, out, factory)?;
            ctx.finish(S_OK)
        }
        // 4: CreateBitmap(size, srcData, pitch, properties, bitmap)
        4 => create_bitmap_slot(ctx, this, IFACE_RENDER_TARGET),
        // 5: CreateBitmapFromWicBitmap, 6: CreateSharedBitmap — no WIC lane.
        5 | 6 => ctx.finish(E_NOTIMPL),
        // 7: CreateBitmapBrush(bitmap, bitmapBrushProperties, brushProperties, out)
        7 => create_bitmap_brush_slot(ctx, this),
        slots::CREATE_SOLID_COLOR_BRUSH => create_solid_brush_slot(ctx, this),
        slots::CREATE_GRADIENT_STOP_COLLECTION => create_stop_collection_slot(ctx, this),
        slots::CREATE_LINEAR_GRADIENT_BRUSH => create_linear_brush_slot(ctx, this),
        slots::CREATE_RADIAL_GRADIENT_BRUSH => create_radial_brush_slot(ctx, this),
        // 12: CreateCompatibleRenderTarget, 13: CreateLayer, 14: CreateMesh,
        // 55: GetMaximumBitmapSize
        12 | 13 | 14 | slots::GET_MAXIMUM_BITMAP_SIZE => dispatch_misc(ctx, this, slot),
        slots::DRAW_LINE => super::draw::draw_line(ctx, this),
        slots::DRAW_RECTANGLE => super::draw::draw_rectangle(ctx, this, false),
        slots::FILL_RECTANGLE => super::draw::draw_rectangle(ctx, this, true),
        slots::DRAW_ROUNDED_RECTANGLE => super::draw::draw_rounded(ctx, this, false),
        slots::FILL_ROUNDED_RECTANGLE => super::draw::draw_rounded(ctx, this, true),
        slots::DRAW_ELLIPSE => super::draw::draw_ellipse(ctx, this, false),
        slots::FILL_ELLIPSE => super::draw::draw_ellipse(ctx, this, true),
        slots::DRAW_GEOMETRY => super::draw::draw_geometry(ctx, this, false),
        slots::FILL_GEOMETRY => super::draw::draw_geometry(ctx, this, true),
        // 24: FillMesh(this, mesh, brush)
        24 => super::mesh::fill_mesh(ctx, this),
        // 25: FillOpacityMask
        25 => ctx.finish(E_NOTIMPL),
        slots::DRAW_BITMAP => super::draw::draw_bitmap(ctx, this),
        slots::DRAW_TEXT => super::text::draw_text(ctx, this),
        slots::DRAW_TEXT_LAYOUT => super::text::draw_text_layout(ctx, this),
        slots::DRAW_GLYPH_RUN => super::text::draw_glyph_run(ctx, this, 3),
        slots::SET_TRANSFORM => {
            let matrix = matrix_arg(ctx, 1)?;
            if let Some(target) = ctx.state.d2d1().render_target_mut(this) {
                target.transform = matrix;
            }
            ctx.finish(S_OK)
        }
        slots::GET_TRANSFORM => {
            let out = ptr_arg(ctx, 1)?;
            let matrix = ctx
                .state
                .d2d1()
                .render_target(this)
                .map_or(Matrix::IDENTITY, |rt| rt.transform);
            write_matrix(&mut *ctx.engine, out, matrix)?;
            ctx.finish(S_OK)
        }
        // 32/34: SetAntialiasMode / SetTextAntialiasMode
        32 | 34 => {
            let mode = u32_arg(ctx, 1)?;
            if let Some(target) = ctx.state.d2d1().render_target_mut(this) {
                let antialias = target.antialias();
                let text = target.text_antialias();
                if slot == 32 {
                    target.set_antialias(mode, text);
                } else {
                    target.set_antialias(antialias, mode);
                }
            }
            ctx.finish(S_OK)
        }
        // 33/35: GetAntialiasMode / GetTextAntialiasMode
        33 | 35 => {
            let mode = ctx.state.d2d1().render_target(this).map_or(0, |rt| {
                if slot == 33 {
                    rt.antialias()
                } else {
                    rt.text_antialias()
                }
            });
            ctx.finish(u64::from(mode))
        }
        // 36: SetTextRenderingParams — accepted, and the target's own text
        // options are what actually reach the renderer.
        36 => ctx.finish(S_OK),
        // 37: GetTextRenderingParams(this, params)
        37 => {
            let out = ptr_arg(ctx, 1)?;
            if out != 0 {
                write_u64(&mut *ctx.engine, out, 0)?;
            }
            ctx.finish(S_OK)
        }
        // 38: SetTags, 39: GetTags
        38 => ctx.finish(S_OK),
        39 => {
            let first = ptr_arg(ctx, 1)?;
            let second = ptr_arg(ctx, 2)?;
            if first != 0 {
                write_u64(&mut *ctx.engine, first, 0)?;
            }
            if second != 0 {
                write_u64(&mut *ctx.engine, second, 0)?;
            }
            ctx.finish(S_OK)
        }
        slots::PUSH_LAYER => push_layer(ctx, this),
        slots::POP_LAYER => {
            let frame = ctx
                .state
                .d2d1()
                .render_target_mut(this)
                .and_then(|target| target.layers.pop());
            if let (Some(frame), Some(target)) = (frame, ctx.state.d2d1().render_target_mut(this)) {
                target.composite_layer(frame);
            }
            ctx.finish(S_OK)
        }
        // 42: Flush, 43/44: Save/RestoreDrawingState
        42 => {
            if let Some(target) = ctx.state.d2d1().render_target_mut(this) {
                target.flush();
            }
            ctx.finish(S_OK)
        }
        43 | 44 => ctx.finish(S_OK),
        slots::PUSH_AXIS_ALIGNED_CLIP => push_clip(ctx, this),
        slots::POP_AXIS_ALIGNED_CLIP => {
            if let Some(target) = ctx.state.d2d1().render_target_mut(this) {
                target.clips.pop();
            }
            ctx.finish(S_OK)
        }
        slots::CLEAR => clear(ctx, this),
        slots::BEGIN_DRAW => {
            if let Some(target) = ctx.state.d2d1().render_target_mut(this) {
                target.set_in_draw(true);
            }
            ctx.finish(S_OK)
        }
        slots::END_DRAW => end_draw(ctx, this),
        slots::GET_PIXEL_FORMAT => {
            let out = ptr_arg(ctx, 1)?;
            crate::guest_memory::write_u32(
                &mut *ctx.engine,
                out,
                super::brush::DXGI_FORMAT_B8G8R8A8_UNORM,
            )?;
            // A WIC target reports the alpha mode its bitmap's pixel format
            // implies: a `32bppBGR` bitmap is opaque, everything else is
            // premultiplied.
            let alpha_mode = ctx
                .state
                .d2d1()
                .render_target(this)
                .and_then(RenderTargetRecord::wic_format)
                .map_or(
                    super::brush::ALPHA_MODE_PREMULTIPLIED,
                    WicFormat::alpha_mode,
                );
            crate::guest_memory::write_u32(&mut *ctx.engine, out.saturating_add(4), alpha_mode)?;
            ctx.finish(out)
        }
        slots::SET_DPI => {
            let dpi_x = f32_arg(ctx, 1)?;
            let dpi_y = f32_arg(ctx, 2)?;
            if let Some(target) = ctx.state.d2d1().render_target_mut(this) {
                if dpi_x.is_finite() && dpi_x > 0.0 {
                    target.dpi_x = dpi_x;
                }
                if dpi_y.is_finite() && dpi_y > 0.0 {
                    target.dpi_y = dpi_y;
                }
            }
            ctx.finish(S_OK)
        }
        slots::GET_DPI => {
            let x_out = ptr_arg(ctx, 1)?;
            let y_out = ptr_arg(ctx, 2)?;
            let (dpi_x, dpi_y) = ctx
                .state
                .d2d1()
                .render_target(this)
                .map_or((DIP_BASELINE_DPI, DIP_BASELINE_DPI), |rt| {
                    (rt.dpi_x, rt.dpi_y)
                });
            write_f32s(&mut *ctx.engine, x_out, &[dpi_x])?;
            write_f32s(&mut *ctx.engine, y_out, &[dpi_y])?;
            ctx.finish(S_OK)
        }
        slots::GET_SIZE => {
            let out = ptr_arg(ctx, 1)?;
            let (width, height) = ctx
                .state
                .d2d1()
                .render_target(this)
                .map_or((0.0, 0.0), |rt| {
                    (
                        rt.width as f32 * DIP_BASELINE_DPI / rt.dpi_x,
                        rt.height as f32 * DIP_BASELINE_DPI / rt.dpi_y,
                    )
                });
            write_f32s(&mut *ctx.engine, out, &[width, height])?;
            ctx.finish(out)
        }
        slots::GET_PIXEL_SIZE => {
            let out = ptr_arg(ctx, 1)?;
            let (width, height) = ctx
                .state
                .d2d1()
                .render_target(this)
                .map_or((0, 0), |rt| (rt.width(), rt.height()));
            crate::guest_memory::write_u32(&mut *ctx.engine, out, width)?;
            crate::guest_memory::write_u32(&mut *ctx.engine, out.saturating_add(4), height)?;
            ctx.finish(out)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// The slots the derived targets add: `Resize`/`GetHwnd`, `BindDC`,
/// `GetBitmap`, and the 1.1 surface on a device context.
fn dispatch_derived(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    this: u64,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    match (iface, slot) {
        // ID2D1HwndRenderTarget::CheckWindowState(this): never occluded.
        (IFACE_HWND_RENDER_TARGET, 57) => ctx.finish(0),
        // ID2D1HwndRenderTarget::Resize(this, const D2D1_SIZE_U *pixelSize)
        (IFACE_HWND_RENDER_TARGET, 58) => {
            let size = ptr_arg(ctx, 1)?;
            let width = crate::guest_memory::read_u32(&mut *ctx.engine, size)?;
            let height = crate::guest_memory::read_u32(&mut *ctx.engine, size.wrapping_add(4))?;
            if let Some(target) = ctx.state.d2d1().render_target_mut(this) {
                target.resize(width, height);
            }
            ctx.finish(S_OK)
        }
        // ID2D1HwndRenderTarget::GetHwnd(this)
        (IFACE_HWND_RENDER_TARGET, 59) => {
            let hwnd = match ctx.state.d2d1().render_target(this).map(|rt| rt.kind) {
                Some(TargetKind::Hwnd(hwnd)) => hwnd,
                _ => 0,
            };
            ctx.finish(hwnd)
        }
        // ID2D1DCRenderTarget::BindDC(this, hdc, pSubRect)
        (IFACE_DC_RENDER_TARGET, 57) => {
            let hdc = ptr_arg(ctx, 1)?;
            let rect = ptr_arg(ctx, 2)?;
            let (width, height) = if rect == 0 {
                (0, 0)
            } else {
                // A `RECT`, in pixels.
                let mut edges = [0_i32; 4];
                for (offset, edge) in (0_u64..).step_by(4).zip(&mut edges) {
                    let at = rect.wrapping_add(offset);
                    *edge = crate::guest_memory::read_u32(&mut *ctx.engine, at)?.cast_signed();
                }
                let [left, top, right, bottom] = edges;
                (right.abs_diff(left), bottom.abs_diff(top))
            };
            if let Some(target) = ctx.state.d2d1().render_target_mut(this) {
                target.kind = TargetKind::Dc(hdc);
                target.resize(width, height);
            }
            ctx.finish(S_OK)
        }
        // ID2D1BitmapRenderTarget::GetBitmap(this, bitmap)
        (IFACE_BITMAP_RENDER_TARGET, 57) => {
            let out = ptr_arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let existing = ctx
                .state
                .d2d1()
                .render_target(this)
                .map_or(0, |rt| rt.bitmap_object);
            let address = if existing != 0 {
                existing
            } else {
                let (width, height, pixels) = match ctx.state.d2d1().render_target(this) {
                    Some(rt) => (rt.width, rt.height, rt.pixel_snapshot()),
                    None => (0, 0, Vec::new()),
                };
                let factory = ctx
                    .state
                    .d2d1()
                    .render_target(this)
                    .map_or(0, |rt| rt.factory);
                create_bitmap(
                    ctx,
                    super::IFACE_BITMAP,
                    factory,
                    width,
                    height,
                    DIP_BASELINE_DPI,
                    DIP_BASELINE_DPI,
                    pixels,
                )?
            };
            if let Some(target) = ctx.state.d2d1().render_target_mut(this) {
                target.bitmap_object = address;
            }
            write_u64(&mut *ctx.engine, out, address)?;
            ctx.finish(if address == 0 { E_OUTOFMEMORY } else { S_OK })
        }
        // ID2D1DeviceContext::CreateEffect(this, effectId, effect)
        (IFACE_DEVICE_CONTEXT, 63) => super::effects::create_effect(ctx, this, 1, 2),
        // ID2D1DeviceContext::CreateBitmap1 — the 1.1 form, same layout.
        (IFACE_DEVICE_CONTEXT, 57) => create_bitmap_slot(ctx, this, super::IFACE_BITMAP1),
        // GetImageLocalBounds / GetImageWorldBounds
        (IFACE_DEVICE_CONTEXT, 70 | 71) => {
            let image = ptr_arg(ctx, 1)?;
            let out = ptr_arg(ctx, 2)?;
            let bounds = super::effects::image_bounds(ctx, image);
            super::write_rect(&mut *ctx.engine, out, bounds)?;
            ctx.finish(S_OK)
        }
        // GetDevice
        (IFACE_DEVICE_CONTEXT, 73) => {
            let out = ptr_arg(ctx, 1)?;
            if out != 0 {
                write_u64(&mut *ctx.engine, out, 0)?;
            }
            ctx.finish(S_OK)
        }
        // SetTarget / GetTarget
        (IFACE_DEVICE_CONTEXT, 74) => {
            let image = ptr_arg(ctx, 1)?;
            if let Some(target) = ctx.state.d2d1().render_target_mut(this) {
                target.target_image = image;
            }
            ctx.finish(S_OK)
        }
        (IFACE_DEVICE_CONTEXT, 75) => {
            let out = ptr_arg(ctx, 1)?;
            let image = ctx
                .state
                .d2d1()
                .render_target(this)
                .map_or(0, |rt| rt.target_image);
            if out != 0 {
                write_u64(&mut *ctx.engine, out, image)?;
            }
            ctx.finish(S_OK)
        }
        // DrawGlyphRun, with the run's description before the brush
        (IFACE_DEVICE_CONTEXT, 82) => super::text::draw_glyph_run(ctx, this, 4),
        // DrawImage
        (IFACE_DEVICE_CONTEXT, 83) => super::draw::draw_image(ctx, this),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `Clear(this, clearColor)`.
fn clear(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let address = ptr_arg(ctx, 1)?;
    let color = if address == 0 {
        super::Color::TRANSPARENT
    } else {
        read_color(&mut *ctx.engine, address)?
    };
    if let Some(target) = ctx.state.d2d1().render_target_mut(this) {
        target.fill(color.to_argb());
    }
    ctx.finish(S_OK)
}

/// `EndDraw(this, tag1, tag2)`: replay the list and publish.
fn end_draw(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    // A WIC target's pixels leave through guest calls into the bitmap, so its
    // `EndDraw` is a continuation; on the re-entries `this` comes from the frame.
    if let Some(target) = super::wic::end_draw_target(ctx, this)? {
        return super::wic::end_draw(ctx, target);
    }
    let Some(target) = ctx.state.d2d1().render_target_mut(this) else {
        return ctx.finish(E_INVALIDARG);
    };
    if !target.in_draw() {
        // Direct2D answers `D2DERR_WRONG_STATE` outside the pair, which is the
        // one case a guest reaches by mistake.
        return ctx.finish(D2DERR_WRONG_STATE);
    }
    target.set_in_draw(false);
    target.flush();
    // A bitmap render target keeps its `GetBitmap` object current: the object is
    // a snapshot, and a guest that draws again must see the new pixels.
    let bitmap_object = target.bitmap_object;
    if bitmap_object != 0 {
        let pixels = target.pixel_snapshot();
        let (width, height) = (target.width, target.height);
        if let Some(D2DObject::Bitmap(record)) = ctx.state.d2d1().get_mut(bitmap_object) {
            record.pixels = Arc::new(pixels);
            record.width = width;
            record.height = height;
        }
    }
    // Publishing takes the present state, so the target's pixels are copied out
    // first and the object-table borrow ends before the present lane is touched.
    let frame = ctx
        .state
        .d2d1()
        .render_target(this)
        .map(|rt| (rt.kind, rt.width, rt.height, rt.pixel_snapshot()));
    if let Some((kind, width, height, pixels)) = frame {
        match kind {
            TargetKind::Hwnd(hwnd) if hwnd != 0 => {
                publish_hwnd(ctx.state, hwnd, width, height, &pixels);
            }
            TargetKind::DxgiSurface(link) => {
                publish_dxgi_surface(&mut *ctx.engine, ctx.state, link, width, height, &pixels);
            }
            _ => {}
        }
    }
    ctx.finish(S_OK)
}

/// Hand a finished DXGI-surface frame to the surface it was drawn into.
///
/// Two destinations, both of them real: a guest that `Map`ped the surface gets
/// the pixels in its own block, and the swap chain's render target takes the
/// same texels so the next `Present` publishes them. A host with no Metal
/// device has no chain target to fill, and keeps the first alone.
fn publish_dxgi_surface(
    engine: &mut dyn CpuEngine,
    state: &mut crate::WinApiState,
    link: SurfaceLink,
    width: u32,
    height: u32,
    pixels: &[u32],
) {
    if width == 0 || height == 0 {
        return;
    }
    // A surface the guest has `Map`ped is a CPU mirror of the frame; one it has
    // not is only reachable through the chain's target.
    if let Some(record) = state.dxgi().surface(link.surface)
        && record.bits != 0
    {
        let mut bytes = Vec::with_capacity(pixels.len().saturating_mul(4));
        for pixel in pixels {
            bytes.extend_from_slice(&surface_texel(*pixel, record.format));
        }
        if let Err(error) = crate::guest_memory::write_bytes(engine, record.bits, &bytes) {
            tracing::warn!(
                target: "wiegui",
                %error,
                "d2d1: the DXGI surface's mapped block refused the frame"
            );
        }
    }
    if link.chain == 0 {
        return;
    }
    let Some(target) = crate::dxgi::ensure_target(state, link.chain) else {
        return;
    };
    if let Err(error) = target.upload(usize::try_from(link.buffer).unwrap_or(0), pixels) {
        tracing::warn!(
            target: "wiegui",
            %error,
            "d2d1: the swap chain's render target refused the frame"
        );
    }
}

/// One premultiplied `0xAARRGGBB` pixel as the bytes a surface of `format`
/// holds.
///
/// `B8G8R8A8` is the word's own little-endian order; `R8G8B8A8` swaps the two
/// colour channels and keeps the alpha.
fn surface_texel(pixel: u32, format: u32) -> [u8; 4] {
    let [alpha, red, green, blue] = pixel.to_be_bytes();
    if format == DXGI_FORMAT_R8G8B8A8_UNORM {
        [red, green, blue, alpha]
    } else {
        [blue, green, red, alpha]
    }
}
