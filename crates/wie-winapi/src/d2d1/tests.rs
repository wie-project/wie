//! Unit tests for `d2d1.dll`: the twelve exports, the matrix and colour maths,
//! path tessellation and hit testing, the COM object graph, rendering on both
//! backends, the effect DAG, and the `dwrite` glyph rasterizer it draws text
//! with.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use wie_cpu::{CpuEngine, IcedCpu};

use crate::HandlerContext;
use crate::state::{WinApiEnvironment, WinApiState};
use crate::test_support::{test_engine, test_state_with_bump_heap};

use super::brush::{GradientStop, sample_stops};
use super::gpu_backend;
use super::path::{
    FILL_MODE_ALTERNATE, FILL_MODE_WINDING, Figure, PathData, Segment, contours_length,
    ellipse_figure, filled_area, flatten_path, point_at_length, rectangle_figure,
    rounded_rectangle_figure,
};
use super::tessellate::{
    StrokeStyleRecord, ear_clip, fill_span_triangles, point_in_contours, stroke_outline,
};
use super::{
    Color, D2DObject, IFACE_DEVICE_CONTEXT, IFACE_FACTORY, IFACE_FACTORY1, IFACE_GEOMETRY_SINK,
    IFACE_PATH_GEOMETRY, Matrix, Point, Rect,
};

/// A guest address inside the fixture's mapped pages, used as scratch.
const SCRATCH: u64 = 0x2_0000;

/// The fixture heap's guest control block, whose first qword is the bump cursor.
const HEAP_BASE: u64 = 0x2000;

#[cfg(test)]
mod render;

/// One call fixture: the engine, the state, and the argument registers.
struct Fixture {
    engine: IcedCpu,
    state: WinApiState,
}

impl Fixture {
    fn new() -> Self {
        let mut engine = test_engine();
        // The fixture heap's guest control block starts zeroed, and a zero bump
        // cursor is an exhausted heap: every `alloc_ext_com_object` would answer
        // zero. Seed the cursor so the object table has somewhere to live.
        engine
            .mem_write(HEAP_BASE, &HEAP_BASE.to_le_bytes())
            .expect("seed bump cursor");
        Self {
            engine,
            state: test_state_with_bump_heap(),
        }
    }

    /// Write `bytes` at `SCRATCH`.
    fn write(&mut self, bytes: &[u8]) {
        self.write_at(SCRATCH, bytes);
    }

    /// Write `bytes` at `address`.
    fn write_at(&mut self, address: u64, bytes: &[u8]) {
        self.engine.mem_write(address, bytes).expect("guest write");
    }

    /// Write a `D2D1_RECT_F`.
    fn write_rect(&mut self, rect: Rect) {
        self.write(&super::rect_bytes(rect));
    }

    /// Write a `D2D1_MATRIX_3X2_F`.
    fn write_matrix(&mut self, matrix: Matrix) {
        self.write(&super::matrix_bytes(matrix));
    }

    /// `XMM{index}`'s low lane, where Win64 returns a `float`.
    fn read_xmm_f32(&mut self, index: usize) -> f32 {
        let snapshot = self.engine.snapshot_thread_context();
        let raw = snapshot.xmm.get(index).copied().unwrap_or(0);
        f32::from_bits(u32::try_from(raw & u128::from(u32::MAX)).unwrap_or(0))
    }

    /// The four floats a handler returns in `XMM0`/`XMM1`, two per register.
    fn read_returned_color(&mut self) -> [f32; 4] {
        let snapshot = self.engine.snapshot_thread_context();
        let lane = |register: usize, high: bool| -> f32 {
            let raw = snapshot.xmm.get(register).copied().unwrap_or(0);
            let bits = if high {
                u32::try_from((raw >> 32) & u128::from(u32::MAX)).unwrap_or(0)
            } else {
                u32::try_from(raw & u128::from(u32::MAX)).unwrap_or(0)
            };
            f32::from_bits(bits)
        };
        [lane(0, false), lane(0, true), lane(1, false), lane(1, true)]
    }

    /// Dispatch `name` with `args` in the integer registers and `floats` in the
    /// XMM registers, returning the handler's `RAX`.
    fn call(&mut self, name: &str, args: &[u64], floats: &[f32]) -> Result<u64, String> {
        let Self { engine, state } = self;
        let mut slot_args = [0_u64; 8];
        slot_args[..args.len().min(4)].copy_from_slice(&args[..args.len().min(4)]);
        engine.write_rcx(slot_args[0]).ok();
        engine.write_rdx(slot_args[1]).ok();
        engine.write_r8(slot_args[2]).ok();
        engine.write_r9(slot_args[3]).ok();
        // Positions 4+ travel on the stack, at rsp + 0x28 + 8 * (index - 4).
        engine.write_rsp(0x100_FF00).ok();
        for (index, value) in args.iter().enumerate().skip(4) {
            let slot = 0x100_FF00 + 0x28 + 8 * (index as u64 - 4);
            engine
                .mem_write(slot, &value.to_le_bytes())
                .expect("stack argument");
        }
        if !floats.is_empty() {
            let mut snapshot = engine.snapshot_thread_context();
            for (index, value) in floats.iter().enumerate().take(4) {
                if let Some(slot) = snapshot.xmm.get_mut(index) {
                    *slot = u128::from(u64::from(value.to_bits()));
                }
            }
            engine.restore_thread_context(&snapshot);
        }
        let mut ctx = HandlerContext::new(engine, test_environment(), state);
        super::dispatch_d2d1(&mut ctx, name)
            .map_err(|error| error.to_string())?
            .map(|result| result.return_value)
            .ok_or_else(|| format!("{name} did not dispatch"))
    }

    /// Dispatch a vtable slot on interface `iface`.
    fn call_iface(
        &mut self,
        iface: u16,
        slot: u8,
        args: &[u64],
        floats: &[f32],
    ) -> Result<u64, String> {
        let name = format!("ID2D1_{iface:04X}::Slot{slot:03}");
        self.call(&name, args, floats)
    }

    /// Dispatch a vtable slot with `this` as the first argument.
    fn call_on(
        &mut self,
        this: u64,
        iface: u16,
        slot: u8,
        args: &[u64],
        floats: &[f32],
    ) -> Result<u64, String> {
        let mut all = vec![this];
        all.extend_from_slice(args);
        self.call_iface(iface, slot, &all, floats)
    }

    /// Insert a bitmap render target of `width`×`height` directly, so the pixel
    /// assertions do not depend on guest heap layout.
    fn insert_bitmap_target(&mut self, address: u64, width: u32, height: u32) {
        let record = super::render_target::RenderTargetRecord::bitmap(width, height, 96.0, 96.0);
        self.state
            .d2d1()
            .insert(address, D2DObject::RenderTarget(Box::new(record)));
    }

    fn target(&mut self, address: u64) -> &super::render_target::RenderTargetRecord {
        self.state
            .d2d1()
            .render_target(address)
            .expect("target is live")
    }
}

fn test_environment() -> WinApiEnvironment {
    WinApiEnvironment {
        image_base: 0,
        command_line_a_ptr: 0,
        command_line_w_ptr: 0,
        environment_strings_w_ptr: 0,
        module_file_name_a_ptr: 0,
        module_file_name_w_ptr: 0,
        process_heap_handle: 0,
    }
}

