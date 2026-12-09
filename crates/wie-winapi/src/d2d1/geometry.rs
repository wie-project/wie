//! Geometry COM objects: the records the factory creates and the vtable slots
//! every `ID2D1Geometry` answers.
//!
//! The maths lives in [`super::path`] (representation, flattening, measurement)
//! and [`super::tessellate`] (triangulation, stroke expansion); this module is
//! the object model and the ABI.

use anyhow::Result;

use crate::guest_memory::{read_bytes, write_u32};
use crate::win64_args::{ArgReg, read_arg};
use crate::{HandlerContext, WinApiHandlerResult};

use super::path::{
    DEFAULT_TOLERANCE, FILL_MODE_ALTERNATE, FILL_MODE_WINDING, Figure, PathData, Segment,
    bounds_of, contour_figure, contours_length, ellipse_figure, filled_area, flatten_path,
    point_at_length, point_near_contours, rectangle_figure, rounded_rectangle_figure,
};
use super::tessellate::{StrokeStyleRecord, point_in_contours, stroke_outline};
use super::{
    D2DObject, E_INVALIDARG, E_NOTIMPL, E_POINTER, GEOMETRY_SLOTS, IFACE_ELLIPSE_GEOMETRY,
    IFACE_GEOMETRY_GROUP, IFACE_GEOMETRY_SINK, IFACE_PATH_GEOMETRY, IFACE_RECTANGLE_GEOMETRY,
    IFACE_ROUNDED_RECTANGLE_GEOMETRY, IFACE_TRANSFORMED_GEOMETRY, Matrix, Point, Rect, S_OK,
    alloc_object, f32_arg, f32s_arg, point_arg, ptr_arg, read_f32s, read_matrix, read_point,
    u32_arg, write_f32s, write_matrix, write_point, write_rect,
};

/// The shape one geometry object stands for.
#[derive(Debug, Clone)]
pub(crate) enum GeometryKind {
    /// An axis-aligned rectangle.
    Rectangle(Rect),
    /// A rectangle with rounded corners.
    RoundedRectangle {
        rect: Rect,
        radius_x: f32,
        radius_y: f32,
    },
    /// An axis-aligned ellipse.
    Ellipse {
        center: Point,
        radius_x: f32,
        radius_y: f32,
    },
    /// An explicit path.
    Path(PathData),
    /// A source path under an affine transform.
    Transformed { matrix: Matrix, source: PathData },
    /// Several source paths filled as one.
    Group {
        members: Vec<PathData>,
        fill_mode: u32,
    },
}

/// One geometry COM object.
#[derive(Debug, Clone)]
pub(crate) struct GeometryRecord {
    pub(crate) factory: u64,
    pub(crate) iface: u16,
    pub(crate) kind: GeometryKind,
}

impl GeometryRecord {
    /// The interface id this geometry answers for.
    #[must_use]
    pub(crate) fn iface(&self) -> u16 {
        self.iface
    }

    /// The geometry as a path in its own space.
    ///
    /// A rectangle, rounded rectangle or ellipse is expanded to the segments
    /// that describe it exactly, so bounds, hit testing, tessellation and the
    /// renderers all read one representation and cannot disagree about the
    /// shape the guest created.
    #[must_use]
    pub(crate) fn to_path(&self) -> PathData {
        match &self.kind {
            GeometryKind::Rectangle(rect) => PathData {
                figures: vec![rectangle_figure(*rect)],
                fill_mode: FILL_MODE_ALTERNATE,
            },
            GeometryKind::RoundedRectangle {
                rect,
                radius_x,
                radius_y,
            } => PathData {
                figures: vec![rounded_rectangle_figure(*rect, *radius_x, *radius_y)],
                fill_mode: FILL_MODE_ALTERNATE,
            },
            GeometryKind::Ellipse {
                center,
                radius_x,
                radius_y,
            } => PathData {
                figures: vec![ellipse_figure(*center, *radius_x, *radius_y)],
                fill_mode: FILL_MODE_ALTERNATE,
            },
            GeometryKind::Path(path) => path.clone(),
            GeometryKind::Transformed { matrix, source } => source.transformed(matrix),
            GeometryKind::Group { members, fill_mode } => {
                let mut combined = PathData {
                    figures: Vec::new(),
                    fill_mode: *fill_mode,
                };
                for member in members {
                    combined.append(member);
                }
                combined
            }
        }
    }
}

