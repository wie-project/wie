//! The GDI calls that draw a shape with the DC's pen and brush.
//!
//! Every shape becomes a list of points: the brush fills the inside row by row
//! and the pen draws the lines between them, one pixel wide like
//! [`super::dc::handle_line_to`].

use anyhow::Result;

use super::blit::{IRect, fill_area};
use super::dc::line_runs;
use super::state::{STOCK_BLACK_PEN_HANDLE, STOCK_WHITE_BRUSH_HANDLE, brush_color, pen_color};
use crate::guest_memory::{read_i32, read_u32};
use crate::handles::{Hbrush, Hdc, Hpen};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

crate::soft_dispatch::soft_exports! {
    ("arc", arc::<OPEN>),
    ("chord", arc::<CHORD>),
    ("ellipse", ellipse),
    ("pie", arc::<PIE>),
    ("polybezier", poly_bezier),
    ("polygon", polygon),
    ("polyline", polyline),
    ("polylineto", polyline_to),
    ("polypolygon", poly_polygon),
    ("roundrect", round_rect),
}

type Point = (i32, i32);
type Answer = Result<WinApiHandlerResult>;

const OPEN: u8 = 0;
const CHORD: u8 = 1;
const PIE: u8 = 2;

/// More points than any real shape has: the count comes from the guest.
const MAX_POINTS: u32 = 0x1_0000;

fn int(ctx: &mut HandlerContext<'_>, index: usize) -> Result<i32> {
    crate::user32::low_i32(arg(ctx.engine, index)?, "GDI coordinate")
}

fn points(ctx: &mut HandlerContext<'_>, va: u64, count: u32) -> Result<Vec<Point>> {
    (0..u64::from(count.min(MAX_POINTS)))
        .map(|index| {
            let at = va.wrapping_add(index * 8);
            Ok((
                read_i32(ctx.engine, at)?,
                read_i32(ctx.engine, at.wrapping_add(4))?,
            ))
        })
        .collect()
}

/// The `(points, count)` arguments after the DC.
fn point_args(ctx: &mut HandlerContext<'_>) -> Result<Vec<Point>> {
    let va = arg(ctx.engine, 1)?;
    let count = u32::try_from(int(ctx, 2)?).unwrap_or(0);
    points(ctx, va, count)
}

/// Fill the inside of `figures` with the brush, where a point inside an even
/// number of them is outside.
///
/// shortcut: `SetPolyFillMode(WINDING)` fills the same; the two only differ
/// where a figure crosses itself.
fn fill(ctx: &mut HandlerContext<'_>, figures: &[Vec<Point>]) -> Result<()> {
    let hdc = arg(ctx.engine, 0)?;
    let dc = ctx.state.gdi_state().find_dc(Hdc::from(hdc));
    let brush = dc.and_then(|dc| dc.selected_brush);
    let brush = brush.unwrap_or(Hbrush::from(STOCK_WHITE_BRUSH_HANDLE));
    if let Some(color) = brush_color(ctx.state, brush) {
        for row in rows(figures) {
            let _drawn = fill_area(ctx.engine, ctx.state, hdc, row, color)?;
        }
    }
    Ok(())
}

/// The inside of `figures`, one rectangle per run of pixels.
fn rows(figures: &[Vec<Point>]) -> Vec<IRect> {
    /// No surface is larger.
    const LIMIT: i32 = 32_767;
    let heights = figures.iter().flatten().map(|(_, y)| *y);
    let (Some(top), Some(bottom)) = (heights.clone().min(), heights.max()) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for y in top.max(-LIMIT)..bottom.min(LIMIT) {
        // A row is crossed at the middle of its pixels, never at a corner.
        let middle = f64::from(y) + 0.5;
        let mut crossings: Vec<f64> = Vec::new();
        for figure in figures {
            let next = figure.iter().cycle().skip(1);
            for (&(x0, y0), &(x1, y1)) in figure.iter().zip(next) {
                let (y0, y1) = (f64::from(y0), f64::from(y1));
                if (y0 < middle) != (y1 < middle) {
                    let along = (middle - y0) / (y1 - y0);
                    crossings.push(f64::from(x0) + along * (f64::from(x1) - f64::from(x0)));
                }
            }
        }
        crossings.sort_by(f64::total_cmp);
        for pair in crossings.as_chunks::<2>().0 {
            let [left, right] = pair.map(|x| round(x).clamp(-LIMIT, LIMIT));
            if right > left {
                rows.push(IRect::from_xywh(left, y, right - left, 1));
            }
        }
    }
    rows
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "a float cast saturates, and callers clamp"
)]
fn round(value: f64) -> i32 {
    value.round() as i32
}