// ── the twelve exports ─────────────────────────────────────────────────────

#[test]
fn the_export_census_is_the_twelve_documented_names() {
    let mut names = super::EXPORTS.to_vec();
    names.sort_unstable();
    assert_eq!(names.len(), 12, "d2d1.dll exports twelve functions");
    for name in [
        "d2d1createfactory",
        "d2d1createdevice",
        "d2d1createdevicecontext",
        "d2d1makerotatematrix",
        "d2d1makeskewmatrix",
        "d2d1ismatrixinvertible",
        "d2d1invertmatrix",
        "d2d1convertcolorspace",
        "d2d1sincos",
        "d2d1tan",
        "d2d1vec3length",
        "d2d1computemaximumscalefactor",
    ] {
        assert!(names.contains(&name), "{name} must be in the census");
    }
}

#[test]
fn every_export_dispatches_without_falling_through() {
    for name in super::EXPORTS {
        let mut fixture = Fixture::new();
        // All-zero registers: a handler either answers or rejects the arguments,
        // and either proves the arm exists.
        let outcome = fixture.call(name, &[0, 0, 0, 0], &[0.0]);
        assert!(
            outcome.is_ok(),
            "{name} must reach a handler, got {outcome:?}"
        );
    }
}

/// A `D2D1_POINT_2F` as Windows passes it: both floats in one register.
fn packed(x: f32, y: f32) -> u64 {
    u64::from(y.to_bits()) << 32 | u64::from(x.to_bits())
}

#[test]
fn make_rotate_matrix_rotates_about_its_center() {
    let mut fixture = Fixture::new();
    let out = SCRATCH + 0x100;
    fixture
        .call(
            "d2d1makerotatematrix",
            &[0, packed(10.0, 10.0), out],
            &[90.0],
        )
        .expect("rotate matrix");
    let mut matrix = [0.0_f32; 6];
    let mut bytes = [0_u8; 24];
    fixture
        .engine
        .mem_read(out, &mut bytes)
        .expect("read matrix");
    for (index, slot) in matrix.iter_mut().enumerate() {
        let start = index * 4;
        let mut word = [0_u8; 4];
        word.copy_from_slice(&bytes[start..start + 4]);
        *slot = f32::from_le_bytes(word);
    }
    let matrix = Matrix(matrix);
    // The centre is a fixed point of the rotation.
    let fixed = Point::new(10.0, 10.0).transform(&matrix);
    assert!((fixed.x - 10.0).abs() < 1e-4, "x: {fixed:?}");
    assert!((fixed.y - 10.0).abs() < 1e-4, "y: {fixed:?}");
    // A point one unit to the right lands one unit *below* in a y-down space.
    let rotated = Point::new(11.0, 10.0).transform(&matrix);
    assert!((rotated.x - 10.0).abs() < 1e-4, "x: {rotated:?}");
    assert!((rotated.y - 11.0).abs() < 1e-4, "y: {rotated:?}");
}

#[test]
fn make_skew_matrix_shears_about_its_center() {
    let mut fixture = Fixture::new();
    let out = SCRATCH + 0x100;
    fixture
        .call(
            "d2d1makeskewmatrix",
            &[0, 0, packed(10.0, 10.0), out],
            &[45.0, 0.0],
        )
        .expect("skew matrix");
    let mut bytes = [0_u8; 24];
    fixture
        .engine
        .mem_read(out, &mut bytes)
        .expect("read matrix");
    let mut matrix = [0.0_f32; 6];
    for (index, slot) in matrix.iter_mut().enumerate() {
        let start = index * 4;
        let mut word = [0_u8; 4];
        word.copy_from_slice(&bytes[start..start + 4]);
        *slot = f32::from_le_bytes(word);
    }
    let matrix = Matrix(matrix);
    // The centre is a fixed point of the shear.
    let fixed = Point::new(10.0, 10.0).transform(&matrix);
    assert!((fixed.x - 10.0).abs() < 1e-4, "x: {fixed:?}");
    assert!((fixed.y - 10.0).abs() < 1e-4, "y: {fixed:?}");
    // `angleX` shears y in terms of x: one unit to the right, one unit down.
    let skewed = Point::new(11.0, 10.0).transform(&matrix);
    assert!((skewed.x - 11.0).abs() < 1e-4, "x: {skewed:?}");
    assert!((skewed.y - 11.0).abs() < 1e-4, "y: {skewed:?}");
    // With `angleY` zero a point straight above the centre only moves with the
    // y it already had, which this shear leaves alone.
    let above = Point::new(10.0, 11.0).transform(&matrix);
    assert!((above.x - 10.0).abs() < 1e-4, "x: {above:?}");
    assert!((above.y - 11.0).abs() < 1e-4, "y: {above:?}");
}

#[test]
fn invert_matrix_round_trips_and_reports_the_singular_case() {
    let mut fixture = Fixture::new();
    let matrix = Matrix([2.0, 0.0, 0.0, 2.0, 5.0, 7.0]);
    fixture.write_matrix(matrix);
    let answered = fixture
        .call("d2d1ismatrixinvertible", &[SCRATCH], &[])
        .expect("is invertible");
    assert_eq!(answered, 1);
    let inverted = fixture
        .call("d2d1invertmatrix", &[SCRATCH], &[])
        .expect("invert");
    assert_eq!(inverted, 1);
    let mut bytes = [0_u8; 24];
    fixture.engine.mem_read(SCRATCH, &mut bytes).expect("read");
    let mut values = [0.0_f32; 6];
    for (index, slot) in values.iter_mut().enumerate() {
        let start = index * 4;
        let mut word = [0_u8; 4];
        word.copy_from_slice(&bytes[start..start + 4]);
        *slot = f32::from_le_bytes(word);
    }
    let round_trip = matrix.mul(Matrix(values));
    assert!((round_trip.0[0] - 1.0).abs() < 1e-4);
    assert!((round_trip.0[3] - 1.0).abs() < 1e-4);
    assert!(round_trip.0[4].abs() < 1e-4, "{:?}", round_trip.0);
    assert!(round_trip.0[5].abs() < 1e-4, "{:?}", round_trip.0);

    // A singular matrix reports itself and is left alone.
    let singular = Matrix([1.0, 2.0, 2.0, 4.0, 0.0, 0.0]);
    fixture.write_matrix(singular);
    assert_eq!(
        fixture
            .call("d2d1ismatrixinvertible", &[SCRATCH], &[])
            .expect("is invertible"),
        0
    );
    assert_eq!(
        fixture
            .call("d2d1invertmatrix", &[SCRATCH], &[])
            .expect("invert"),
        0
    );
}

