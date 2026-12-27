//! The path representation and its measurement: figures, segments, Bezier
//! flattening, bounding boxes, hit testing, area, length and dashing.
//!
//! One representation for every Direct2D geometry — the rectangle, rounded
//! rectangle and ellipse shapes are expanded to explicit segments here — so the
//! renderers, the hit tests and the tessellator cannot disagree about what a
//! geometry covers.

use super::{Matrix, Point, Rect};

/// `D2D1_FILL_MODE_ALTERNATE`.
pub(crate) const FILL_MODE_ALTERNATE: u32 = 0;
/// `D2D1_FILL_MODE_WINDING`.
pub(crate) const FILL_MODE_WINDING: u32 = 1;

/// `D2D1_DEFAULT_FLATTENING_TOLERANCE` — a quarter DIP, which is what every slot
/// taking a tolerance falls back to when the guest passes a non-finite one.
pub(crate) const DEFAULT_TOLERANCE: f32 = 0.25;

/// Deepest a recursive Bezier flattening may go. Twelve halvings put the chord
/// under a thousandth of the control polygon, past which further subdivision
/// costs points and changes no pixel.
const MAX_FLATTEN_DEPTH: u32 = 12;

/// Upper bound on the vertices one flattened figure may produce: a guest can
/// hand a curve that never flattens (a huge radius at a tiny tolerance), and the
/// handler has to stop rather than exhaust memory.
const MAX_FIGURE_POINTS: usize = 65_536;

/// `D2D1_CAP_STYLE` values, as the ABI numbers them.
pub(crate) const CAP_FLAT: u32 = 0;
/// `D2D1_CAP_STYLE_SQUARE`.
pub(crate) const CAP_SQUARE: u32 = 1;
/// `D2D1_CAP_STYLE_ROUND`.
pub(crate) const CAP_ROUND: u32 = 2;
/// `D2D1_CAP_STYLE_TRIANGLE`.
pub(crate) const CAP_TRIANGLE: u32 = 3;
/// `D2D1_LINE_JOIN_MITER`.
pub(crate) const JOIN_MITER: u32 = 0;
/// `D2D1_LINE_JOIN_BEVEL`.
pub(crate) const JOIN_BEVEL: u32 = 1;
/// `D2D1_LINE_JOIN_ROUND`.
pub(crate) const JOIN_ROUND: u32 = 2;

/// One path segment, in the geometry's own space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Segment {
    /// A straight segment to the given endpoint.
    Line(Point),
    /// A quadratic Bezier: one control point and an endpoint.
    Quadratic { control: Point, end: Point },
    /// A cubic Bezier: two control points and an endpoint.
    Cubic { c1: Point, c2: Point, end: Point },
}

impl Segment {
    /// The segment's endpoint.
    #[must_use]
    pub(crate) fn end(self) -> Point {
        match self {
            Self::Line(end) => end,
            Self::Quadratic { end, .. } | Self::Cubic { end, .. } => end,
        }
    }

    /// This segment with `matrix` applied to every point.
    #[must_use]
    pub(crate) fn transformed(self, matrix: &Matrix) -> Self {
        match self {
            Self::Line(end) => Self::Line(end.transform(matrix)),
            Self::Quadratic { control, end } => Self::Quadratic {
                control: control.transform(matrix),
                end: end.transform(matrix),
            },
            Self::Cubic { c1, c2, end } => Self::Cubic {
                c1: c1.transform(matrix),
                c2: c2.transform(matrix),
                end: end.transform(matrix),
            },
        }
    }
}

/// One figure: a start point, its segments, and whether it is closed.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Figure {
    pub(crate) start: Point,
    pub(crate) segments: Vec<Segment>,
    pub(crate) closed: bool,
}

impl Figure {
    /// The point the next appended segment starts from.
    #[must_use]
    pub(crate) fn current_point(&self) -> Point {
        self.segments
            .last()
            .map_or(self.start, |segment| segment.end())
    }

    /// This figure under `matrix`.
    #[must_use]
    pub(crate) fn transformed(&self, matrix: &Matrix) -> Self {
        Self {
            start: self.start.transform(matrix),
            segments: self
                .segments
                .iter()
                .map(|segment| segment.transformed(matrix))
                .collect(),
            closed: self.closed,
        }
    }
}

