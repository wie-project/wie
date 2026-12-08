//! Polygon tessellation and stroke expansion.
//!
//! Two tessellators, because Direct2D's two entry points mean different things:
//!
//! * [`ear_clip`] triangulates one simple contour, which is what
//!   `ID2D1Geometry::Tessellate` is defined to hand a sink.
//! * [`fill_span_triangles`] tessellates a whole set of contours under a fill
//!   rule, which is what a *renderer* needs — a hole is a property of the set,
//!   not of any one contour, so ear-clipping contours one at a time cannot
//!   express one.
//!
//! Stroke expansion is here too: it turns a path plus a width into the contours
//! a nonzero fill covers exactly the stroke, by emitting one convex piece per
//! segment, per join and per cap, all wound the same way.

use super::Point;
use super::path::{
    CAP_ROUND, CAP_SQUARE, CAP_TRIANGLE, DEFAULT_TOLERANCE, FILL_MODE_ALTERNATE, FILL_MODE_WINDING,
    Figure, JOIN_BEVEL, JOIN_MITER, JOIN_ROUND, PathData, Segment, apply_dashes, contour_area,
    contour_figure, dash_pattern, flatten_figure, normalize_tolerance,
};

/// One tessellated triangle.
pub(crate) type Triangle = [Point; 3];

/// Upper bound on the scan bands one fill may produce: a path spanning a huge
/// coordinate range at a quarter-pixel band would otherwise generate millions of
/// quads for pixels that do not exist.
const MAX_BANDS: u32 = 4096;

// ── ear clipping ───────────────────────────────────────────────────────────

/// Ear-clip one contour into triangles.
///
/// The caller's contour need not repeat its first point; both forms are
/// accepted. A degenerate contour — fewer than three distinct points — yields
/// nothing rather than zero-area triangles. A self-intersecting contour cannot
/// be ear-clipped at all: after the ears run out the remaining fan is emitted
/// so the region is at least covered, which is legitimate for a tessellation
/// sink (Direct2D leaves that output unspecified).
#[cfg(test)]
#[must_use]
pub(crate) fn ear_clip(contour: &[Point]) -> Vec<Triangle> {
    let mut ring = contour.to_vec();
    if ring.len() > 1 && ring.first() == ring.last() {
        ring.pop();
    }
    if ring.len() < 3 {
        return Vec::new();
    }
    let mut triangles = Vec::with_capacity(ring.len().saturating_sub(2));
    let mut indices: Vec<usize> = (0..ring.len()).collect();
    let mut guard = 0_usize;
    let guard_limit = ring.len().saturating_mul(ring.len()).max(16);
    while indices.len() > 3 && guard < guard_limit {
        guard += 1;
        let count = indices.len();
        let mut clipped = false;
        for position in 0..count {
            let previous = indices[(position + count - 1) % count];
            let current = indices[position];
            let next = indices[(position + 1) % count];
            let (Some(&a), Some(&b), Some(&c)) =
                (ring.get(previous), ring.get(current), ring.get(next))
            else {
                continue;
            };
            if cross(a, b, c) <= 0.0 {
                continue;
            }
            let blocked = indices.iter().any(|&other| {
                other != previous
                    && other != current
                    && other != next
                    && ring
                        .get(other)
                        .is_some_and(|p| point_in_triangle(*p, a, b, c))
            });
            if blocked {
                continue;
            }
            triangles.push([a, b, c]);
            indices.remove(position);
            clipped = true;
            break;
        }
        if !clipped {
            break;
        }
    }
    // Whatever is left is a fan: three points always, but also the surviving
    // ring after the ear search stalls.
    if indices.len() >= 3 {
        let first = indices.first().copied().unwrap_or(0);
        let Some(&a) = ring.get(first) else {
            return triangles;
        };
        for window in indices.windows(2) {
            let [left, right] = window else { continue };
            let (Some(&b), Some(&c)) = (ring.get(*left), ring.get(*right)) else {
                continue;
            };
            if *left != first && *right != first && cross(a, b, c).abs() > f32::EPSILON {
                triangles.push([a, b, c]);
            }
        }
    }
    triangles
}

/// Twice the signed area of the triangle `(a, b, c)`.
#[cfg(test)]
fn cross(a: Point, b: Point, c: Point) -> f32 {
    (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)
}