#[test]
fn the_scalar_exports_answer_their_mathematics() {
    let mut fixture = Fixture::new();
    let sin_out = SCRATCH;
    let cos_out = SCRATCH + 0x10;
    fixture
        .call(
            "d2d1sincos",
            &[0, sin_out, cos_out],
            &[std::f32::consts::FRAC_PI_2],
        )
        .expect("sin cos");
    let mut bytes = [0_u8; 4];
    fixture.engine.mem_read(sin_out, &mut bytes).expect("sin");
    assert!((f32::from_le_bytes(bytes) - 1.0).abs() < 1e-5);
    fixture.engine.mem_read(cos_out, &mut bytes).expect("cos");
    assert!(f32::from_le_bytes(bytes).abs() < 1e-5);

    let tangent = fixture.call("d2d1tan", &[0], &[0.0]).expect("tan");
    assert_eq!(tangent, 0, "a float return is not an HRESULT");
    assert!(fixture.read_xmm_f32(0).abs() < 1e-6, "tan(0) is zero");

    let length = fixture
        .call("d2d1vec3length", &[0, 0, 0], &[3.0, 4.0, 0.0])
        .expect("length");
    assert_eq!(length, 0);
    assert!((fixture.read_xmm_f32(0) - 5.0).abs() < 1e-5);

    let matrix = Matrix([2.0, 0.0, 0.0, 3.0, 0.0, 0.0]);
    fixture.write_matrix(matrix);
    let factor = fixture
        .call("d2d1computemaximumscalefactor", &[SCRATCH], &[])
        .expect("scale factor");
    assert_eq!(factor, 0);
    // The largest singular value of a 2x3 diagonal is 3.
    assert!((fixture.read_xmm_f32(0) - 3.0).abs() < 1e-4);
    assert!((matrix.maximum_scale_factor() - 3.0).abs() < 1e-4);
}

#[test]
fn convert_color_space_maps_srgb_to_scrgb_and_back() {
    let mut fixture = Fixture::new();
    fixture.write(&super::color_bytes(Color {
        r: 1.0,
        g: 0.5,
        b: 0.25,
        a: 1.0,
    }));
    // A `D2D1_COLOR_F` comes back by value, packed two floats per XMM register.
    fixture
        .call("d2d1convertcolorspace", &[1, 2, SCRATCH], &[])
        .expect("srgb to scrgb");
    let linear = fixture.read_returned_color();
    assert!((linear[0] - 1.0).abs() < 1e-4, "{linear:?}");
    assert!(linear[1] < 0.5, "0.5 sRGB is darker in linear light");
    assert!(linear[1] > 0.2, "and not by much: {linear:?}");
    assert!((linear[3] - 1.0).abs() < 1e-4, "alpha is untouched");

    fixture.write(&super::color_bytes(Color {
        r: linear[0],
        g: linear[1],
        b: linear[2],
        a: linear[3],
    }));
    fixture
        .call("d2d1convertcolorspace", &[2, 1, SCRATCH], &[])
        .expect("scrgb to srgb");
    let encoded = fixture.read_returned_color();
    assert!((encoded[1] - 0.5).abs() < 1e-3, "{encoded:?}");
}

// ── path geometry ──────────────────────────────────────────────────────────

#[test]
fn flattening_a_cubic_stays_within_its_tolerance() {
    let path = PathData {
        figures: vec![Figure {
            start: Point::new(0.0, 0.0),
            segments: vec![Segment::Cubic {
                c1: Point::new(0.0, 100.0),
                c2: Point::new(100.0, 100.0),
                end: Point::new(100.0, 0.0),
            }],
            closed: false,
        }],
        fill_mode: FILL_MODE_ALTERNATE,
    };
    let tight = flatten_path(&path, 0.05);
    let loose = flatten_path(&path, 2.0);
    assert_eq!(tight.len(), 1);
    assert!(
        tight[0].len() > loose[0].len(),
        "a tighter tolerance yields more vertices"
    );
    // Every vertex of the tight polyline is on the curve, and the polyline's
    // chord stays near the analytic curve: the endpoints are exact.
    assert_eq!(tight[0].first().copied(), Some(Point::new(0.0, 0.0)));
    assert_eq!(tight[0].last().copied(), Some(Point::new(100.0, 0.0)));
    // The curve's midpoint is (50, 75) for this control polygon.
    let middle = tight[0][tight[0].len() / 2];
    assert!((middle.x - 50.0).abs() < 5.0, "{middle:?}");
    assert!((middle.y - 75.0).abs() < 5.0, "{middle:?}");
}

#[test]
fn ear_clipping_triangulates_a_square_into_two_triangles() {
    let square = vec![
        Point::new(0.0, 0.0),
        Point::new(10.0, 0.0),
        Point::new(10.0, 10.0),
        Point::new(0.0, 10.0),
        Point::new(0.0, 0.0),
    ];
    let triangles = ear_clip(&square);
    assert_eq!(triangles.len(), 2, "a quad is two triangles");

    // A degenerate contour produces nothing rather than zero-area triangles.
    let line = vec![Point::new(0.0, 0.0), Point::new(1.0, 1.0)];
    assert!(ear_clip(&line).is_empty());
    let area: f32 = triangles
        .iter()
        .map(|[a, b, c]| ((b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)).abs() * 0.5)
        .sum();
    assert!(
        (area - 100.0).abs() < 1e-3,
        "the triangles tile the square: {area}"
    );
}

#[test]
fn fill_spans_resolve_the_winding_and_even_odd_rules() {
    // An outer square wound one way and a smaller inner square wound the same
    // way: nonzero keeps the hole out of the winding, so the middle is filled.
    let outer = vec![
        Point::new(0.0, 0.0),
        Point::new(20.0, 0.0),
        Point::new(20.0, 20.0),
        Point::new(0.0, 20.0),
        Point::new(0.0, 0.0),
    ];
    let mut inner = vec![
        Point::new(5.0, 5.0),
        Point::new(15.0, 5.0),
        Point::new(15.0, 15.0),
        Point::new(5.0, 15.0),
        Point::new(5.0, 5.0),
    ];
    let winding = vec![outer.clone(), inner.clone()];
    assert!(
        point_in_contours(&winding, Point::new(10.0, 10.0), FILL_MODE_WINDING),
        "nonzero keeps a same-wound inner ring filled"
    );

    // Wound the other way it subtracts itself: the middle is a hole.
    inner.reverse();
    let hole = vec![outer.clone(), inner.clone()];
    assert!(
        !point_in_contours(&hole, Point::new(10.0, 10.0), FILL_MODE_WINDING),
        "an oppositely wound ring cancels"
    );
    assert!(point_in_contours(
        &hole,
        Point::new(1.0, 10.0),
        FILL_MODE_WINDING
    ));
    // Alternating ignores winding entirely: the overlap is a hole either way.
    assert!(!point_in_contours(
        &hole,
        Point::new(10.0, 10.0),
        FILL_MODE_ALTERNATE
    ));

    let triangles = fill_span_triangles(&hole, FILL_MODE_WINDING, 1.0);
    assert!(!triangles.is_empty(), "the region tessellates");
    // No triangle may cover the hole's centre.
    for triangle in &triangles {
        assert!(
            !gpu_backend::point_in_triangle(Point::new(10.5, 10.5), triangle),
            "a fill triangle covers the hole"
        );
    }
}

