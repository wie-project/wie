//! `ID2D1Mesh`, its `ID2D1TessellationSink`, and `ID2D1Multithread`.
//!
//! A mesh is a device-independent triangle list a guest fills once and draws any
//! number of times: `Open` hands back a tessellation sink, `AddTriangles`
//! appends, `Close` seals it, and `ID2D1RenderTarget::FillMesh` composites the
//! whole list with one paint. Storing triangles instead of re-tessellating a
//! geometry per frame is the reason the interface exists.
//!
//! `ID2D1Multithread` is the process-wide guard a guest queries for off the
//! factory. WIE runs every call under the engine's own lock, so the interface
//! reports the guard as held and its `Enter`/`Leave` are the balanced no-ops the
//! recursive mutex would be.

use anyhow::Result;

use crate::{HandlerContext, WinApiHandlerResult};

use super::draw::{BAND_HEIGHT, paint_for};
use super::geometry::geometry_path;
use super::path::{PathData, flatten_path};
use super::tessellate::fill_span_triangles;
use super::{
    D2DObject, E_INVALIDARG, E_OUTOFMEMORY, E_POINTER, IFACE_MESH, IFACE_MULTITHREAD,
    IFACE_TESSELLATION_SINK, Point, S_OK, alloc_object, f32_arg, matrix_arg, ptr_arg, read_point,
};

/// The triangles a mesh holds, in the target's DIP space.
#[derive(Debug, Clone, Default)]
pub(crate) struct MeshRecord {
    /// Triangles in `AddTriangles` order.
    pub(crate) triangles: Vec<[Point; 3]>,
    /// The open `Open`/`Close` pair: `AddTriangles` is only legal inside it.
    pub(crate) open: bool,
}

/// One open tessellation sink, which appends to the mesh that produced it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TessellationSinkRecord {
    /// The `ID2D1Mesh` this sink fills.
    pub(crate) mesh: u64,
}

/// `CreateMesh` — an empty, closed mesh.
pub(super) fn create_mesh(ctx: &mut HandlerContext<'_>, out: u64) -> Result<WinApiHandlerResult> {
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let address = alloc_object(
        ctx,
        IFACE_MESH,
        D2DObject::Mesh(MeshRecord::default()),
    )?;
    crate::guest_memory::write_u64(&mut *ctx.engine, out, address)?;
    ctx.finish(if address == 0 { E_OUTOFMEMORY } else { S_OK })
}

/// `ID2D1Mesh` (4 slots).
fn dispatch_mesh(ctx: &mut HandlerContext<'_>, this: u64, slot: u8) -> Result<WinApiHandlerResult> {
    match slot {
        // 3: Open(this, ID2D1TessellationSink **tessellationSink)
        3 => {
            let out = ptr_arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let sink = alloc_object(
                ctx,
                IFACE_TESSELLATION_SINK,
                D2DObject::TessellationSink(TessellationSinkRecord { mesh: this }),
            )?;
            if sink == 0 {
                return ctx.finish(E_OUTOFMEMORY);
            }
            if let Some(D2DObject::Mesh(mesh)) = ctx.state.d2d1().get_mut(this) {
                mesh.open = true;
            }
            crate::guest_memory::write_u64(&mut *ctx.engine, out, sink)?;
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_INVALIDARG),
    }
}

/// `ID2D1TessellationSink` (5 slots).
fn dispatch_sink(ctx: &mut HandlerContext<'_>, this: u64, slot: u8) -> Result<WinApiHandlerResult> {
    let mesh = match ctx.state.d2d1().get(this) {
        Some(D2DObject::TessellationSink(sink)) => sink.mesh,
        _ => return ctx.finish(E_INVALIDARG),
    };
    match slot {
        // 3: AddTriangles(this, const D2D1_TRIANGLE *triangles, UINT32 count)
        3 => {
            let address = ptr_arg(ctx, 1)?;
            let count = super::u32_arg(ctx, 2)?;
            if address == 0 && count != 0 {
                return ctx.finish(E_POINTER);
            }
            let mut triangles = Vec::with_capacity(usize::try_from(count).unwrap_or(0).min(4096));
            for index in 0..count {
                let base = address.saturating_add(u64::from(index).saturating_mul(24));
                if base == 0 {
                    break;
                }
                let a = read_point(&mut *ctx.engine, base)?;
                let b = read_point(&mut *ctx.engine, base.saturating_add(8))?;
                let c = read_point(&mut *ctx.engine, base.saturating_add(16))?;
                triangles.push([a, b, c]);
            }
            if let Some(D2DObject::Mesh(mesh)) = ctx.state.d2d1().get_mut(mesh) {
                mesh.triangles.extend(triangles);
            }
            ctx.finish(S_OK)
        }
        // 4: Close(this)
        4 => {
            if let Some(D2DObject::Mesh(mesh)) = ctx.state.d2d1().get_mut(mesh) {
                mesh.open = false;
            }
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_INVALIDARG),
    }
}