/// Draw the lines between `points` with the pen, and back to the first one of
/// a closed shape.
fn stroke(ctx: &mut HandlerContext<'_>, points: &[Point], closed: bool) -> Result<()> {
    let hdc = arg(ctx.engine, 0)?;
    let dc = ctx.state.gdi_state().find_dc(Hdc::from(hdc));
    let pen = dc.and_then(|dc| dc.selected_pen);
    let pen = pen.unwrap_or(Hpen::from(STOCK_BLACK_PEN_HANDLE));
    let Some(color) = pen_color(ctx.state, pen) else {
        return Ok(());
    };
    let lines = points.iter().zip(points.iter().skip(1));
    let back = points.last().zip(points.first()).filter(|_| closed);
    for (from, to) in lines.chain(back) {
        for run in line_runs(*from, *to) {
            let _drawn = fill_area(ctx.engine, ctx.state, hdc, run, color)?;
        }
    }
    Ok(())
}

fn closed_shape(ctx: &mut HandlerContext<'_>, figures: &[Vec<Point>]) -> Answer {
    fill(ctx, figures)?;
    for figure in figures {
        stroke(ctx, figure, true)?;
    }
    ctx.finish(1)
}

/// `BOOL Polygon(HDC, const POINT *, int)`.
fn polygon(ctx: &mut HandlerContext<'_>) -> Answer {
    let points = point_args(ctx)?;
    if points.len() < 2 {
        return ctx.finish(0);
    }
    closed_shape(ctx, &[points])
}

/// `BOOL PolyPolygon(HDC, const POINT *, const INT *counts, int)`.
fn poly_polygon(ctx: &mut HandlerContext<'_>) -> Answer {
    let shape = figures(ctx, 1)?;
    closed_shape(ctx, &shape)
}

/// The figures of `(points, counts, figures)`, which lie one behind the other.
fn figures(ctx: &mut HandlerContext<'_>, first: usize) -> Result<Vec<Vec<Point>>> {
    let mut at = arg(ctx.engine, first)?;
    let counts_va = arg(ctx.engine, first + 1)?;
    let figures = u32::try_from(int(ctx, first + 2)?)
        .unwrap_or(0)
        .min(MAX_POINTS);
    let mut shape = Vec::new();
    let mut left = MAX_POINTS;
    for index in 0..u64::from(figures) {
        let count = read_u32(ctx.engine, counts_va.wrapping_add(index * 4))?.min(left);
        left -= count;
        shape.push(points(ctx, at, count)?);
        at = at.wrapping_add(u64::from(count) * 8);
    }
    Ok(shape)
}

/// `BOOL PolyPolyline(HDC, const POINT *, const DWORD *counts, DWORD)`.
pub(super) fn poly_polyline(ctx: &mut HandlerContext<'_>) -> Answer {
    for line in figures(ctx, 1)? {
        stroke(ctx, &line, false)?;
    }
    ctx.finish(1)
}

/// `HRGN CreatePolyPolygonRgn(const POINT *, const INT *counts, int, int mode)`.
pub(super) fn create_poly_polygon_rgn(ctx: &mut HandlerContext<'_>) -> Answer {
    let figures = figures(ctx, 0)?;
    ctx.finish(super::regions::new_region(rows(&figures)))
}

/// `HRGN CreateRoundRectRgn(left, top, right, bottom, width, height)`.
pub(super) fn create_round_rect_rgn(ctx: &mut HandlerContext<'_>) -> Answer {
    let (left, top) = (int(ctx, 0)?, int(ctx, 1)?);
    let (right, bottom) = (int(ctx, 2)?, int(ctx, 3)?);
    let (width, height) = (int(ctx, 4)?, int(ctx, 5)?);
    let shape = rounded(left, top, right, bottom, width, height);
    ctx.finish(super::regions::new_region(rows(&[shape])))
}

/// `BOOL Polyline(HDC, const POINT *, int)`.
fn polyline(ctx: &mut HandlerContext<'_>) -> Answer {
    let points = point_args(ctx)?;
    stroke(ctx, &points, false)?;
    ctx.finish(u64::from(points.len() >= 2))
}

/// `BOOL PolylineTo(HDC, const POINT *, DWORD)`: from the current position,
/// which it moves.
fn polyline_to(ctx: &mut HandlerContext<'_>) -> Answer {
    let mut points = point_args(ctx)?;
    let hdc = arg(ctx.engine, 0)?;
    if let Some(&last) = points.last() {
        let from = super::dc::move_position(ctx.state, hdc, last);
        points.insert(0, from);
        stroke(ctx, &points, false)?;
    }
    ctx.finish(1)
}

/// `BOOL PolyBezier(HDC, const POINT *, DWORD)`: a start, then three points per
/// curve.
fn poly_bezier(ctx: &mut HandlerContext<'_>) -> Answer {
    let points = point_args(ctx)?;
    let Some((&start, rest)) = points.split_first() else {
        return ctx.finish(0);
    };
    let mut line = vec![start];
    for &curve in rest.as_chunks::<3>().0 {
        add_curve(&mut line, curve);
    }
    stroke(ctx, &line, false)?;
    ctx.finish(1)
}