#[test]
fn stroke_expansion_covers_the_stroke_width() {
    let path = PathData {
        figures: vec![super::tessellate::line_figure(
            Point::new(0.0, 0.0),
            Point::new(20.0, 0.0),
        )],
        fill_mode: FILL_MODE_ALTERNATE,
    };
    let style = StrokeStyleRecord::default();
    let outline = stroke_outline(&path, &style, 4.0, 0.25);
    let contours = flatten_path(&outline, 0.25);
    assert!(!contours.is_empty(), "the stroke expands to contour pieces");
    // The stroke is four pixels wide, so a point 1.9 above the centreline is
    // inside it and 2.1 is not.
    assert!(point_in_contours(
        &contours,
        Point::new(10.0, 1.9),
        FILL_MODE_WINDING
    ));
    assert!(!point_in_contours(
        &contours,
        Point::new(10.0, 2.1),
        FILL_MODE_WINDING
    ));
    // Past the end cap (flat by default) nothing is covered.
    assert!(!point_in_contours(
        &contours,
        Point::new(21.0, 0.0),
        FILL_MODE_WINDING
    ));

    // A round cap extends the stroke by half its width.
    let round = StrokeStyleRecord {
        start_cap: super::path::CAP_ROUND,
        end_cap: super::path::CAP_ROUND,
        ..StrokeStyleRecord::default()
    };
    let rounded = flatten_path(&stroke_outline(&path, &round, 4.0, 0.25), 0.25);
    assert!(
        point_in_contours(&rounded, Point::new(21.0, 0.0), FILL_MODE_WINDING),
        "a round cap covers the end"
    );
}

#[test]
fn bounds_area_and_length_agree_with_the_shape() {
    let path = PathData {
        figures: vec![rectangle_figure(Rect {
            left: 0.0,
            top: 0.0,
            right: 10.0,
            bottom: 4.0,
        })],
        fill_mode: FILL_MODE_ALTERNATE,
    };
    let contours = flatten_path(&path, 0.1);
    let bounds = super::path::bounds_of(&contours);
    assert_eq!(bounds.left, 0.0);
    assert_eq!(bounds.right, 10.0);
    assert_eq!(bounds.bottom, 4.0);
    assert!((filled_area(&contours) - 40.0).abs() < 1e-3);
    assert!((contours_length(&contours) - 28.0).abs() < 1e-3);

    // Point-at-length walks the perimeter: a quarter of the way round a 10x4
    // box is (7, 0).
    let (point, tangent) = point_at_length(&contours, 7.0);
    assert!((point.x - 7.0).abs() < 1e-3, "{point:?}");
    assert!(point.y.abs() < 1e-3, "{point:?}");
    assert!((tangent.x - 1.0).abs() < 1e-3, "{tangent:?}");

    // An ellipse's area is pi*a*b.
    let ellipse = PathData {
        figures: vec![ellipse_figure(Point::new(0.0, 0.0), 10.0, 5.0)],
        fill_mode: FILL_MODE_ALTERNATE,
    };
    let area = filled_area(&flatten_path(&ellipse, 0.01));
    let expected = std::f32::consts::PI * 10.0 * 5.0;
    assert!(
        (area - expected).abs() / expected < 0.01,
        "{area} vs {expected}"
    );

    // A rounded rectangle is the rectangle minus the four corners' excess.
    let rounded = PathData {
        figures: vec![rounded_rectangle_figure(
            Rect {
                left: 0.0,
                top: 0.0,
                right: 10.0,
                bottom: 10.0,
            },
            2.0,
            2.0,
        )],
        fill_mode: FILL_MODE_ALTERNATE,
    };
    let area = filled_area(&flatten_path(&rounded, 0.01));
    let expected = 100.0 - (4.0 - std::f32::consts::PI) * 4.0;
    assert!((area - expected).abs() < 0.2, "{area} vs {expected}");
}

#[test]
fn gradient_stops_interpolate_and_extend() {
    let stops = vec![
        GradientStop {
            position: 0.0,
            color: Color::from_rgba8(255, 0, 0, 255),
        },
        GradientStop {
            position: 1.0,
            color: Color::from_rgba8(0, 0, 255, 255),
        },
    ];
    // Fully saturated at both ends, 50/50 in the middle.
    assert_eq!(sample_stops(&stops, 0.0, 1.0) & 0x00FF_FFFF, 0x00FF_0000);
    assert_eq!(sample_stops(&stops, 1.0, 1.0) & 0x00FF_FFFF, 0x0000_00FF);
    let middle = sample_stops(&stops, 0.5, 1.0);
    let red = (middle >> 16) & 0xFF;
    let blue = middle & 0xFF;
    assert!(
        red.abs_diff(blue) <= 1,
        "halfway is half red, half blue: {middle:#010x}"
    );
    // Out of range clamps to the end stop rather than wrapping.
    assert_eq!(
        sample_stops(&stops, -2.0, 1.0),
        sample_stops(&stops, 0.0, 1.0)
    );
    assert_eq!(
        sample_stops(&stops, 3.0, 1.0),
        sample_stops(&stops, 1.0, 1.0)
    );
    // Opacity scales the alpha, which premultiplies every channel. 255 * 0.5
    // rounds up to 128, not down to 127.
    let translucent = sample_stops(&stops, 0.0, 0.5);
    assert_eq!((translucent >> 24) & 0xFF, 128);
}

// ── the object graph over the vtable ───────────────────────────────────────

#[test]
fn create_factory_hands_back_a_live_factory() {
    let mut fixture = Fixture::new();
    // riid = IID_IUnknown, so the 1.0 factory is created.
    fixture.write(&super::IID_UNKNOWN);
    let riid = SCRATCH;
    let out = SCRATCH + 0x100;
    let hr = fixture
        .call("d2d1createfactory", &[0, riid, 0, out], &[])
        .expect("create factory");
    assert_eq!(hr, 0, "S_OK");
    fixture
        .engine
        .mem_read(out, &mut [0_u8; 8])
        .expect("read out");
    let mut bytes = [0_u8; 8];
    fixture
        .engine
        .mem_read(out, &mut bytes)
        .expect("read object");
    let factory = u64::from_le_bytes(bytes);
    assert_ne!(factory, 0);
    assert_eq!(fixture.state.d2d1().iface(factory), Some(IFACE_FACTORY));

    // The factory answers its own IID and IUnknown, and refuses anything else.
    fixture.write(&super::IID_UNKNOWN);
    let iid = SCRATCH;
    let ppv = SCRATCH + 0x100;
    let hr = fixture
        .call_on(factory, IFACE_FACTORY, 0, &[iid, ppv], &[])
        .expect("query interface");
    assert_eq!(hr, 0);
    let mut refused = [0x11_u8; 16];
    refused[0] = 0x99;
    fixture.write(&refused);
    assert_eq!(
        fixture
            .call_on(factory, IFACE_FACTORY, 0, &[iid, ppv], &[])
            .expect("query interface"),
        super::E_NOINTERFACE
    );

    // Release drops the object from the table. The successful QueryInterface
    // above took its own reference, so the first Release leaves one behind.
    let refs = fixture
        .call_on(factory, IFACE_FACTORY, 2, &[], &[])
        .expect("release");
    assert_eq!(refs, 1);
    assert_eq!(fixture.state.d2d1().live_objects(), 1);
    let refs = fixture
        .call_on(factory, IFACE_FACTORY, 2, &[], &[])
        .expect("release");
    assert_eq!(refs, 0);
    assert_eq!(fixture.state.d2d1().live_objects(), 0);
}