// ── sinks ──────────────────────────────────────────────────────────────────

/// The in-progress path an `ID2D1GeometrySink` accumulates.
#[derive(Debug, Clone, Default)]
pub(crate) struct SinkRecord {
    /// The path geometry the sink was opened from, or `0` for a sink that only
    /// collects an outline (`Widen`, `Outline`, `Stream`).
    pub(crate) parent: u64,
    pub(crate) data: PathData,
    pub(crate) current: Option<Figure>,
    pub(crate) segment_flags: u32,
    pub(crate) closed: bool,
}

impl SinkRecord {
    /// Begin a figure at `point`, sealing whatever figure was open.
    pub(crate) fn begin_figure(&mut self, point: Point) {
        self.finish_figure(false);
        self.current = Some(Figure {
            start: point,
            segments: Vec::new(),
            closed: false,
        });
    }

    /// Close the open figure, recording whether it is sealed.
    pub(crate) fn finish_figure(&mut self, closed: bool) {
        if let Some(mut figure) = self.current.take() {
            figure.closed = closed;
            if !figure.segments.is_empty() || closed {
                self.data.figures.push(figure);
            }
        }
    }

    /// Append a segment to the open figure, starting one at `start` when the
    /// guest never called `BeginFigure`.
    pub(crate) fn add_segment(&mut self, start: Point, segment: Segment) {
        if self.current.is_none() {
            self.begin_figure(start);
        }
        if let Some(figure) = self.current.as_mut() {
            figure.segments.push(segment);
        }
    }

    /// The point the next segment starts from.
    pub(crate) fn current_point(&self) -> Option<Point> {
        self.current.as_ref().map(Figure::current_point)
    }
}

// ── arcs ───────────────────────────────────────────────────────────────────

/// `D2D1_ARC_SEGMENT` → the cubic pieces that approximate it.
///
/// The endpoint parameterisation (radii, x-axis rotation, two flags) is
/// converted to a centre parameterisation and split into quarter arcs, each one
/// cubic — the standard construction, with the error under a thousandth of the
/// radius. Radii too small to span the endpoints scale up, which is what the
/// SVG specification the parameterisation comes from requires.
pub(crate) fn arc_to_cubics(
    start: Point,
    point: Point,
    radius_x: f32,
    radius_y: f32,
    rotation: f32,
    sweep_clockwise: bool,
    large_arc: bool,
) -> Vec<Segment> {
    let rx = radius_x.abs();
    let ry = radius_y.abs();
    if rx <= f32::EPSILON || ry <= f32::EPSILON || start.distance(point) <= f32::EPSILON {
        return vec![Segment::Line(point)];
    }
    let (sin_phi, cos_phi) = rotation.to_radians().sin_cos();
    let dx = (start.x - point.x) * 0.5;
    let dy = (start.y - point.y) * 0.5;
    let x1 = cos_phi * dx + sin_phi * dy;
    let y1 = -sin_phi * dx + cos_phi * dy;
    let lambda = (x1 * x1) / (rx * rx) + (y1 * y1) / (ry * ry);
    let scale = if lambda > 1.0 { lambda.sqrt() } else { 1.0 };
    let (rx, ry) = (rx * scale, ry * scale);
    let numerator = (rx * rx * ry * ry - rx * rx * y1 * y1 - ry * ry * x1 * x1).max(0.0);
    let denominator = rx * rx * y1 * y1 + ry * ry * x1 * x1;
    let coefficient = if denominator <= f32::EPSILON {
        0.0
    } else {
        (numerator / denominator).sqrt()
            * if sweep_clockwise == large_arc {
                -1.0
            } else {
                1.0
            }
    };
    let cx1 = coefficient * rx * y1 / ry;
    let cy1 = -coefficient * ry * x1 / rx;
    let cx = cos_phi * cx1 - sin_phi * cy1 + (start.x + point.x) * 0.5;
    let cy = sin_phi * cx1 + cos_phi * cy1 + (start.y + point.y) * 0.5;
    let angle = |ux: f32, uy: f32, vx: f32, vy: f32| (ux * vy - uy * vx).atan2(ux * vx + uy * vy);
    let ux = (x1 - cx1) / rx;
    let uy = (y1 - cy1) / ry;
    let vx = (-x1 - cx1) / rx;
    let vy = (-y1 - cy1) / ry;
    let start_angle = angle(1.0, 0.0, ux, uy);
    let mut sweep = angle(ux, uy, vx, vy);
    if !sweep_clockwise && sweep > 0.0 {
        sweep -= std::f32::consts::TAU;
    } else if sweep_clockwise && sweep < 0.0 {
        sweep += std::f32::consts::TAU;
    }
    let steps = ((sweep.abs() / std::f32::consts::FRAC_PI_2).ceil() as u32).clamp(1, 8);
    let step = sweep / steps as f32;
    let kappa = 4.0 / 3.0 * (step * 0.25).tan();
    let mut segments = Vec::with_capacity(steps as usize);
    let mut theta = start_angle;
    for _ in 0..steps {
        let next = theta + step;
        let (sin_a, cos_a) = theta.sin_cos();
        let (sin_b, cos_b) = next.sin_cos();
        let map = |x: f32, y: f32| {
            Point::new(
                cx + cos_phi * rx * x - sin_phi * ry * y,
                cy + sin_phi * rx * x + cos_phi * ry * y,
            )
        };
        segments.push(Segment::Cubic {
            c1: map(cos_a - kappa * sin_a, sin_a + kappa * cos_a),
            c2: map(cos_b + kappa * sin_b, sin_b - kappa * cos_b),
            end: map(cos_b, sin_b),
        });
        theta = next;
    }
    if let Some(Segment::Cubic { end, .. }) = segments.last_mut() {
        *end = point;
    }
    segments
}