/// `ID2D1Multithread` (6 slots).
fn dispatch_multithread(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    match slot {
        // 3: GetMultithreadProtected(this, BOOL *multithreadProtected) — every
        // call already runs under the engine lock, so the guard is held.
        3 => {
            let out = ptr_arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            crate::guest_memory::write_u32(&mut *ctx.engine, out, 1)?;
            ctx.finish(S_OK)
        }
        // 4: Enter(this), 5: Leave(this) — the lock is recursive and already
        // held for the duration of the call.
        4 | 5 => ctx.finish(S_OK),
        _ => ctx.finish(E_INVALIDARG),
    }
}

/// Dispatch one vtable slot of the mesh, sink or multithread interfaces.
pub(super) fn dispatch(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    this: u64,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    match iface {
        IFACE_MESH => dispatch_mesh(ctx, this, slot),
        IFACE_TESSELLATION_SINK => dispatch_sink(ctx, this, slot),
        IFACE_MULTITHREAD => dispatch_multithread(ctx, slot),
        _ => ctx.finish(E_INVALIDARG),
    }
}

/// `ID2D1RenderTarget::FillMesh(this, mesh, brush)` — composite every triangle
/// of `mesh` with the paint `brush` resolves to.
pub(super) fn fill_mesh(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let mesh = ptr_arg(ctx, 1)?;
    let brush = ptr_arg(ctx, 2)?;
    let Some(target) = ctx.state.d2d1().render_target(this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let device = target.device_transform();
    let Some(paint) = paint_for(ctx, brush, &device) else {
        return ctx.finish(E_INVALIDARG);
    };
    let triangles = match ctx.state.d2d1().get(mesh) {
        Some(D2DObject::Mesh(mesh)) => mesh
            .triangles
            .iter()
            .map(|triangle| {
                [
                    triangle[0].transform(&device),
                    triangle[1].transform(&device),
                    triangle[2].transform(&device),
                ]
            })
            .collect(),
        _ => return ctx.finish(E_INVALIDARG),
    };
    if let Some(target) = ctx.state.d2d1().render_target_mut(this) {
        target.push_draw(triangles, paint);
    }
    ctx.finish(S_OK)
}

/// `ID2D1Geometry::Tessellate` — fill the geometry into a tessellation sink,
/// which must be one of WIE's mesh sinks (a guest-implemented sink would need a
/// recursive call into guest code).
pub(super) fn tessellate(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let world = matrix_arg(ctx, 1)?;
    let tolerance = f32_arg(ctx, 2)?;
    let sink = ptr_arg(ctx, 3)?;
    if sink == 0 {
        return ctx.finish(E_POINTER);
    }
    let Some(D2DObject::TessellationSink(sink)) = ctx.state.d2d1().get(sink) else {
        return ctx.finish(E_INVALIDARG);
    };
    let mesh = sink.mesh;
    let Some(path) = geometry_path(ctx, this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let triangles = fill_triangles(&path, &world, tolerance);
    if let Some(D2DObject::Mesh(mesh)) = ctx.state.d2d1().get_mut(mesh) {
        mesh.triangles.extend(triangles);
    }
    ctx.finish(S_OK)
}

/// The triangles a geometry covers in its own space after `world`.
#[must_use]
fn fill_triangles(path: &PathData, world: &super::Matrix, tolerance: f32) -> Vec<[Point; 3]> {
    let transformed = path.transformed(world);
    let contours = flatten_path(&transformed, tolerance);
    fill_span_triangles(&contours, transformed.fill_mode, BAND_HEIGHT)
}

/// `ID2D1Geometry::Simplify` — the geometry's outline, simplifying its fill
/// rules away.
///
/// WIE has no boolean-geometry lane, so the simplification WIE performs is the
/// one every renderer's simplify path degenerates to for a single geometry: the
/// flattened, non-self-intersecting outline, written to the guest's sink.
pub(super) fn simplify(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let world = matrix_arg(ctx, 1)?;
    let tolerance = f32_arg(ctx, 2)?;
    let sink = ptr_arg(ctx, 3)?;
    if sink == 0 {
        return ctx.finish(E_POINTER);
    }
    let Some(path) = geometry_path(ctx, this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let transformed = path.transformed(&world);
    let simplified = PathData {
        figures: flatten_path(&transformed, tolerance)
            .iter()
            .map(|contour| super::path::contour_figure(contour))
            .collect(),
        fill_mode: transformed.fill_mode,
    };
    super::geometry::write_path_to_sink(ctx, sink, simplified)
}