#[test]
fn a_factory1_is_created_for_its_iid_and_a_device_comes_from_it() {
    let mut fixture = Fixture::new();
    let iid = super::iid_of(IFACE_FACTORY1).expect("factory1 iid");
    fixture.write(&iid);
    let riid = SCRATCH;
    let out = SCRATCH + 0x100;
    assert_eq!(
        fixture
            .call("d2d1createfactory", &[0, riid, 0, out], &[])
            .expect("create factory"),
        0
    );
    let mut bytes = [0_u8; 8];
    fixture.engine.mem_read(out, &mut bytes).expect("read");
    let factory = u64::from_le_bytes(bytes);
    assert_eq!(fixture.state.d2d1().iface(factory), Some(IFACE_FACTORY1));

    // Slot 17 of a factory1 is CreateDevice.
    let device_out = SCRATCH + 0x200;
    assert_eq!(
        fixture
            .call_on(factory, IFACE_FACTORY1, 17, &[0, device_out], &[])
            .expect("create device"),
        0
    );
    fixture
        .engine
        .mem_read(device_out, &mut bytes)
        .expect("read");
    let device = u64::from_le_bytes(bytes);
    assert_ne!(device, 0);
    assert_eq!(
        fixture.state.d2d1().iface(device),
        Some(super::IFACE_DEVICE)
    );
    // A device's slot 3 creates a device context.
    let context_out = SCRATCH + 0x300;
    assert_eq!(
        fixture
            .call_on(device, super::IFACE_DEVICE, 4, &[0, context_out], &[])
            .expect("create device context"),
        0
    );
    fixture
        .engine
        .mem_read(context_out, &mut bytes)
        .expect("read");
    let context = u64::from_le_bytes(bytes);
    assert_eq!(
        fixture.state.d2d1().iface(context),
        Some(IFACE_DEVICE_CONTEXT)
    );
}

#[test]
fn a_path_geometry_built_through_its_sink_measures_itself() {
    let mut fixture = Fixture::new();
    let iid = super::IID_UNKNOWN;
    fixture.write(&iid);
    let out = SCRATCH + 0x100;
    fixture
        .call("d2d1createfactory", &[0, SCRATCH, 0, out], &[])
        .expect("factory");
    let mut bytes = [0_u8; 8];
    fixture.engine.mem_read(out, &mut bytes).expect("read");
    let factory = u64::from_le_bytes(bytes);

    // Slot 10: CreatePathGeometry.
    let geometry_out = SCRATCH + 0x200;
    assert_eq!(
        fixture
            .call_on(factory, IFACE_FACTORY, 10, &[geometry_out], &[])
            .expect("create path"),
        0
    );
    fixture
        .engine
        .mem_read(geometry_out, &mut bytes)
        .expect("read");
    let path = u64::from_le_bytes(bytes);
    assert_eq!(fixture.state.d2d1().iface(path), Some(IFACE_PATH_GEOMETRY));

    // Slot 17: Open, which hands back one of this module's sinks.
    let sink_out = SCRATCH + 0x300;
    assert_eq!(
        fixture
            .call_on(path, IFACE_PATH_GEOMETRY, 17, &[sink_out], &[])
            .expect("open"),
        0
    );
    fixture.engine.mem_read(sink_out, &mut bytes).expect("read");
    let sink = u64::from_le_bytes(bytes);
    assert_eq!(fixture.state.d2d1().iface(sink), Some(IFACE_GEOMETRY_SINK));

    // BeginFigure at (0,0), three AddLine calls, EndFigure(closed), Close.
    assert_eq!(
        fixture
            .call_on(sink, IFACE_GEOMETRY_SINK, 5, &[packed(0.0, 0.0), 1], &[])
            .expect("begin figure"),
        0
    );
    for corner in [(10.0_f32, 0.0_f32), (10.0, 10.0), (0.0, 10.0)] {
        assert_eq!(
            fixture
                .call_on(
                    sink,
                    IFACE_GEOMETRY_SINK,
                    10,
                    &[packed(corner.0, corner.1)],
                    &[]
                )
                .expect("add line"),
            0
        );
    }
    assert_eq!(
        fixture
            .call_on(sink, IFACE_GEOMETRY_SINK, 8, &[1], &[])
            .expect("end figure"),
        0
    );
    assert_eq!(
        fixture
            .call_on(sink, IFACE_GEOMETRY_SINK, 9, &[], &[])
            .expect("close"),
        0
    );

    // The committed path reports three segments and one figure.
    let count_out = SCRATCH + 0x400;
    fixture
        .call_on(path, IFACE_PATH_GEOMETRY, 19, &[count_out], &[])
        .expect("segment count");
    let mut word = [0_u8; 4];
    fixture.engine.mem_read(count_out, &mut word).expect("read");
    assert_eq!(u32::from_le_bytes(word), 4, "four closing lines");

    // ComputeArea (slot 13) reports the square's 100 units.
    let area_out = SCRATCH + 0x500;
    assert_eq!(
        fixture
            .call_on(path, IFACE_PATH_GEOMETRY, 13, &[0, 0, area_out], &[])
            .expect("compute area"),
        0
    );
    let mut area = [0_u8; 4];
    fixture.engine.mem_read(area_out, &mut area).expect("read");
    assert!((f32::from_le_bytes(area) - 100.0).abs() < 1e-3);

    // FillContainsPoint (slot 7) accepts the middle and rejects a corner outside.
    let contains_out = SCRATCH + 0x600;
    fixture
        .call_on(
            path,
            IFACE_PATH_GEOMETRY,
            7,
            &[packed(5.0, 5.0), 0, 0, contains_out],
            &[0.25],
        )
        .expect("fill contains");
    let mut value = [0_u8; 4];
    fixture
        .engine
        .mem_read(contains_out, &mut value)
        .expect("read");
    assert_eq!(u32::from_le_bytes(value), 1);
    fixture
        .call_on(
            path,
            IFACE_PATH_GEOMETRY,
            7,
            &[packed(15.0, 5.0), 0, 0, contains_out],
            &[0.25],
        )
        .expect("fill contains");
    fixture
        .engine
        .mem_read(contains_out, &mut value)
        .expect("read");
    assert_eq!(u32::from_le_bytes(value), 0);

    // GetBounds (slot 4) reports the square.
    let bounds_out = SCRATCH + 0x700;
    fixture
        .call_on(path, IFACE_PATH_GEOMETRY, 4, &[0, bounds_out], &[])
        .expect("bounds");
    let mut bounds = [0_u8; 16];
    fixture
        .engine
        .mem_read(bounds_out, &mut bounds)
        .expect("read");
    let mut values = [0.0_f32; 4];
    for (index, slot) in values.iter_mut().enumerate() {
        let start = index * 4;
        let mut word = [0_u8; 4];
        word.copy_from_slice(&bounds[start..start + 4]);
        *slot = f32::from_le_bytes(word);
    }
    assert!((values[2] - 10.0).abs() < 1e-3, "{values:?}");
    assert!((values[3] - 10.0).abs() < 1e-3, "{values:?}");
}