/// Follow a Bézier curve from the end of `line` to the last of these points.
fn add_curve(line: &mut Vec<Point>, [first, second, end]: [Point; 3]) {
    const STEPS: i32 = 32;
    let Some(&from) = line.last() else {
        return;
    };
    for step in 1..=STEPS {
        let t = f64::from(step) / f64::from(STEPS);
        let back = 1.0 - t;
        let at = |a: i32, b: i32, c: i32, d: i32| {
            let [a, b, c, d] = [a, b, c, d].map(f64::from);
            round(
                back.powi(3) * a
                    + 3.0 * back * back * t * b
                    + 3.0 * back * t * t * c
                    + t.powi(3) * d,
            )
        };
        line.push((
            at(from.0, first.0, second.0, end.0),
            at(from.1, first.1, second.1, end.1),
        ));
    }
}

/// `BOOL PolyDraw(HDC, const POINT *, const BYTE *types, int)`: lines and curves
/// from the current position, which it moves.
pub(super) fn poly_draw(ctx: &mut HandlerContext<'_>) -> Answer {
    const CLOSE: u8 = 1;
    const LINE: u8 = 2;
    const CURVE: u8 = 4;
    const MOVE: u8 = 6;
    let hdc = arg(ctx.engine, 0)?;
    let points_va = arg(ctx.engine, 1)?;
    let types_va = arg(ctx.engine, 2)?;
    let count = u32::try_from(int(ctx, 3)?).unwrap_or(0).min(MAX_POINTS);
    let points = points(ctx, points_va, count)?;
    let mut types = vec![0; points.len()];
    crate::guest_memory::read_bytes(ctx.engine, types_va, &mut types)?;
    let Some(&last) = points.last() else {
        return ctx.finish(1);
    };
    let mut line = vec![super::dc::move_position(ctx.state, hdc, last)];
    let mut at = 0;
    while let (Some(&point), Some(&kind)) = (points.get(at), types.get(at)) {
        let mut end = kind;
        match kind & !CLOSE {
            MOVE => {
                stroke(ctx, &line, false)?;
                line = vec![point];
            }
            LINE => line.push(point),
            CURVE => {
                let Some(&[first, second, third]) =
                    points.get(at..).and_then(|rest| rest.first_chunk())
                else {
                    return ctx.finish(0);
                };
                add_curve(&mut line, [first, second, third]);
                at += 2;
                end = types.get(at).copied().unwrap_or(kind);
            }
            _ => return ctx.finish(0),
        }
        if end & CLOSE != 0 {
            stroke(ctx, &line, true)?;
            line.drain(1..);
        }
        at += 1;
    }
    stroke(ctx, &line, false)?;
    ctx.finish(1)
}

/// The bounds of a round shape: its centre and half its size, a pixel less than
/// the rectangle because the right and bottom edges are outside.
struct Oval {
    x: f64,
    y: f64,
    half_width: f64,
    half_height: f64,
}

impl Oval {
    fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        let [left, top, right, bottom] = [left, top, right, bottom].map(f64::from);
        Self {
            x: f64::midpoint(left, right - 1.0),
            y: f64::midpoint(top, bottom - 1.0),
            half_width: (right - 1.0 - left).max(0.0) / 2.0,
            half_height: (bottom - 1.0 - top).max(0.0) / 2.0,
        }
    }

    /// The points from the angle `start` over `sweep`, counterclockwise.
    fn points(&self, start: f64, sweep: f64) -> Vec<Point> {
        // A step of about two pixels.
        let around = std::f64::consts::PI * (self.half_width + self.half_height);
        let steps = round(around * sweep / std::f64::consts::TAU / 2.0).clamp(8, 4096);
        (0..=steps)
            .map(|step| {
                let angle = start + sweep * f64::from(step) / f64::from(steps);
                (
                    round(self.x + self.half_width * angle.cos()),
                    round(self.y - self.half_height * angle.sin()),
                )
            })
            .collect()
    }

    /// The angle at which a line from the centre to `point` leaves the oval.
    fn angle_to(&self, point: Point) -> f64 {
        let across = (f64::from(point.0) - self.x) / self.half_width.max(0.5);
        let up = (self.y - f64::from(point.1)) / self.half_height.max(0.5);
        up.atan2(across)
    }
}

/// `BOOL Ellipse(HDC, int left, int top, int right, int bottom)`.
fn ellipse(ctx: &mut HandlerContext<'_>) -> Answer {
    let oval = Oval::new(int(ctx, 1)?, int(ctx, 2)?, int(ctx, 3)?, int(ctx, 4)?);
    let mut points = oval.points(0.0, std::f64::consts::TAU);
    let _again = points.pop();
    closed_shape(ctx, &[points])
}