// ── slot dispatch ──────────────────────────────────────────────────────────

/// Dispatch a geometry or geometry-sink vtable slot.
pub(crate) fn dispatch(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    this: u64,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if iface == IFACE_GEOMETRY_SINK {
        return dispatch_sink(ctx, this, slot);
    }
    if slot >= GEOMETRY_SLOTS {
        return dispatch_shape_slot(ctx, iface, this, slot);
    }
    match slot {
        // 3: GetFactory(this, factory)
        3 => {
            let out = ptr_arg(ctx, 1)?;
            let factory = ctx.state.d2d1().geometry(this).map_or(0, |g| g.factory);
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            crate::guest_memory::write_u64(&mut *ctx.engine, out, factory)?;
            ctx.finish(S_OK)
        }
        // 4: GetBounds(this, worldTransform, bounds)
        4 => {
            let world = read_optional_matrix(ctx, 1)?;
            let out = ptr_arg(ctx, 2)?;
            let contours = world_contours(ctx, this, &world, DEFAULT_TOLERANCE);
            write_rect(&mut *ctx.engine, out, bounds_of(&contours))?;
            ctx.finish(S_OK)
        }
        // 5: GetWidenedBounds(this, strokeWidth, strokeStyle, worldTransform,
        //    flatteningTolerance, bounds)
        5 => {
            let stroke_width = f32_arg(ctx, 1)?;
            let style_address = ptr_arg(ctx, 2)?;
            let world = read_optional_matrix(ctx, 3)?;
            let tolerance = f32_arg(ctx, 4)?;
            let out = ptr_arg(ctx, 5)?;
            let style = stroke_style_of(ctx, style_address);
            let Some(path) = geometry_path(ctx, this) else {
                return ctx.finish(E_INVALIDARG);
            };
            let outline =
                stroke_outline(&path.transformed(&world), &style, stroke_width, tolerance);
            let contours = flatten_path(&outline, tolerance);
            write_rect(&mut *ctx.engine, out, bounds_of(&contours))?;
            ctx.finish(S_OK)
        }
        // 6: StrokeContainsPoint(this, point, strokeWidth, strokeStyle,
        //    worldTransform, flatteningTolerance, contains)
        6 => {
            let point = point_arg(ctx, 1)?;
            // `D2D1_POINT_2F point` is a 8-byte aggregate, so it arrives in the
            // *integer* second slot and the floats shift up by one; this reads
            // the documented order (point, width, style, transform, tolerance).
            let stroke_width = f32_arg(ctx, 2)?;
            let style_address = ptr_arg(ctx, 3)?;
            let world = read_optional_matrix(ctx, 4)?;
            let tolerance = f32_arg(ctx, 5)?;
            let out = ptr_arg(ctx, 6)?;
            let style = stroke_style_of(ctx, style_address);
            let Some(path) = geometry_path(ctx, this) else {
                return ctx.finish(E_INVALIDARG);
            };
            let outline =
                stroke_outline(&path.transformed(&world), &style, stroke_width, tolerance);
            let contours = flatten_path(&outline, tolerance);
            let contains = point_in_contours(&contours, point, FILL_MODE_WINDING)
                || point_near_contours(&contours, point, stroke_width.abs() * 0.5);
            write_u32(&mut *ctx.engine, out, u32::from(contains))?;
            ctx.finish(S_OK)
        }
        // 7: FillContainsPoint(this, point, worldTransform, flatteningTolerance,
        //    contains)
        7 => {
            let point = point_arg(ctx, 1)?;
            let world = read_optional_matrix(ctx, 2)?;
            let tolerance = f32_arg(ctx, 3)?;
            let out = ptr_arg(ctx, 4)?;
            let Some(path) = geometry_path(ctx, this) else {
                return ctx.finish(E_INVALIDARG);
            };
            let transformed = path.transformed(&world);
            let contours = flatten_path(&transformed, tolerance);
            let contains = point_in_contours(&contours, point, transformed.fill_mode);
            write_u32(&mut *ctx.engine, out, u32::from(contains))?;
            ctx.finish(S_OK)
        }
        // 8: ComputeArea(this, worldTransform, flatteningTolerance, area)
        8 => {
            let world = read_optional_matrix(ctx, 1)?;
            let tolerance = f32_arg(ctx, 2)?;
            let out = ptr_arg(ctx, 3)?;
            let Some(path) = geometry_path(ctx, this) else {
                return ctx.finish(E_INVALIDARG);
            };
            let contours = flatten_path(&path.transformed(&world), tolerance);
            write_f32s(&mut *ctx.engine, out, &[filled_area(&contours)])?;
            ctx.finish(S_OK)
        }
        // 9: ComputeLength(this, worldTransform, flatteningTolerance, length)
        9 => {
            let world = read_optional_matrix(ctx, 1)?;
            let tolerance = f32_arg(ctx, 2)?;
            let out = ptr_arg(ctx, 3)?;
            let Some(path) = geometry_path(ctx, this) else {
                return ctx.finish(E_INVALIDARG);
            };
            let contours = flatten_path(&path.transformed(&world), tolerance);
            write_f32s(&mut *ctx.engine, out, &[contours_length(&contours)])?;
            ctx.finish(S_OK)
        }
        // 10: ComputePointAtLength(this, length, worldTransform,
        //     flatteningTolerance, point, tangent)
        10 => {
            let distance = f32_arg(ctx, 1)?;
            let world = read_optional_matrix(ctx, 2)?;
            let tolerance = f32_arg(ctx, 3)?;
            let point_out = ptr_arg(ctx, 4)?;
            let tangent_out = ptr_arg(ctx, 5)?;
            let Some(path) = geometry_path(ctx, this) else {
                return ctx.finish(E_INVALIDARG);
            };
            let contours = flatten_path(&path.transformed(&world), tolerance);
            let (point, tangent) = point_at_length(&contours, distance);
            write_point(&mut *ctx.engine, point_out, point)?;
            write_point(&mut *ctx.engine, tangent_out, tangent)?;
            ctx.finish(S_OK)
        }
        // 11: Widen(this, strokeWidth, strokeStyle, worldTransform,
        //     flatteningTolerance, geometrySink)
        11 => {
            let stroke_width = f32_arg(ctx, 1)?;
            let style_address = ptr_arg(ctx, 2)?;
            let world = read_optional_matrix(ctx, 3)?;
            let tolerance = f32_arg(ctx, 4)?;
            let sink = ptr_arg(ctx, 5)?;
            let style = stroke_style_of(ctx, style_address);
            let Some(path) = geometry_path(ctx, this) else {
                return ctx.finish(E_INVALIDARG);
            };
            let outline =
                stroke_outline(&path.transformed(&world), &style, stroke_width, tolerance);
            write_path_to_sink(ctx, sink, outline)
        }
        // 12: Outline(this, worldTransform, flatteningTolerance, geometrySink)
        12 => {
            let world = read_optional_matrix(ctx, 1)?;
            let tolerance = f32_arg(ctx, 2)?;
            let sink = ptr_arg(ctx, 3)?;
            let Some(path) = geometry_path(ctx, this) else {
                return ctx.finish(E_INVALIDARG);
            };
            let transformed = path.transformed(&world);
            let flattened = PathData {
                figures: flatten_path(&transformed, tolerance)
                    .iter()
                    .map(|contour| contour_figure(contour))
                    .collect(),
                fill_mode: transformed.fill_mode,
            };
            write_path_to_sink(ctx, sink, flattened)
        }
        // 13: Simplify(this, worldTransform, flatteningTolerance, geometrySink)
        13 => super::mesh::simplify(ctx, this),
        // 14: Tessellate(this, worldTransform, flatteningTolerance,
        //     tessellationSink)
        14 => super::mesh::tessellate(ctx, this),
        // 15/16: CombineWithGeometry and CompareWithGeometry need boolean
        // geometry, which this module does not have.
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// The slots the concrete geometry shapes add above `ID2D1Geometry`.
fn dispatch_shape_slot(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    this: u64,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    match (iface, slot) {
        // ID2D1RectangleGeometry::GetRect(this, rect)
        (IFACE_RECTANGLE_GEOMETRY, 17) => {
            let out = ptr_arg(ctx, 1)?;
            let rect = match ctx.state.d2d1().geometry(this).map(|g| g.kind.clone()) {
                Some(GeometryKind::Rectangle(rect)) => rect,
                _ => Rect::default(),
            };
            write_rect(&mut *ctx.engine, out, rect)?;
            ctx.finish(S_OK)
        }
        // ID2D1RoundedRectangleGeometry::GetRoundedRect(this, roundedRect)
        (IFACE_ROUNDED_RECTANGLE_GEOMETRY, 17) => {
            let out = ptr_arg(ctx, 1)?;
            let (rect, radius_x, radius_y) =
                match ctx.state.d2d1().geometry(this).map(|g| g.kind.clone()) {
                    Some(GeometryKind::RoundedRectangle {
                        rect,
                        radius_x,
                        radius_y,
                    }) => (rect, radius_x, radius_y),
                    _ => (Rect::default(), 0.0, 0.0),
                };
            write_rect(&mut *ctx.engine, out, rect)?;
            write_f32s(
                &mut *ctx.engine,
                out.saturating_add(16),
                &[radius_x, radius_y],
            )?;
            ctx.finish(S_OK)
        }
        // ID2D1EllipseGeometry::GetEllipse(this, ellipse)
        (IFACE_ELLIPSE_GEOMETRY, 17) => {
            let out = ptr_arg(ctx, 1)?;
            let (center, radius_x, radius_y) =
                match ctx.state.d2d1().geometry(this).map(|g| g.kind.clone()) {
                    Some(GeometryKind::Ellipse {
                        center,
                        radius_x,
                        radius_y,
                    }) => (center, radius_x, radius_y),
                    _ => (Point::default(), 0.0, 0.0),
                };
            write_point(&mut *ctx.engine, out, center)?;
            write_f32s(
                &mut *ctx.engine,
                out.saturating_add(8),
                &[radius_x, radius_y],
            )?;
            ctx.finish(S_OK)
        }
        // ID2D1PathGeometry::GetSegmentCount(this, count)
        (IFACE_PATH_GEOMETRY, 17) => {
            let out = ptr_arg(ctx, 1)?;
            let count = match ctx.state.d2d1().geometry(this).map(|g| g.kind.clone()) {
                Some(GeometryKind::Path(path)) => path.segment_count(),
                _ => 0,
            };
            write_u32(&mut *ctx.engine, out, count)?;
            ctx.finish(S_OK)
        }
        // ID2D1PathGeometry::GetFigureCount(this, count)
        (IFACE_PATH_GEOMETRY, 18) => {
            let out = ptr_arg(ctx, 1)?;
            let count = match ctx.state.d2d1().geometry(this).map(|g| g.kind.clone()) {
                Some(GeometryKind::Path(path)) => path.figure_count(),
                _ => 0,
            };
            write_u32(&mut *ctx.engine, out, count)?;
            ctx.finish(S_OK)
        }
        // ID2D1PathGeometry::Open(this, geometrySink)
        (IFACE_PATH_GEOMETRY, 19) => {
            let out = ptr_arg(ctx, 1)?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let fill_mode = match ctx.state.d2d1().geometry(this).map(|g| g.kind.clone()) {
                Some(GeometryKind::Path(path)) => path.fill_mode,
                _ => FILL_MODE_ALTERNATE,
            };
            let sink = SinkRecord {
                parent: this,
                data: PathData {
                    figures: Vec::new(),
                    fill_mode,
                },
                ..SinkRecord::default()
            };
            let address = alloc_object(ctx, IFACE_GEOMETRY_SINK, D2DObject::Sink(sink))?;
            crate::guest_memory::write_u64(&mut *ctx.engine, out, address)?;
            ctx.finish(if address == 0 { E_POINTER } else { S_OK })
        }
        // ID2D1PathGeometry::Stream(this, geometrySink)
        (IFACE_PATH_GEOMETRY, 20) => {
            let sink = ptr_arg(ctx, 1)?;
            let Some(path) = geometry_path(ctx, this) else {
                return ctx.finish(E_INVALIDARG);
            };
            write_path_to_sink(ctx, sink, path)
        }
        // ID2D1TransformedGeometry::GetSourceGeometry(this, source)
        (IFACE_TRANSFORMED_GEOMETRY, 17) => {
            let out = ptr_arg(ctx, 1)?;
            if out != 0 {
                crate::guest_memory::write_u64(&mut *ctx.engine, out, 0)?;
            }
            // The source is snapshotted at creation, so there is no live object
            // to hand back; a caller that needs one must keep its own.
            ctx.finish(S_OK)
        }
        // ID2D1TransformedGeometry::GetTransform(this, transform)
        (IFACE_TRANSFORMED_GEOMETRY, 18) => {
            let out = ptr_arg(ctx, 1)?;
            let matrix = match ctx.state.d2d1().geometry(this).map(|g| g.kind.clone()) {
                Some(GeometryKind::Transformed { matrix, .. }) => matrix,
                _ => Matrix::IDENTITY,
            };
            write_matrix(&mut *ctx.engine, out, matrix)?;
            ctx.finish(S_OK)
        }
        // ID2D1GeometryGroup::GetFillMode(this, fillMode)
        (IFACE_GEOMETRY_GROUP, 17) => {
            let out = ptr_arg(ctx, 1)?;
            let fill_mode = match ctx.state.d2d1().geometry(this).map(|g| g.kind.clone()) {
                Some(GeometryKind::Group { fill_mode, .. }) => fill_mode,
                _ => FILL_MODE_ALTERNATE,
            };
            write_u32(&mut *ctx.engine, out, fill_mode)?;
            ctx.finish(S_OK)
        }
        // ID2D1GeometryGroup::GetSourceGeometryCount(this, count)
        (IFACE_GEOMETRY_GROUP, 18) => {
            let out = ptr_arg(ctx, 1)?;
            let count = match ctx.state.d2d1().geometry(this).map(|g| g.kind.clone()) {
                Some(GeometryKind::Group { members, .. }) => {
                    u32::try_from(members.len()).unwrap_or(u32::MAX)
                }
                _ => 0,
            };
            write_u32(&mut *ctx.engine, out, count)?;
            ctx.finish(S_OK)
        }
        // ID2D1GeometryGroup::GetSourceGeometries(this, geometries, count)
        (IFACE_GEOMETRY_GROUP, 19) => {
            let out = ptr_arg(ctx, 1)?;
            let count = u32_arg(ctx, 2)?;
            let available = match ctx.state.d2d1().geometry(this).map(|g| g.kind.clone()) {
                Some(GeometryKind::Group { members, .. }) => members.len(),
                _ => 0,
            };
            // The group snapshotted its members' paths, so there are no live
            // source objects: the array is nulled rather than pointing at
            // handles a later `Release` could have freed.
            for index in 0..usize::try_from(count).unwrap_or(0).min(available) {
                let address = out.saturating_add((index as u64).saturating_mul(8));
                crate::guest_memory::write_u64(&mut *ctx.engine, address, 0)?;
            }
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `ID2D1GeometrySink` slots.
fn dispatch_sink(ctx: &mut HandlerContext<'_>, this: u64, slot: u8) -> Result<WinApiHandlerResult> {
    match slot {
        // 3: SetFillMode(this, fillMode)
        3 => {
            let mode = u32_arg(ctx, 1)?;
            if let Some(sink) = ctx.state.d2d1().sink_mut(this) {
                sink.data.fill_mode = mode;
            }
            ctx.finish(S_OK)
        }
        // 4: SetSegmentFlags(this, vertexFlags)
        4 => {
            let flags = u32_arg(ctx, 1)?;
            if let Some(sink) = ctx.state.d2d1().sink_mut(this) {
                sink.segment_flags = flags;
            }
            ctx.finish(S_OK)
        }
        // 5: BeginFigure(this, startPoint, figureBegin)
        5 => {
            let point = point_arg(ctx, 1)?;
            let _figure_begin = read_arg(&mut *ctx.engine, ArgReg::R8, "BeginFigure")?;
            if let Some(sink) = ctx.state.d2d1().sink_mut(this) {
                sink.begin_figure(point);
            }
            ctx.finish(S_OK)
        }
        // 6: AddLines(this, points, pointsCount)
        6 => {
            let address = ptr_arg(ctx, 1)?;
            let count = u32_arg(ctx, 2)?;
            for index in 0..usize::try_from(count).unwrap_or(0) {
                let element = address.saturating_add((index as u64).saturating_mul(8));
                let point = read_point(&mut *ctx.engine, element)?;
                if let Some(sink) = ctx.state.d2d1().sink_mut(this) {
                    let start = sink.current_point().unwrap_or(point);
                    sink.add_segment(start, Segment::Line(point));
                }
            }
            ctx.finish(S_OK)
        }
        // 7: AddBeziers(this, beziers, beziersCount)
        7 => {
            let address = ptr_arg(ctx, 1)?;
            let count = u32_arg(ctx, 2)?;
            for index in 0..usize::try_from(count).unwrap_or(0) {
                let element = address.saturating_add((index as u64).saturating_mul(24));
                let (start_from, segment) = read_bezier(ctx, element)?;
                if let Some(sink) = ctx.state.d2d1().sink_mut(this) {
                    let start = sink.current_point().unwrap_or(start_from);
                    sink.add_segment(start, segment);
                }
            }
            ctx.finish(S_OK)
        }
        // 8: EndFigure(this, figureEnd)
        8 => {
            // `D2D1_FIGURE_END_CLOSED` is 1.
            let closed = u32_arg(ctx, 1)? == 1;
            if let Some(sink) = ctx.state.d2d1().sink_mut(this) {
                sink.finish_figure(closed);
            }
            ctx.finish(S_OK)
        }
        // 9: Close(this) — commit the collected figures to the parent geometry
        9 => {
            let mut commit = None;
            if let Some(sink) = ctx.state.d2d1().sink_mut(this)
                && !sink.closed
            {
                sink.closed = true;
                sink.finish_figure(false);
                commit = Some((sink.parent, sink.data.clone()));
            }
            if let Some((parent, data)) = commit
                && parent != 0
                && let Some(D2DObject::Geometry(geometry)) = ctx.state.d2d1().get_mut(parent)
            {
                geometry.kind = GeometryKind::Path(data);
            }
            ctx.finish(S_OK)
        }
        // 10: AddLine(this, point)
        10 => {
            let point = point_arg(ctx, 1)?;
            if let Some(sink) = ctx.state.d2d1().sink_mut(this) {
                let start = sink.current_point().unwrap_or(point);
                sink.add_segment(start, Segment::Line(point));
            }
            ctx.finish(S_OK)
        }
        // 11: AddBezier(this, bezier)
        11 => {
            let address = ptr_arg(ctx, 1)?;
            let (start_from, segment) = read_bezier(ctx, address)?;
            if let Some(sink) = ctx.state.d2d1().sink_mut(this) {
                let start = sink.current_point().unwrap_or(start_from);
                sink.add_segment(start, segment);
            }
            ctx.finish(S_OK)
        }
        // 12: AddQuadraticBezier(this, bezier)
        12 => {
            let points = f32s_arg::<6>(ctx, 1)?;
            let start_from = Point::new(points[0], points[1]);
            if let Some(sink) = ctx.state.d2d1().sink_mut(this) {
                let start = sink.current_point().unwrap_or(start_from);
                sink.add_segment(
                    start,
                    Segment::Quadratic {
                        control: Point::new(points[2], points[3]),
                        end: Point::new(points[4], points[5]),
                    },
                );
            }
            ctx.finish(S_OK)
        }
        // 13: AddQuadraticBeziers(this, beziers, beziersCount)
        13 => {
            let address = ptr_arg(ctx, 1)?;
            let count = u32_arg(ctx, 2)?;
            for index in 0..usize::try_from(count).unwrap_or(0) {
                let element = address.saturating_add((index as u64).saturating_mul(24));
                let points = read_f32s::<6>(&mut *ctx.engine, element)?;
                let start_from = Point::new(points[0], points[1]);
                if let Some(sink) = ctx.state.d2d1().sink_mut(this) {
                    let start = sink.current_point().unwrap_or(start_from);
                    sink.add_segment(
                        start,
                        Segment::Quadratic {
                            control: Point::new(points[2], points[3]),
                            end: Point::new(points[4], points[5]),
                        },
                    );
                }
            }
            ctx.finish(S_OK)
        }
        // 14: AddArc(this, arc) — `arc` is 28 bytes: point, size, rotation
        //     angle, then the two flags as 32-bit enum values.
        14 => {
            let address = ptr_arg(ctx, 1)?;
            let values = read_f32s::<5>(&mut *ctx.engine, address)?;
            let mut flags = [0_u8; 8];
            read_bytes(&mut *ctx.engine, address.saturating_add(20), &mut flags)?;
            let sweep = u32::from_le_bytes([flags[0], flags[1], flags[2], flags[3]]);
            let arc_size = u32::from_le_bytes([flags[4], flags[5], flags[6], flags[7]]);
            let point = Point::new(values[0], values[1]);
            let pieces = {
                let start = ctx
                    .state
                    .d2d1()
                    .sink_mut(this)
                    .and_then(|sink| sink.current_point())
                    .unwrap_or(point);
                arc_to_cubics(
                    start,
                    point,
                    values[2],
                    values[3],
                    values[4],
                    sweep == 1,
                    arc_size == 1,
                )
            };
            if let Some(sink) = ctx.state.d2d1().sink_mut(this) {
                for segment in pieces {
                    let start = sink.current_point().unwrap_or(point);
                    sink.add_segment(start, segment);
                }
            }
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// Read a `D2D1_BEZIER_SEGMENT` (24 bytes: three points) as a cubic.
fn read_bezier(ctx: &mut HandlerContext<'_>, address: u64) -> Result<(Point, Segment)> {
    let points = read_f32s::<6>(&mut *ctx.engine, address)?;
    Ok((
        Point::new(points[0], points[1]),
        Segment::Cubic {
            c1: Point::new(points[2], points[3]),
            c2: Point::new(points[4], points[5]),
            end: Point::new(points[4], points[5]),
        },
    ))
}

/// The stroke style at `address`, or the Direct2D default when it is null or
/// was not created by this module.
pub(crate) fn stroke_style_of(ctx: &mut HandlerContext<'_>, address: u64) -> StrokeStyleRecord {
    if address == 0 {
        return StrokeStyleRecord::default();
    }
    match ctx.state.d2d1().get(address) {
        Some(D2DObject::StrokeStyle(record)) => record.clone(),
        _ => StrokeStyleRecord::default(),
    }
}

/// A geometry's path, cloned out of the object table.
pub(crate) fn geometry_path(ctx: &mut HandlerContext<'_>, address: u64) -> Option<PathData> {
    ctx.state
        .d2d1()
        .geometry(address)
        .map(GeometryRecord::to_path)
}

/// Read an optional world transform slot: a null pointer means identity, which
/// is what every `const D2D1_MATRIX_3X2_F *worldTransform` means in Direct2D.
fn read_optional_matrix(ctx: &mut HandlerContext<'_>, index: usize) -> Result<Matrix> {
    let address = ptr_arg(ctx, index)?;
    if address == 0 {
        Ok(Matrix::IDENTITY)
    } else {
        read_matrix(&mut *ctx.engine, address)
    }
}

/// A geometry's flattened contours with `world` applied.
fn world_contours(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    world: &Matrix,
    tolerance: f32,
) -> Vec<Vec<Point>> {
    match geometry_path(ctx, this) {
        Some(path) => flatten_path(&path.transformed(world), tolerance),
        None => Vec::new(),
    }
}

/// Write `path` into the sink at `sink_address`, which must be one of this
/// module's own sinks.
pub(super) fn write_path_to_sink(
    ctx: &mut HandlerContext<'_>,
    sink_address: u64,
    path: PathData,
) -> Result<WinApiHandlerResult> {
    let Some(sink) = ctx.state.d2d1().sink_mut(sink_address) else {
        // A guest-implemented sink would need a recursive call into guest code,
        // which this dispatch does not do.
        return ctx.finish(E_NOTIMPL);
    };
    sink.data = path;
    sink.current = None;
    sink.closed = false;
    ctx.finish(S_OK)
}