#[test]
fn a_rectangle_geometry_reports_the_rect_it_was_built_with() {
    let mut fixture = Fixture::new();
    fixture.write(&super::IID_UNKNOWN);
    let out = SCRATCH + 0x100;
    fixture
        .call("d2d1createfactory", &[0, SCRATCH, 0, out], &[])
        .expect("factory");
    let mut bytes = [0_u8; 8];
    fixture.engine.mem_read(out, &mut bytes).expect("read");
    let factory = u64::from_le_bytes(bytes);

    let rect = Rect {
        left: 2.0,
        top: 3.0,
        right: 12.0,
        bottom: 8.0,
    };
    fixture.write(&super::rect_bytes(rect));
    let rect_ptr = SCRATCH;
    let geometry_out = SCRATCH + 0x200;
    assert_eq!(
        fixture
            .call_on(factory, IFACE_FACTORY, 5, &[rect_ptr, geometry_out], &[])
            .expect("create rectangle"),
        0
    );
    fixture
        .engine
        .mem_read(geometry_out, &mut bytes)
        .expect("read");
    let geometry = u64::from_le_bytes(bytes);
    assert_eq!(
        fixture.state.d2d1().iface(geometry),
        Some(super::IFACE_RECTANGLE_GEOMETRY)
    );

    // ComputeArea over the rectangle.
    let area_out = SCRATCH + 0x300;
    fixture
        .call_on(
            geometry,
            super::IFACE_RECTANGLE_GEOMETRY,
            13,
            &[0, 0, area_out],
            &[],
        )
        .expect("area");
    let mut area = [0_u8; 4];
    fixture.engine.mem_read(area_out, &mut area).expect("read");
    assert!((f32::from_le_bytes(area) - 50.0).abs() < 1e-3);

    // A transformed geometry scales the area by the determinant.
    let matrix = Matrix([2.0, 0.0, 0.0, 2.0, 0.0, 0.0]);
    fixture.write_matrix(matrix);
    let matrix_ptr = SCRATCH;
    let transformed_out = SCRATCH + 0x400;
    assert_eq!(
        fixture
            .call_on(
                factory,
                IFACE_FACTORY,
                9,
                &[geometry, matrix_ptr, transformed_out],
                &[]
            )
            .expect("create transformed"),
        0
    );
    fixture
        .engine
        .mem_read(transformed_out, &mut bytes)
        .expect("read");
    let transformed = u64::from_le_bytes(bytes);
    fixture
        .call_on(
            transformed,
            super::IFACE_TRANSFORMED_GEOMETRY,
            13,
            &[0, 0, area_out],
            &[],
        )
        .expect("area");
    fixture.engine.mem_read(area_out, &mut area).expect("read");
    assert!((f32::from_le_bytes(area) - 200.0).abs() < 1e-3);
}

// ── the dwrite glyph rasterizer ───────────────────────────────────────────

#[test]
fn the_glyph_rasterizer_produces_a_coverage_mask() {
    let mask = crate::dwrite::glyph_mask("Segoe UI", 400, 0, 5, 32.0, 0);
    // A host with no fonts cannot rasterize; that is a skip, not a failure.
    let Some(_) = mask else {
        return;
    };
    let mask = mask.expect("the mask above");
    // `.notdef` is the glyph id 0 in every face: it has an advance and, in a
    // real face, a box outline.
    assert!(mask.advance > 0.0 || mask.width == 0);
    if mask.width > 0 {
        assert_eq!(
            mask.coverage.len(),
            (mask.width as usize).saturating_mul(mask.height as usize)
        );
        assert!(
            mask.coverage.iter().any(|value| *value > 0),
            "the mask has ink"
        );
    }
}

#[test]
fn the_glyph_rasterizer_advances_match_the_glyph_advance_helper() {
    // The advance the mask carries and the one the helper reports must be the
    // same number, or a text layout and its glyph masks would disagree.
    let glyph = crate::dwrite::glyph_index_for("Segoe UI", 400, 0, 5, 'A');
    let advance = crate::dwrite::glyph_advance("Segoe UI", 400, 0, 5, 24.0, glyph);
    let Some(mask) = crate::dwrite::glyph_mask("Segoe UI", 400, 0, 5, 24.0, glyph) else {
        return;
    };
    assert!(
        (mask.advance - advance).abs() < 1e-3,
        "{} vs {advance}",
        mask.advance
    );
}

// ── WIC bitmap render targets ──────────────────────────────────────────────

/// `CreateWicBitmapRenderTarget` end to end, against a hand-assembled
/// `IWICBitmap` in guest memory.
///
/// The bitmap's COM methods are real guest code, so these tests run the whole
/// re-entry loop: dispatch a slot, step the engine through whatever guest
/// function the handler asked for until it returns into the export's fake VA,
/// and dispatch again. The stub witnesses below record what the handler did.
mod wic {
    use super::*;

    /// The export VA a WIC handler is entered at; the tests step the engine, so
    /// nothing has to be mapped there.
    const EXPORT_VA: u64 = 0x7FFF_0000_0000_0131;

    /// The guest address a finished handler returns to.
    const DONE: u64 = 0xC0FF_EE00;

    /// The stack `test_engine` enters handlers on.
    const STACK_TOP: u64 = 0x100_FF00;

    /// The guest `IWICBitmap` object.
    const BITMAP: u64 = 0x8_0000;
    /// Its vtable.
    const BITMAP_VTABLE: u64 = 0x8_0200;
    /// The `IWICBitmapLock` its `Lock` hands back.
    const LOCK: u64 = 0x8_0400;
    /// The lock's vtable.
    const LOCK_VTABLE: u64 = 0x8_0600;
    /// Where the stub bodies live.
    const STUBS: u64 = 0x8_1000;
    /// The pixel buffer the lock points at.
    const PIXELS: u64 = 0x9_0000;
    /// Stub side effects: `[0]` the `Lock` flags, `[1]` the lock's `Release`,
    /// `[2]` the bitmap's `AddRef`.
    const WITNESS: u64 = 0x9_F000;
    /// Out-parameters for the calls the tests make.
    const ARGS: u64 = 0x2_0000;

    /// `IWICBitmap` slots the stubs answer.
    const ADD_REF: u64 = 1;
    /// `IWICBitmapSource::GetSize`.
    const GET_SIZE: u64 = 3;
    /// `IWICBitmapSource::GetPixelFormat`.
    const GET_PIXEL_FORMAT: u64 = 4;
    /// `IWICBitmap::Lock`.
    const LOCK_SLOT: u64 = 8;
    /// `IUnknown::Release` on the bitmap.
    const RELEASE: u64 = 2;
    /// `IUnknown::Release` on the lock.
    const LOCK_RELEASE: u64 = 2;
    /// `IWICBitmapLock::GetStride`.
    const GET_STRIDE: u64 = 4;
    /// `IWICBitmapLock::GetDataPointer`.
    const GET_DATA_POINTER: u64 = 5;

    /// The row stride the lock reports — twice a 4-pixel row, so a target that
    /// ignores the stride writes the second row in the wrong place.
    const STRIDE: u32 = 64;

    /// `GUID_WICPixelFormatDontCare`, which Direct2D cannot render into.
    const DONT_CARE: [u8; 16] = [
        0x24, 0xC3, 0xDD, 0x6F, 0x03, 0x4E, 0xFE, 0x4B, 0xB1, 0x85, 0x3D, 0x77, 0x76, 0x8D, 0xC9,
        0x00,
    ];

    /// `mov eax, imm32` — a `ULONG` return value.
    fn mov_eax(code: &mut Vec<u8>, value: u32) {
        code.push(0xB8);
        code.extend_from_slice(&value.to_le_bytes());
    }

    /// `xor eax, eax` — `S_OK`.
    fn clear_eax(code: &mut Vec<u8>) {
        code.extend_from_slice(&[0x31, 0xC0]);
    }

    /// `ret`.
    fn ret(code: &mut Vec<u8>) {
        code.push(0xC3);
    }