/// `BOOL Arc(HDC, left, top, right, bottom, x1, y1, x2, y2)`, counterclockwise
/// from the first point to the second; `Chord` and `Pie` close it.
fn arc<const KIND: u8>(ctx: &mut HandlerContext<'_>) -> Answer {
    let oval = Oval::new(int(ctx, 1)?, int(ctx, 2)?, int(ctx, 3)?, int(ctx, 4)?);
    let start = oval.angle_to((int(ctx, 5)?, int(ctx, 6)?));
    let end = oval.angle_to((int(ctx, 7)?, int(ctx, 8)?));
    let mut sweep = (end - start).rem_euclid(std::f64::consts::TAU);
    if sweep == 0.0 {
        sweep = std::f64::consts::TAU;
    }
    let mut points = oval.points(start, sweep);
    if KIND == OPEN {
        stroke(ctx, &points, false)?;
        return ctx.finish(1);
    }
    if KIND == PIE {
        points.push((round(oval.x), round(oval.y)));
    }
    closed_shape(ctx, &[points])
}

/// `BOOL RoundRect(HDC, left, top, right, bottom, width, height)`, the last two
/// the size of the oval whose quarters are the corners.
fn round_rect(ctx: &mut HandlerContext<'_>) -> Answer {
    let (left, top) = (int(ctx, 1)?, int(ctx, 2)?);
    let (right, bottom) = (int(ctx, 3)?, int(ctx, 4)?);
    let (width, height) = (int(ctx, 5)?, int(ctx, 6)?);
    closed_shape(ctx, &[rounded(left, top, right, bottom, width, height)])
}

fn rounded(left: i32, top: i32, right: i32, bottom: i32, width: i32, height: i32) -> Vec<Point> {
    let size = |size: i32, side: i32| {
        let side = i64::from(side).unsigned_abs();
        i32::try_from(u64::from(size.unsigned_abs()).min(side)).unwrap_or(0)
    };
    let width = size(width, right.saturating_sub(left));
    let height = size(height, bottom.saturating_sub(top));
    let quarter = std::f64::consts::FRAC_PI_2;
    let (far_x, far_y) = (right.saturating_sub(width), bottom.saturating_sub(height));
    // Counterclockwise from the top right one.
    [(far_x, top), (left, top), (left, far_y), (far_x, far_y)]
        .into_iter()
        .zip([0.0, 1.0, 2.0, 3.0])
        .flat_map(|((x, y), corner)| {
            let oval = Oval::new(x, y, x.saturating_add(width), y.saturating_add(height));
            oval.points(corner * quarter, quarter)
        })
        .collect()
}

#[cfg(test)]
#[expect(clippy::expect_used, reason = "tests fail loudly")]
mod tests {
    use super::*;

    fn covered(figures: &[Vec<Point>], x: i32, y: i32) -> bool {
        let rows = rows(figures);
        rows.iter()
            .any(|row| row.top == y && (row.left..row.right).contains(&x))
    }

    #[test]
    fn the_inside_of_a_figure_is_filled_and_a_hole_is_not() {
        let square = |a: i32, b: i32| vec![(a, a), (b, a), (b, b), (a, b)];
        let ring = [square(0, 10), square(3, 7)];
        assert!(covered(&ring, 1, 5) && covered(&ring, 8, 5));
        assert!(!covered(&ring, 5, 5) && !covered(&ring, 10, 5));
        assert!(rows(&[]).is_empty());
        assert!(rows(&[vec![(1, 1)]]).is_empty());
        // A wild coordinate must not take forever.
        assert!(rows(&[vec![(0, i32::MIN), (5, i32::MAX), (9, 0)]]).len() < 70_000);
    }

    #[test]
    fn an_oval_touches_its_edges_and_leaves_out_the_corners() {
        let oval = Oval::new(0, 0, 21, 11).points(0.0, std::f64::consts::TAU);
        let xs = oval.iter().map(|(x, _)| *x);
        let ys = oval.iter().map(|(_, y)| *y);
        assert_eq!((xs.clone().min(), xs.max()), (Some(0), Some(20)));
        assert_eq!((ys.clone().min(), ys.max()), (Some(0), Some(10)));
        let corners = [rounded(0, 0, 40, 40, 20, 20)];
        assert!(!covered(&corners, 0, 0) && !covered(&corners, 38, 38));
        assert!(covered(&corners, 20, 0) && covered(&corners, 1, 20));
        // Up is a quarter turn, although `y` grows downwards.
        let quarter = Oval::new(0, 0, 21, 21).angle_to((10, -50));
        assert!((quarter - std::f64::consts::FRAC_PI_2).abs() < 1e-9);
        assert_eq!(oval.first().expect("points"), &(20, 5));
    }
}