/// Whether `p` lies inside (or on the edge of) triangle `(a, b, c)`.
#[cfg(test)]
fn point_in_triangle(p: Point, a: Point, b: Point, c: Point) -> bool {
    let area = cross(a, b, c);
    if area.abs() <= f32::EPSILON {
        return false;
    }
    let sign = if area > 0.0 { 1.0 } else { -1.0 };
    cross(a, b, p) * sign >= 0.0 && cross(b, c, p) * sign >= 0.0 && cross(c, a, p) * sign >= 0.0
}

// ── fill tessellation under a fill rule ────────────────────────────────────

/// Fill triangles for `contours` under `fill_mode`, as trapezoid pairs between
/// horizontal scan bands.
///
/// Resolving the fill rule against *all* contours at once is what makes a hole a
/// hole. `band` is the band height in the points' own space; a quarter pixel
/// gives the GPU path sub-pixel edges without a stencil pass.
#[must_use]
pub(crate) fn fill_span_triangles(
    contours: &[Vec<Point>],
    fill_mode: u32,
    band: f32,
) -> Vec<Triangle> {
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    for point in contours.iter().flatten() {
        if point.y.is_finite() {
            min_y = min_y.min(point.y);
            max_y = max_y.max(point.y);
        }
    }
    if !min_y.is_finite() || !max_y.is_finite() || max_y <= min_y {
        return Vec::new();
    }
    let band = if band.is_finite() && band > 0.0 {
        band.max(1.0 / 64.0)
    } else {
        0.25
    };
    let band_count = (((max_y - min_y) / band).ceil() as u32).clamp(1, MAX_BANDS);
    let mut triangles = Vec::new();
    for index in 0..band_count {
        let y0 = min_y + band * index as f32;
        let y1 = (y0 + band).min(max_y);
        let y = y0 + (y1 - y0) * 0.5;
        let mut crossings = scanline_crossings(contours, y, fill_mode);
        if crossings.len() < 2 {
            continue;
        }
        crossings.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        for pair in crossings.as_chunks::<2>().0 {
            let (Some(&left), Some(&right)) = (pair.first(), pair.get(1)) else {
                continue;
            };
            if right <= left {
                continue;
            }
            let top_left = Point::new(left, y0);
            let top_right = Point::new(right, y0);
            let bottom_left = Point::new(left, y1);
            let bottom_right = Point::new(right, y1);
            triangles.push([top_left, bottom_left, top_right]);
            triangles.push([top_right, bottom_left, bottom_right]);
        }
    }
    triangles
}

/// The x coordinates at which the horizontal line `y` crosses the contours,
/// paired into spans under `fill_mode`.
#[must_use]
pub(crate) fn scanline_crossings(contours: &[Vec<Point>], y: f32, fill_mode: u32) -> Vec<f32> {
    let alternate = fill_mode == FILL_MODE_ALTERNATE;
    let mut crossings = Vec::new();
    for contour in contours {
        if contour.len() < 2 {
            continue;
        }
        let mut winding = 0_i32;
        for index in 0..contour.len() {
            let Some(&a) = contour.get(index) else {
                continue;
            };
            let b = contour
                .get((index + 1) % contour.len())
                .copied()
                .unwrap_or(a);
            // The half-open rule (`a.y <= y < b.y`) counts a vertex sitting
            // exactly on the scanline once, not twice.
            if (a.y <= y) == (b.y <= y) {
                continue;
            }
            let denominator = b.y - a.y;
            if denominator.abs() <= f32::EPSILON {
                continue;
            }
            let x = a.x + (y - a.y) * (b.x - a.x) / denominator;
            if alternate {
                crossings.push(x);
            } else {
                winding += if b.y > a.y { 1 } else { -1 };
                // A span opens where the winding rises to a non-zero value and
                // closes when it returns to zero.
                if winding == 1 || winding == 0 || winding == -1 {
                    crossings.push(x);
                }
            }
        }
    }
    crossings
}

/// The odd-even / winding test at `point`, in the contours' own space.
#[must_use]
pub(crate) fn point_in_contours(contours: &[Vec<Point>], point: Point, fill_mode: u32) -> bool {
    if !point.x.is_finite() || !point.y.is_finite() {
        return false;
    }
    if fill_mode == FILL_MODE_WINDING {
        winding_at(contours, point) != 0
    } else {
        even_odd_at(contours, point)
    }
}