    /// `mov rax, imm64`.
    fn load_rax(code: &mut Vec<u8>, value: u64) {
        code.extend_from_slice(&[0x48, 0xB8]);
        code.extend_from_slice(&value.to_le_bytes());
    }

    /// `mov rax, imm64; mov qword ptr [rax], 1` — record that a stub ran.
    fn witness_flag(code: &mut Vec<u8>, at: u64) {
        load_rax(code, at);
        code.extend_from_slice(&[0x48, 0xC7, 0x00]); // mov qword ptr [rax], imm32
        code.extend_from_slice(&1_u32.to_le_bytes());
    }

    /// `mov dword ptr [rdx + offset], imm32`.
    fn store_u32_at_rdx(code: &mut Vec<u8>, offset: u8, value: u32) {
        code.extend_from_slice(&[0xC7, 0x42, offset]);
        code.extend_from_slice(&value.to_le_bytes());
    }

    /// The fixture: guest memory holding a WIC bitmap double, and the state a
    /// `d2d1.dll` handler runs against.
    struct Wic {
        engine: IcedCpu,
        state: WinApiState,
    }

    impl Wic {
        /// A bitmap of `size` pixels in `format`, with a writable lock over
        /// [`PIXELS`] at [`STRIDE`] bytes per row.
        fn new(size: (u32, u32), format: [u8; 16]) -> Self {
            let mut engine = test_engine();
            // A zero bump cursor is an exhausted heap, and every COM object this
            // module allocates comes out of it.
            engine
                .mem_write(HEAP_BASE, &HEAP_BASE.to_le_bytes())
                .expect("seed bump cursor");
            let mut fixture = Self {
                engine,
                state: test_state_with_bump_heap(),
            };
            fixture.install(size, format);
            fixture
        }

        fn put(&mut self, at: u64, bytes: &[u8]) {
            self.engine.mem_write(at, bytes).expect("guest write");
        }

        fn put_stub(&mut self, index: u64, body: &[u8]) -> u64 {
            let at = STUBS + index * 0x40;
            self.put(at, body);
            at
        }

        /// Write the object graph: one stub per slot the handlers call.
        fn install(&mut self, size: (u32, u32), format: [u8; 16]) {
            self.put(WITNESS, &[0_u8; 32]);

            // AddRef(this) — record that the target took a reference, and answer
            // the count it returns.
            let mut code = Vec::new();
            load_rax(&mut code, WITNESS + 16);
            code.extend_from_slice(&[0x48, 0x89, 0x08]); // mov qword ptr [rax], rcx
            mov_eax(&mut code, 2);
            ret(&mut code);
            let addref = self.put_stub(0, &code);

            // GetSize(this, WICSize *out).
            let mut code = Vec::new();
            store_u32_at_rdx(&mut code, 0, size.0);
            store_u32_at_rdx(&mut code, 4, size.1);
            clear_eax(&mut code);
            ret(&mut code);
            let get_size = self.put_stub(1, &code);

            // GetPixelFormat(this, WICPixelFormatGUID *out) — two qwords.
            let mut code = Vec::new();
            load_rax(
                &mut code,
                u64::from_le_bytes(format[..8].try_into().expect("guid")),
            );
            code.extend_from_slice(&[0x48, 0x89, 0x02]); // mov qword ptr [rdx], rax
            load_rax(
                &mut code,
                u64::from_le_bytes(format[8..].try_into().expect("guid")),
            );
            code.extend_from_slice(&[0x48, 0x89, 0x42, 0x08]); // mov [rdx+8], rax
            clear_eax(&mut code);
            ret(&mut code);
            let get_format = self.put_stub(2, &code);

            // Lock(this, WICRect *, flags, IWICBitmapLock **out) — record the
            // flags and hand back the lock object.
            let mut code = Vec::new();
            load_rax(&mut code, WITNESS);
            code.extend_from_slice(&[0x4C, 0x89, 0x00]); // mov qword ptr [rax], r8
            code.extend_from_slice(&[0x48, 0xC7, 0xC1]); // mov rcx, imm32
            code.extend_from_slice(&u32::try_from(LOCK).expect("lock address").to_le_bytes());
            code.extend_from_slice(&[0x49, 0x89, 0x09]); // mov qword ptr [r9], rcx
            clear_eax(&mut code);
            ret(&mut code);
            let lock = self.put_stub(3, &code);

            // GetStride(this, UINT *out).
            let mut code = Vec::new();
            store_u32_at_rdx(&mut code, 0, STRIDE);
            clear_eax(&mut code);
            ret(&mut code);
            let get_stride = self.put_stub(4, &code);

            // GetDataPointer(this, UINT *size, BYTE **data).
            let mut code = Vec::new();
            store_u32_at_rdx(&mut code, 0, STRIDE * size.1);
            load_rax(&mut code, PIXELS);
            code.extend_from_slice(&[0x49, 0x89, 0x00]); // mov qword ptr [r8], rax
            clear_eax(&mut code);
            ret(&mut code);
            let get_data = self.put_stub(5, &code);

            // Release(this) — record that the lock was given back.
            let mut code = Vec::new();
            witness_flag(&mut code, WITNESS + 8);
            mov_eax(&mut code, 0);
            ret(&mut code);
            let release = self.put_stub(6, &code);

            // Release(this) on the bitmap — the reference the target took.
            let mut code = Vec::new();
            witness_flag(&mut code, WITNESS + 24);
            mov_eax(&mut code, 0);
            ret(&mut code);
            let release_bitmap = self.put_stub(7, &code);

            self.write_vtable(
                BITMAP_VTABLE,
                &[
                    (ADD_REF, addref),
                    (RELEASE, release_bitmap),
                    (GET_SIZE, get_size),
                    (GET_PIXEL_FORMAT, get_format),
                    (LOCK_SLOT, lock),
                ],
            );
            self.write_vtable(
                LOCK_VTABLE,
                &[
                    (LOCK_RELEASE, release),
                    (GET_STRIDE, get_stride),
                    (GET_DATA_POINTER, get_data),
                ],
            );
            self.put(BITMAP, &BITMAP_VTABLE.to_le_bytes());
            self.put(LOCK, &LOCK_VTABLE.to_le_bytes());
        }

        /// A vtable of `count = max(slot) + 1` entries, each named slot pointing
        /// at its stub.
        fn write_vtable(&mut self, at: u64, entries: &[(u64, u64)]) {
            let last = entries.iter().map(|(slot, _)| *slot).max().unwrap_or(0);
            let mut table = vec![0_u64; usize::try_from(last + 1).unwrap_or(0)];
            for (slot, target) in entries {
                if let Some(entry) = table.get_mut(usize::try_from(*slot).unwrap_or(0)) {
                    *entry = *target;
                }
            }
            let mut bytes = Vec::with_capacity(table.len() * 8);
            for entry in table {
                bytes.extend_from_slice(&entry.to_le_bytes());
            }
            self.put(at, &bytes);
        }