/// A complete path: its figures and the fill rule they are filled with.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct PathData {
    pub(crate) figures: Vec<Figure>,
    pub(crate) fill_mode: u32,
}

impl PathData {
    /// Total segments across all figures — `ID2D1PathGeometry::GetSegmentCount`.
    ///
    /// A closed figure carries one segment more than it was given: its closing
    /// line, which is a segment like any other to a geometry consumer (which is
    /// why a rectangle geometry reports four).
    #[must_use]
    pub(crate) fn segment_count(&self) -> u32 {
        u32::try_from(
            self.figures
                .iter()
                .map(|figure| figure.segments.len() + usize::from(figure.closed))
                .sum::<usize>(),
        )
        .unwrap_or(u32::MAX)
    }

    /// Figure count — `ID2D1PathGeometry::GetFigureCount`.
    #[must_use]
    pub(crate) fn figure_count(&self) -> u32 {
        u32::try_from(self.figures.len()).unwrap_or(u32::MAX)
    }

    /// Append `other`'s figures to this path.
    pub(crate) fn append(&mut self, other: &Self) {
        self.figures.extend(other.figures.iter().cloned());
    }

    /// This path under `matrix`.
    #[must_use]
    pub(crate) fn transformed(&self, matrix: &Matrix) -> Self {
        Self {
            figures: self
                .figures
                .iter()
                .map(|figure| figure.transformed(matrix))
                .collect(),
            fill_mode: self.fill_mode,
        }
    }
}

// ── the three parametric shapes ────────────────────────────────────────────

/// A rectangle as one closed four-line figure.
#[must_use]
pub(crate) fn rectangle_figure(rect: Rect) -> Figure {
    let (l, t, r, b) = (rect.left, rect.top, rect.right, rect.bottom);
    Figure {
        start: Point::new(l, t),
        segments: vec![
            Segment::Line(Point::new(r, t)),
            Segment::Line(Point::new(r, b)),
            Segment::Line(Point::new(l, b)),
            Segment::Line(Point::new(l, t)),
        ],
        closed: true,
    }
}

/// A rounded rectangle: four edges joined by quarter-ellipse cubic arcs.
///
/// The radii clamp to half the rectangle, which is what Direct2D does with an
/// over-large radius rather than rejecting it.
#[must_use]
pub(crate) fn rounded_rectangle_figure(rect: Rect, radius_x: f32, radius_y: f32) -> Figure {
    let rx = radius_x.abs().min(rect.width() * 0.5).max(0.0);
    let ry = radius_y.abs().min(rect.height() * 0.5).max(0.0);
    if rx <= 0.0 || ry <= 0.0 {
        return rectangle_figure(rect);
    }
    let (l, t, r, b) = (rect.left, rect.top, rect.right, rect.bottom);
    // A quarter circle's control points sit `kappa` of the radius along the
    // tangents at each end.
    let kappa = 0.552_284_8;
    let cx = rx * kappa;
    let cy = ry * kappa;
    Figure {
        start: Point::new(r - rx, t),
        segments: vec![
            Segment::Cubic {
                c1: Point::new(r - rx + cx, t),
                c2: Point::new(r, t + ry - cy),
                end: Point::new(r, t + ry),
            },
            Segment::Line(Point::new(r, b - ry)),
            Segment::Cubic {
                c1: Point::new(r, b - ry + cy),
                c2: Point::new(r - rx + cx, b),
                end: Point::new(r - rx, b),
            },
            Segment::Line(Point::new(l + rx, b)),
            Segment::Cubic {
                c1: Point::new(l + rx - cx, b),
                c2: Point::new(l, b - ry + cy),
                end: Point::new(l, b - ry),
            },
            Segment::Line(Point::new(l, t + ry)),
            Segment::Cubic {
                c1: Point::new(l, t + ry - cy),
                c2: Point::new(l + rx - cx, t),
                end: Point::new(l + rx, t),
            },
            Segment::Line(Point::new(r - rx, t)),
        ],
        closed: true,
    }
}