/// The nonzero winding count at `point`.
#[must_use]
pub(crate) fn winding_at(contours: &[Vec<Point>], point: Point) -> i32 {
    let mut winding = 0_i32;
    for contour in contours {
        if contour.len() < 2 {
            continue;
        }
        for index in 0..contour.len() {
            let Some(&a) = contour.get(index) else {
                continue;
            };
            let b = contour
                .get((index + 1) % contour.len())
                .copied()
                .unwrap_or(a);
            if (a.y <= point.y) == (b.y <= point.y) {
                continue;
            }
            let denominator = b.y - a.y;
            if denominator.abs() <= f32::EPSILON {
                continue;
            }
            let x = a.x + (point.y - a.y) * (b.x - a.x) / denominator;
            if x <= point.x {
                continue;
            }
            winding += if b.y > a.y { 1 } else { -1 };
        }
    }
    winding
}

/// Whether an odd number of contour edges lie to the right of `point`.
#[must_use]
pub(crate) fn even_odd_at(contours: &[Vec<Point>], point: Point) -> bool {
    let mut crossings = 0_usize;
    for contour in contours {
        if contour.len() < 2 {
            continue;
        }
        for index in 0..contour.len() {
            let Some(&a) = contour.get(index) else {
                continue;
            };
            let b = contour
                .get((index + 1) % contour.len())
                .copied()
                .unwrap_or(a);
            if (a.y > point.y) == (b.y > point.y) {
                continue;
            }
            let denominator = b.y - a.y;
            if denominator.abs() <= f32::EPSILON {
                continue;
            }
            let x = a.x + (point.y - a.y) * (b.x - a.x) / denominator;
            if x > point.x {
                crossings += 1;
            }
        }
    }
    crossings % 2 == 1
}

// ── stroke expansion ───────────────────────────────────────────────────────

/// `D2D1_STROKE_STYLE_PROPERTIES`, as stroke expansion needs it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StrokeStyleRecord {
    pub(crate) iface: u16,
    pub(crate) start_cap: u32,
    pub(crate) end_cap: u32,
    pub(crate) dash_cap: u32,
    pub(crate) line_join: u32,
    pub(crate) miter_limit: f32,
    pub(crate) dash_style: u32,
    pub(crate) dash_offset: f32,
    pub(crate) dashes: Vec<f32>,
    /// `D2D1_STROKE_TRANSFORM_TYPE` (1.1), reported by `ID2D1StrokeStyle1`.
    pub(crate) transform_type: u32,
}

impl Default for StrokeStyleRecord {
    fn default() -> Self {
        Self {
            iface: super::IFACE_STROKE_STYLE,
            start_cap: super::path::CAP_FLAT,
            end_cap: super::path::CAP_FLAT,
            dash_cap: super::path::CAP_FLAT,
            line_join: JOIN_MITER,
            miter_limit: 10.0,
            dash_style: 0,
            dash_offset: 0.0,
            dashes: Vec::new(),
            transform_type: 0,
        }
    }
}

impl StrokeStyleRecord {
    /// The interface id this stroke style answers for.
    #[must_use]
    pub(crate) fn iface(&self) -> u16 {
        self.iface
    }
}

/// Expand a path into the contours covering a stroke of `width` with `style`.
///
/// Every piece is wound the same way, so filling the result with the nonzero
/// rule *is* the union of the pieces — no boolean geometry is needed, which is
/// the whole reason the stroke is expanded this way.
#[must_use]
pub(crate) fn stroke_outline(
    path: &PathData,
    style: &StrokeStyleRecord,
    width: f32,
    tolerance: f32,
) -> PathData {
    let half = (width.abs() * 0.5).max(0.0);
    let tolerance = normalize_tolerance(if tolerance > 0.0 {
        tolerance
    } else {
        DEFAULT_TOLERANCE
    });
    if half <= 0.0 {
        return PathData {
            figures: Vec::new(),
            fill_mode: FILL_MODE_WINDING,
        };
    }
    let dash = dash_pattern(style.dash_style, &style.dashes);
    let mut contours: Vec<Vec<Point>> = Vec::new();
    for figure in &path.figures {
        let polyline = flatten_figure(figure, tolerance);
        if polyline.len() < 2 {
            continue;
        }
        let runs = if dash.is_empty() {
            vec![(polyline.clone(), figure.closed)]
        } else {
            apply_dashes(
                &polyline,
                &dash,
                width.abs(),
                style.dash_offset,
                figure.closed,
            )
            .into_iter()
            .map(|run| (run, false))
            .collect()
        };
        for (points, closed) in runs {
            stroke_polyline(&points, closed, half, style, &mut contours);
        }
    }
    PathData {
        figures: contours
            .iter()
            .map(|contour| contour_figure(contour))
            .collect(),
        fill_mode: FILL_MODE_WINDING,
    }
}