        /// Dispatch one `d2d1.dll` slot, running every guest call the handler
        /// makes until it returns to guest code.
        ///
        /// `args` are the integer arguments, `this` first. From the second
        /// dispatch on, `RCX` is deliberately garbage: after the first guest
        /// call the register belongs to the callee, and a handler that still
        /// reads it is wrong.
        fn run(&mut self, name: &str, args: &[u64]) -> u64 {
            self.engine.write_rip(EXPORT_VA).expect("rip");
            self.engine.write_rsp(STACK_TOP).expect("rsp");
            self.put(STACK_TOP, &DONE.to_le_bytes());
            let mut first = true;
            for _ in 0..16 {
                let mut registers = args.to_vec();
                if !first {
                    registers[0] = 0xDEAD_BEEF;
                }
                self.engine.write_rcx(registers[0]).expect("rcx");
                self.engine
                    .write_rdx(*registers.get(1).unwrap_or(&0))
                    .expect("rdx");
                self.engine
                    .write_r8(*registers.get(2).unwrap_or(&0))
                    .expect("r8");
                self.engine
                    .write_r9(*registers.get(3).unwrap_or(&0))
                    .expect("r9");
                let mut ctx =
                    HandlerContext::new(&mut self.engine, test_environment(), &mut self.state);
                let result = super::super::dispatch_d2d1(&mut ctx, name)
                    .expect("dispatch")
                    .expect("d2d1 slot");
                if result.return_address == DONE {
                    assert_eq!(
                        self.engine.read_rsp().expect("rsp"),
                        STACK_TOP + 8,
                        "the caller's stack is restored"
                    );
                    return result.return_value;
                }
                self.engine.write_rip(result.return_address).expect("rip");
                for _ in 0..64 {
                    self.engine.step_once().expect("guest stub step");
                    if self.engine.read_rip().expect("rip") == EXPORT_VA {
                        break;
                    }
                }
                assert_eq!(
                    self.engine.read_rip().expect("rip"),
                    EXPORT_VA,
                    "the stub returned into the export"
                );
                first = false;
            }
            panic!("the handler never finished");
        }

        /// The guest qword at `WITNESS + 8 * index`.
        fn witness(&mut self, index: u64) -> u64 {
            let mut bytes = [0_u8; 8];
            self.engine
                .mem_read(WITNESS + 8 * index, &mut bytes)
                .expect("witness read");
            u64::from_le_bytes(bytes)
        }

        fn pixel_row(&mut self, row: u32) -> Vec<u8> {
            let mut bytes = vec![0_u8; 16];
            self.engine
                .mem_read(PIXELS + u64::from(row) * u64::from(STRIDE), &mut bytes)
                .expect("pixel read");
            bytes
        }

        /// Create a WIC target over the fixture bitmap and return its address.
        fn create(&mut self) -> Result<u64, u64> {
            let name = format!("ID2D1_{:04X}::Slot{:03}", IFACE_FACTORY, 13);
            let hresult = self.run(&name, &[0x400, BITMAP, 0, ARGS]);
            if hresult != 0 {
                return Err(hresult);
            }
            let mut bytes = [0_u8; 8];
            self.engine.mem_read(ARGS, &mut bytes).expect("out read");
            Ok(u64::from_le_bytes(bytes))
        }
    }

    /// One colour, so the byte assertions read as `b, g, r, a`.
    const COLOR: u32 = 0x8040_2010;

    #[test]
    fn end_draw_leaves_the_pixels_in_a_pbgra_bitmap() {
        let mut wic = Wic::new((4, 2), super::super::wic::GUID_32BPP_PBGRA);
        let target = wic.create().expect("CreateWicBitmapRenderTarget");
        assert_ne!(target, 0, "the factory handed back a target");
        assert_eq!(
            wic.witness(2),
            BITMAP,
            "the target holds a reference on the bitmap"
        );

        // The pixels are the target's own: fill them, then let `EndDraw` copy
        // them out through the lock.
        let record = wic
            .state
            .d2d1()
            .render_target_mut(target)
            .expect("target is live");
        record.fill(COLOR);
        record.set_in_draw(true);
        let name = format!(
            "ID2D1_{:04X}::Slot{:03}",
            super::super::IFACE_RENDER_TARGET,
            49
        );
        assert_eq!(wic.run(&name, &[target]), 0, "EndDraw reports S_OK");

        assert_eq!(wic.witness(0), 1, "the lock was WICBitmapLockWrite");
        assert_eq!(wic.witness(1), 1, "the lock was released");
        // 0xAARRGGBB little-endian is B, G, R, A — already 32bppPBGRA. The
        // target is four pixels wide and the row is 16 bytes, so the whole row.
        assert_eq!(wic.pixel_row(0), [0x10, 0x20, 0x40, 0x80].repeat(4));
        assert_eq!(
            wic.pixel_row(1)[..4],
            [0x10, 0x20, 0x40, 0x80],
            "the second row honours the stride"
        );
    }

    #[test]
    fn end_draw_writes_an_opaque_alpha_byte_into_a_bgr_bitmap() {
        let mut wic = Wic::new((4, 2), super::super::wic::GUID_32BPP_BGR);
        let target = wic.create().expect("CreateWicBitmapRenderTarget");
        let record = wic
            .state
            .d2d1()
            .render_target_mut(target)
            .expect("target is live");
        record.fill(COLOR);
        record.set_in_draw(true);
        let name = format!(
            "ID2D1_{:04X}::Slot{:03}",
            super::super::IFACE_RENDER_TARGET,
            49
        );
        assert_eq!(wic.run(&name, &[target]), 0);
        assert_eq!(
            wic.pixel_row(0)[..4],
            [0x10, 0x20, 0x40, 0xFF],
            "32bppBGR is opaque"
        );
    }

    #[test]
    fn end_draw_swizzles_a_prgba_bitmap_and_keeps_the_premultiplied_alpha() {
        let mut wic = Wic::new((4, 2), super::super::wic::GUID_32BPP_PRGBA);
        let target = wic.create().expect("CreateWicBitmapRenderTarget");
        let record = wic
            .state
            .d2d1()
            .render_target_mut(target)
            .expect("target is live");
        record.fill(COLOR);
        record.set_in_draw(true);
        let name = format!(
            "ID2D1_{:04X}::Slot{:03}",
            super::super::IFACE_RENDER_TARGET,
            49
        );
        assert_eq!(wic.run(&name, &[target]), 0);
        assert_eq!(
            wic.pixel_row(0)[..4],
            [0x40, 0x20, 0x10, 0x80],
            "32bppPRGBA is R, G, B, A"
        );
    }

    #[test]
    fn an_unsupported_pixel_format_is_refused_before_the_bitmap_is_referenced() {
        let mut wic = Wic::new((4, 2), DONT_CARE);
        assert_eq!(
            wic.create(),
            Err(super::super::D2DERR_UNSUPPORTED_PIXEL_FORMAT),
            "CreateWicBitmapRenderTarget rejects a format Direct2D cannot render into"
        );
        assert_eq!(wic.witness(2), 0, "the rejected bitmap was never AddRef'd");
    }

    #[test]
    fn a_release_of_the_target_gives_the_bitmap_its_reference_back() {
        let mut wic = Wic::new((4, 2), super::super::wic::GUID_32BPP_PBGRA);
        let target = wic.create().expect("CreateWicBitmapRenderTarget");
        let name = format!(
            "ID2D1_{:04X}::Slot{:03}",
            super::super::IFACE_RENDER_TARGET,
            2
        );
        assert_eq!(
            wic.run(&name, &[target]),
            0,
            "the last Release returns zero"
        );
        assert_eq!(wic.witness(3), 1, "the bitmap's reference was given back");
        assert!(
            wic.state.d2d1().render_target(target).is_none(),
            "the target is gone"
        );
    }
}