/// An ellipse as four cubic arcs.
#[must_use]
pub(crate) fn ellipse_figure(center: Point, radius_x: f32, radius_y: f32) -> Figure {
    let rx = radius_x.abs();
    let ry = radius_y.abs();
    let kappa = 0.552_284_8;
    let cx = rx * kappa;
    let cy = ry * kappa;
    let (x, y) = (center.x, center.y);
    Figure {
        start: Point::new(x + rx, y),
        segments: vec![
            Segment::Cubic {
                c1: Point::new(x + rx, y + cy),
                c2: Point::new(x + cx, y + ry),
                end: Point::new(x, y + ry),
            },
            Segment::Cubic {
                c1: Point::new(x - cx, y + ry),
                c2: Point::new(x - rx, y + cy),
                end: Point::new(x - rx, y),
            },
            Segment::Cubic {
                c1: Point::new(x - rx, y - cy),
                c2: Point::new(x - cx, y - ry),
                end: Point::new(x, y - ry),
            },
            Segment::Cubic {
                c1: Point::new(x + cx, y - ry),
                c2: Point::new(x + rx, y - cy),
                end: Point::new(x + rx, y),
            },
        ],
        closed: true,
    }
}

/// A closed contour as a figure of straight segments.
#[must_use]
pub(crate) fn contour_figure(contour: &[Point]) -> Figure {
    let mut points = contour.to_vec();
    while points.len() > 1 && points.first() == points.last() {
        points.pop();
    }
    let start = points.first().copied().unwrap_or_default();
    let mut segments: Vec<Segment> = points
        .iter()
        .skip(1)
        .map(|point| Segment::Line(*point))
        .collect();
    if points.len() >= 2 {
        segments.push(Segment::Line(start));
    }
    Figure {
        start,
        segments,
        closed: true,
    }
}

// ── flattening ─────────────────────────────────────────────────────────────

/// The chord tolerance a caller's value maps to, defending against a
/// zero/negative/`NaN` tolerance arriving from the guest.
#[must_use]
pub(crate) fn normalize_tolerance(tolerance: f32) -> f32 {
    if tolerance.is_finite() && tolerance > 0.0 {
        tolerance.clamp(1e-4, 1024.0)
    } else {
        DEFAULT_TOLERANCE
    }
}

/// Flatten `path` into one polyline per figure.
///
/// A closed figure's polyline repeats its start point as its last vertex, so
/// every consumer can treat a contour as a closed ring without consulting the
/// figure.
#[must_use]
pub(crate) fn flatten_path(path: &PathData, tolerance: f32) -> Vec<Vec<Point>> {
    let tolerance = normalize_tolerance(tolerance);
    path.figures
        .iter()
        .map(|figure| flatten_figure(figure, tolerance))
        .collect()
}

/// Flatten one figure.
#[must_use]
pub(crate) fn flatten_figure(figure: &Figure, tolerance: f32) -> Vec<Point> {
    let mut points = vec![figure.start];
    let mut current = figure.start;
    for segment in &figure.segments {
        match *segment {
            Segment::Line(end) => points.push(end),
            Segment::Quadratic { control, end } => {
                flatten_quadratic(current, control, end, tolerance, &mut points);
            }
            Segment::Cubic { c1, c2, end } => {
                flatten_cubic(current, c1, c2, end, tolerance, &mut points, 0);
            }
        }
        current = segment.end();
        if points.len() >= MAX_FIGURE_POINTS {
            break;
        }
    }
    if figure.closed {
        if points.last().copied() != Some(figure.start) {
            points.push(figure.start);
        }
        // A zero-length closing edge is not a legal contour edge; drop it.
        while points.len() > 2 {
            let last = points.last().copied().unwrap_or_default();
            let previous = points.iter().rev().nth(1).copied().unwrap_or_default();
            if last.distance(previous) > f32::EPSILON {
                break;
            }
            points.pop();
        }
    }
    points
}

/// Flatten a quadratic Bezier by elevating it to a cubic first — one code path
/// for both curves, and the elevation is exact.
fn flatten_quadratic(p0: Point, control: Point, p1: Point, tolerance: f32, out: &mut Vec<Point>) {
    let two_thirds = 2.0 / 3.0;
    let c1 = Point::new(
        p0.x + two_thirds * (control.x - p0.x),
        p0.y + two_thirds * (control.y - p0.y),
    );
    let c2 = Point::new(
        p1.x + two_thirds * (control.x - p1.x),
        p1.y + two_thirds * (control.y - p1.y),
    );
    flatten_cubic(p0, c1, c2, p1, tolerance, out, 0);
}