/// Emit the quads, joins and caps for one polyline.
fn stroke_polyline(
    points: &[Point],
    closed: bool,
    half: f32,
    style: &StrokeStyleRecord,
    out: &mut Vec<Vec<Point>>,
) {
    let count = points.len();
    if count < 2 {
        return;
    }
    for index in 0..count - 1 {
        let (Some(&a), Some(&b)) = (points.get(index), points.get(index + 1)) else {
            continue;
        };
        let length = a.distance(b);
        if length <= f32::EPSILON {
            continue;
        }
        let normal = Point::new(-(b.y - a.y) / length * half, (b.x - a.x) / length * half);
        out.push(ring(vec![
            Point::new(a.x + normal.x, a.y + normal.y),
            Point::new(b.x + normal.x, b.y + normal.y),
            Point::new(b.x - normal.x, b.y - normal.y),
            Point::new(a.x - normal.x, a.y - normal.y),
        ]));
    }
    if closed {
        for index in 0..count.saturating_sub(1) {
            let (Some(&previous), Some(&current), Some(&next)) = (
                points.get(index.wrapping_sub(1)),
                points.get(index),
                points.get(index + 1),
            ) else {
                continue;
            };
            push_join(previous, current, next, half, style, out);
        }
    } else {
        for index in 1..count.saturating_sub(1) {
            let (Some(&previous), Some(&current), Some(&next)) = (
                points.get(index - 1),
                points.get(index),
                points.get(index + 1),
            ) else {
                continue;
            };
            push_join(previous, current, next, half, style, out);
        }
    }
    if !closed {
        if let (Some(&first), Some(&second)) = (points.first(), points.get(1)) {
            push_cap(first, second, half, style.start_cap, out);
        }
        if count >= 2
            && let (Some(&last), Some(&previous)) = (points.last(), points.get(count - 2))
        {
            push_cap(last, previous, half, style.end_cap, out);
        }
    }
}