/// Recursively flatten a cubic Bezier, appending every vertex after `p0`.
fn flatten_cubic(
    p0: Point,
    c1: Point,
    c2: Point,
    p1: Point,
    tolerance: f32,
    out: &mut Vec<Point>,
    depth: u32,
) {
    if depth >= MAX_FLATTEN_DEPTH || is_flat_enough(p0, c1, c2, p1, tolerance) {
        out.push(p1);
        return;
    }
    // de Casteljau at t = 1/2.
    let mid = |a: Point, b: Point| Point::new((a.x + b.x) * 0.5, (a.y + b.y) * 0.5);
    let p01 = mid(p0, c1);
    let p12 = mid(c1, c2);
    let p23 = mid(c2, p1);
    let p012 = mid(p01, p12);
    let p123 = mid(p12, p23);
    let center = mid(p012, p123);
    flatten_cubic(p0, p01, p012, center, tolerance, out, depth + 1);
    flatten_cubic(center, p123, p23, p1, tolerance, out, depth + 1);
}

/// Whether the control polygon deviates from the chord by less than
/// `tolerance` — the flatness test both halves of a subdivision are judged by.
fn is_flat_enough(p0: Point, c1: Point, c2: Point, p1: Point, tolerance: f32) -> bool {
    let chord_x = p1.x - p0.x;
    let chord_y = p1.y - p0.y;
    let chord_length = (chord_x * chord_x + chord_y * chord_y).sqrt();
    let distance = |p: Point| {
        if chord_length <= f32::EPSILON {
            p.distance(p0)
        } else {
            ((p.x - p0.x) * chord_y - (p.y - p0.y) * chord_x).abs() / chord_length
        }
    };
    distance(c1) + distance(c2) <= tolerance
}

// ── measurement ────────────────────────────────────────────────────────────

/// The bounding box of a set of contours.
#[must_use]
pub(crate) fn bounds_of(contours: &[Vec<Point>]) -> Rect {
    let mut bounds: Option<Rect> = None;
    for point in contours.iter().flatten() {
        let unit = Rect {
            left: point.x,
            top: point.y,
            right: point.x,
            bottom: point.y,
        };
        bounds = Some(match bounds {
            Some(current) => current.union(unit),
            None => unit,
        });
    }
    bounds.unwrap_or_default()
}

/// The signed area of a closed contour (positive for the y-down clockwise
/// winding [`contour_figure`] emits).
#[must_use]
pub(crate) fn contour_area(contour: &[Point]) -> f32 {
    if contour.len() < 3 {
        return 0.0;
    }
    let mut doubled = 0.0;
    for index in 0..contour.len() {
        let Some(&a) = contour.get(index) else {
            continue;
        };
        let b = contour
            .get((index + 1) % contour.len())
            .copied()
            .unwrap_or(a);
        doubled += a.x * b.y - b.x * a.y;
    }
    doubled * 0.5
}

/// The filled area of a set of contours: the signed sum, so a hole (a contour
/// wound the other way) subtracts itself from the region containing it.
#[must_use]
pub(crate) fn filled_area(contours: &[Vec<Point>]) -> f32 {
    contours
        .iter()
        .map(|contour| contour_area(contour))
        .sum::<f32>()
        .abs()
}

/// The total length of a set of contours.
#[must_use]
pub(crate) fn contours_length(contours: &[Vec<Point>]) -> f32 {
    let mut total = 0.0;
    for contour in contours {
        for pair in contour.windows(2) {
            if let [a, b] = pair {
                total += a.distance(*b);
            }
        }
    }
    total
}

/// The point and unit tangent a distance `distance` along the contours reaches.
#[must_use]
pub(crate) fn point_at_length(contours: &[Vec<Point>], distance: f32) -> (Point, Point) {
    let mut remaining = distance.max(0.0);
    let mut last = Point::default();
    let mut last_tangent = Point::new(1.0, 0.0);
    for contour in contours {
        for pair in contour.windows(2) {
            let [a, b] = pair else { continue };
            let length = a.distance(*b);
            last = *a;
            if length > f32::EPSILON {
                last_tangent = Point::new((b.x - a.x) / length, (b.y - a.y) / length);
            }
            if remaining <= length {
                let t = if length > f32::EPSILON {
                    remaining / length
                } else {
                    0.0
                };
                return (
                    Point::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t),
                    last_tangent,
                );
            }
            remaining -= length;
        }
    }
    (last, last_tangent)
}

/// The distance from `point` to the segment `(a, b)`.
#[must_use]
pub(crate) fn distance_to_segment(point: Point, a: Point, b: Point) -> f32 {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let length_squared = dx * dx + dy * dy;
    if length_squared <= f32::EPSILON {
        return point.distance(a);
    }
    let t = (((point.x - a.x) * dx + (point.y - a.y) * dy) / length_squared).clamp(0.0, 1.0);
    point.distance(Point::new(a.x + dx * t, a.y + dy * t))
}

/// Whether `point` is within `radius` of any contour edge — the stroke test.
#[must_use]
pub(crate) fn point_near_contours(contours: &[Vec<Point>], point: Point, radius: f32) -> bool {
    let radius = radius.max(0.0);
    for contour in contours {
        let mut previous = match contour.first() {
            Some(p) => *p,
            None => continue,
        };
        for index in 1..contour.len() {
            let Some(&current) = contour.get(index) else {
                continue;
            };
            if distance_to_segment(point, previous, current) <= radius {
                return true;
            }
            previous = current;
        }
    }
    false
}

// ── dashing ────────────────────────────────────────────────────────────────

/// The dash pattern a style's `D2D1_DASH_STYLE` names, in stroke widths.
///
/// `D2D1_DASH_STYLE_CUSTOM` (`5`) means "use `dashes`", which is why the record
/// keeps them; the four presets are the SDK's own tables.
#[must_use]
pub(crate) fn dash_pattern(dash_style: u32, dashes: &[f32]) -> Vec<f32> {
    match dash_style {
        1 => vec![2.0, 2.0],
        2 => vec![1.0, 1.0],
        3 => vec![2.0, 2.0, 1.0, 2.0],
        4 => vec![2.0, 2.0, 1.0, 2.0, 1.0, 2.0],
        5 if !dashes.is_empty() => dashes.to_vec(),
        _ => Vec::new(),
    }
}

/// Split a polyline into the on-runs a dash pattern selects.
///
/// Each run is a fresh open polyline; a closed ring is walked as a ring and
/// every run it produces is open, which is what a dashed closed contour is.
#[must_use]
pub(crate) fn apply_dashes(
    polyline: &[Point],
    pattern: &[f32],
    width: f32,
    offset: f32,
    closed: bool,
) -> Vec<Vec<Point>> {
    let lengths: Vec<f32> = pattern
        .iter()
        .map(|value| (value * width).max(0.0))
        .collect();
    let cycle: f32 = lengths.iter().sum();
    if cycle <= f32::EPSILON || polyline.len() < 2 {
        return vec![polyline.to_vec()];
    }
    let mut ring = polyline.to_vec();
    if closed
        && ring.first() != ring.last()
        && let Some(&first) = ring.first()
    {
        ring.push(first);
    }
    let mut runs = Vec::new();
    let mut index = (offset.max(0.0) as usize) % lengths.len();
    let mut remaining = lengths.get(index).copied().unwrap_or(0.0);
    let mut on = true;
    let mut current: Vec<Point> = Vec::new();
    for pair in ring.windows(2) {
        let [a, b] = pair else { continue };
        let mut length = a.distance(*b);
        if length <= f32::EPSILON {
            continue;
        }
        let mut travelled = 0.0;
        while length - travelled > remaining {
            travelled += remaining;
            let t = travelled / length;
            let split = Point::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t);
            if on {
                if current.is_empty() {
                    current.push(*a);
                }
                current.push(split);
                if current.len() >= 2 {
                    runs.push(std::mem::take(&mut current));
                }
            }
            on = !on;
            index = (index + 1) % lengths.len();
            remaining = lengths.get(index).copied().unwrap_or(1.0).max(1e-3);
            length -= travelled;
            travelled = 0.0;
        }
        remaining -= length;
        if on {
            if current.is_empty() {
                current.push(*a);
            }
            current.push(*b);
        }
    }
    if on && current.len() >= 2 {
        runs.push(current);
    }
    if runs.is_empty() {
        runs.push(polyline.to_vec());
    }
    runs
}