/// Emit one join polygon at `current`.
fn push_join(
    previous: Point,
    current: Point,
    next: Point,
    half: f32,
    style: &StrokeStyleRecord,
    out: &mut Vec<Vec<Point>>,
) {
    let incoming = Point::new(current.x - previous.x, current.y - previous.y);
    let outgoing = Point::new(next.x - current.x, next.y - current.y);
    let incoming_length = (incoming.x * incoming.x + incoming.y * incoming.y).sqrt();
    let outgoing_length = (outgoing.x * outgoing.x + outgoing.y * outgoing.y).sqrt();
    if incoming_length <= f32::EPSILON || outgoing_length <= f32::EPSILON {
        return;
    }
    let a = Point::new(incoming.x / incoming_length, incoming.y / incoming_length);
    let b = Point::new(outgoing.x / outgoing_length, outgoing.y / outgoing_length);
    // The join fills the side the polyline turns *away* from, so it needs the
    // normal on that side — the right normal of the incoming and outgoing
    // directions for a positive turn, the left one for a negative turn. Using
    // one side unconditionally leaves a notch on the other.
    let side = if a.x * b.y - a.y * b.x >= 0.0 {
        1.0
    } else {
        -1.0
    };
    let outer_in = Point::new(side * a.y * half, -side * a.x * half);
    let outer_out = Point::new(side * b.y * half, -side * b.x * half);
    let previous_side = Point::new(current.x + outer_in.x, current.y + outer_in.y);
    let next_side = Point::new(current.x + outer_out.x, current.y + outer_out.y);
    match style.line_join {
        JOIN_ROUND => {
            let mut points = vec![current];
            let start_angle = outer_in.y.atan2(outer_in.x);
            let mut delta = outer_out.y.atan2(outer_out.x) - start_angle;
            while delta > std::f32::consts::PI {
                delta -= std::f32::consts::TAU;
            }
            while delta < -std::f32::consts::PI {
                delta += std::f32::consts::TAU;
            }
            let steps = 8_u32;
            for step in 0..=steps {
                let angle = start_angle + delta * (step as f32 / steps as f32);
                points.push(Point::new(
                    current.x + angle.cos() * half,
                    current.y + angle.sin() * half,
                ));
            }
            out.push(ring(points));
        }
        JOIN_BEVEL => out.push(ring(vec![current, previous_side, next_side])),
        _ => {
            // Miter: the bisector tip, clipped to `miterLimit` half-widths —
            // the documented behaviour of a plain miter join.
            let cos_turn = (a.x * b.x + a.y * b.y).clamp(-1.0, 1.0);
            let half_angle = cos_turn.acos() * 0.5;
            let limit = style.miter_limit.max(1.0);
            let miter_length = if half_angle.sin().abs() > 1e-4 {
                half / half_angle.sin()
            } else {
                half * limit
            };
            let bisector = Point::new(outer_in.x + outer_out.x, outer_in.y + outer_out.y);
            let bisector_length = (bisector.x * bisector.x + bisector.y * bisector.y).sqrt();
            if miter_length > half * limit || bisector_length <= f32::EPSILON {
                // Beyond the miter limit Direct2D bevels the join.
                out.push(ring(vec![current, previous_side, next_side]));
                return;
            }
            let tip = Point::new(
                current.x + bisector.x / bisector_length * miter_length,
                current.y + bisector.y / bisector_length * miter_length,
            );
            out.push(ring(vec![current, previous_side, tip, next_side]));
        }
    }
}

/// Emit one cap polygon at `end`, pointing away from `from`.
fn push_cap(end: Point, from: Point, half: f32, cap: u32, out: &mut Vec<Vec<Point>>) {
    let direction = Point::new(end.x - from.x, end.y - from.y);
    let length = (direction.x * direction.x + direction.y * direction.y).sqrt();
    if length <= f32::EPSILON {
        return;
    }
    let ux = direction.x / length;
    let uy = direction.y / length;
    let normal = Point::new(-uy * half, ux * half);
    let left = Point::new(end.x + normal.x, end.y + normal.y);
    let right = Point::new(end.x - normal.x, end.y - normal.y);
    match cap {
        CAP_SQUARE => out.push(ring(vec![
            left,
            Point::new(left.x + ux * half, left.y + uy * half),
            Point::new(right.x + ux * half, right.y + uy * half),
            right,
        ])),
        CAP_ROUND => {
            // A half turn from one side of the end, out along the stroke's own
            // direction, and back to the other side: `normal * cos + u * sin`
            // sweeps the forward semicircle, where a plain angle sweep from
            // `normal` would bulge backwards into the segment.
            let steps = 8_u32;
            let mut points = Vec::with_capacity(steps as usize + 2);
            points.push(end);
            for step in 0..=steps {
                let theta = std::f32::consts::PI * (step as f32 / steps as f32);
                points.push(Point::new(
                    end.x + normal.x * theta.cos() + ux * half * theta.sin(),
                    end.y + normal.y * theta.cos() + uy * half * theta.sin(),
                ));
            }
            out.push(ring(points));
        }
        CAP_TRIANGLE => out.push(ring(vec![
            end,
            left,
            Point::new(end.x + ux * half, end.y + uy * half),
            right,
        ])),
        // Flat: the segment's own quad already covers the square end.
        _ => {}
    }
}

/// A ring wound in the one direction every stroke piece shares, so a nonzero
/// fill unions the pieces instead of cancelling them.
fn ring(points: Vec<Point>) -> Vec<Point> {
    if contour_area(&points) < 0.0 {
        points.into_iter().rev().collect()
    } else {
        points
    }
}

/// A single-segment figure, used when a caller wants a line as a path.
#[must_use]
pub(crate) fn line_figure(a: Point, b: Point) -> Figure {
    Figure {
        start: a,
        segments: vec![Segment::Line(b)],
        closed: false,
    }
}
