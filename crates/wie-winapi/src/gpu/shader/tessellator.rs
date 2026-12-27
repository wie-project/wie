//! The D3D11 fixed-function tessellator, run on the CPU.
//!
//! # Why on the CPU
//!
//! The tessellator sits between the hull and domain shaders and turns tess
//! factors into domain locations plus the connectivity the rasterizer consumes.
//! Both of its outputs are variable-length and depend on values the hull shader
//! computes, so a GPU-side implementation would have to size an indirect draw
//! from a buffer the CPU never reads — which `safe-metal` does not expose. The
//! tessellation is therefore computed here, from factors the hull phases have
//! already written back.
//!
//! The stall is deliberate and observable: one buffer read-back per patch batch,
//! between the hull dispatch and the domain dispatch. It buys the *correct*
//! point set instead of an approximation sized for a fixed worst case.
//!
//! # What D3D11 specifies, and what this follows
//!
//! The functional specification's tessellator chapter (§11) leaves the interior
//! triangulation and the primitive order to the implementation but pins down
//! three things, all honoured here:
//!
//! * **1D point placement.** A factor places its points by splitting mirrored
//!   pairs on a half edge — the "ruler function" of §11.7.5 — computed in 16.16
//!   fixed point, because §11.7.14 makes fixed-point arithmetic part of the
//!   contract: it is what makes neighbouring patches watertight. [`Placement`]
//!   is that algorithm: a half-edge point count, a floor/ceiling lerp between
//!   the two uniform layouts around the factor, and a mirrored second half.
//! * **Clean parameterisation.** A location mirrored across the middle of an
//!   edge complements exactly (`1 - U' == U`), which fixed point gives for free
//!   (§11.7.13).
//! * **Factor processing.** Edge factors clamp to `[1,64]` (integer), `[1,63]`
//!   (fractional odd) or `[2,64]` (fractional even); integer and pow2 round up
//!   to an integer; inside factors take the odd-mode "picture frame" rule of
//!   §11.7.11.3; `dcl_hs_max_tessfactor` clamps everything; an edge factor that
//!   is zero, negative or NaN culls the patch (§11.7.12).
//!
//! The patch is then a boundary ring from the edge placements around an interior
//! lattice from the inside factor, with one strip stitching each boundary side
//! to the lattice line behind it. Uniform factors produce exactly the counts
//! hardware produces — `n²` points and `n²` triangles for a triangle patch of
//! factor `n`, `n²` points and `2(n-1)²` triangles for a quad — which the tests
//! pin, along with hand-computed locations.
//!
//! # What is refused
//!
//! A domain/partitioning/output-primitive combination the specification does not
//! define — lines from a tri or quad patch, triangles from an isoline patch, or
//! a partitioning value outside the four — is refused by name when the hull
//! shader is lowered ([`crate::gpu::shader::hull`]), so no draw reaches here
//! with one.

/// The tessellator domain, `D3D11_SB_TESSELLATOR_DOMAIN`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Domain {
    /// `domain_isoline`.
    Isoline,
    /// `domain_tri`.
    Tri,
    /// `domain_quad`.
    Quad,
}

impl Domain {
    /// The domain `dcl_tessellator_domain` encodes.
    pub(crate) fn from_value(value: u32) -> Option<Self> {
        Some(match value {
            1 => Self::Isoline,
            2 => Self::Tri,
            3 => Self::Quad,
            _ => return None,
        })
    }

    /// The shader-assembly name, for a diagnostic.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Isoline => "domain_isoline",
            Self::Tri => "domain_tri",
            Self::Quad => "domain_quad",
        }
    }

    /// How many edge tess factors the domain reads.
    pub(crate) const fn edges(self) -> usize {
        match self {
            // Line density and line detail.
            Self::Isoline => 2,
            Self::Tri => 3,
            Self::Quad => 4,
        }
    }

    /// How many inside tess factors the domain reads.
    pub(crate) const fn inside(self) -> usize {
        match self {
            Self::Isoline => 0,
            Self::Tri => 1,
            Self::Quad => 2,
        }
    }
}

/// The partitioning, `D3D11_SB_TESSELLATOR_PARTITIONING`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Partitioning {
    /// `partitioning_integer`.
    Integer,
    /// `partitioning_pow2`.
    Pow2,
    /// `partitioning_fractional_odd`.
    FractionalOdd,
    /// `partitioning_fractional_even`.
    FractionalEven,
}

impl Partitioning {
    /// The enum value `dcl_tessellator_partitioning` encodes.
    pub(crate) fn from_value(value: u32) -> Option<Self> {
        Some(match value {
            1 => Self::Integer,
            2 => Self::Pow2,
            3 => Self::FractionalOdd,
            4 => Self::FractionalEven,
            _ => return None,
        })
    }

    /// Whether the hardware treats the mode as integer rounding.
    ///
    /// Pow2 is not a hardware mode: the compiler rounds the factor to a power of
    /// two and the hardware rounds to the next integer (§11.7.7.1).
    pub(crate) const fn is_integer(self) -> bool {
        matches!(self, Self::Integer | Self::Pow2)
    }

    /// Whether the point placement splits mirrored pairs on odd segment counts.
    const fn is_odd(self) -> bool {
        matches!(self, Self::FractionalOdd)
    }

    /// The factor range §11.7.11.2 clamps this mode to.
    const fn range(self) -> (f32, f32) {
        match self {
            Self::Integer | Self::Pow2 => (1.0, 64.0),
            Self::FractionalOdd => (1.0, 63.0),
            Self::FractionalEven => (2.0, 64.0),
        }
    }
}

/// The primitive the tessellated patch is drawn as,
/// `D3D11_SB_TESSELLATOR_OUTPUT_PRIMITIVE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutputPrimitive {
    /// `output_point`.
    Point,
    /// `output_line`.
    Line,
    /// `output_triangle_cw`.
    TriangleCw,
    /// `output_triangle_ccw`.
    TriangleCcw,
}

impl OutputPrimitive {
    /// The enum value `dcl_tessellator_output_primitive` encodes.
    pub(crate) fn from_value(value: u32) -> Option<Self> {
        Some(match value {
            1 => Self::Point,
            2 => Self::Line,
            3 => Self::TriangleCw,
            4 => Self::TriangleCcw,
            _ => return None,
        })
    }

    /// The shader-assembly name, for a diagnostic.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Point => "output_point",
            Self::Line => "output_line",
            Self::TriangleCw => "output_triangle_cw",
            Self::TriangleCcw => "output_triangle_ccw",
        }
    }

    /// The `D3D11_PRIMITIVE_TOPOLOGY` the produced index list is drawn with:
    /// `POINTLIST` 1, `LINELIST` 2, `TRIANGLELIST` 4.
    pub(crate) const fn draw_topology(self) -> u32 {
        match self {
            Self::Point => 1,
            Self::Line => 2,
            Self::TriangleCw | Self::TriangleCcw => 4,
        }
    }

    /// Whether the primitive is defined for `domain`.
    ///
    /// §11.7.15: points work with every domain, lines only with isolines, and
    /// triangles only with tri and quad domains.
    pub(crate) const fn fits(self, domain: Domain) -> bool {
        match self {
            Self::Point => true,
            Self::Line => matches!(domain, Domain::Isoline),
            Self::TriangleCw | Self::TriangleCcw => matches!(domain, Domain::Tri | Domain::Quad),
        }
    }
}

/// One patch's tessellation request: what the hull shader declared, plus the
/// factors its patch-constant phases produced.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Request {
    pub(crate) domain: Domain,
    pub(crate) partitioning: Partitioning,
    pub(crate) output: OutputPrimitive,
    /// `dcl_hs_max_tessfactor`, which clamps every factor.
    pub(crate) max_factor: f32,
    /// Edge factors: tri `[u, v, w]`, quad `[u0, v0, u1, v1]`, isoline
    /// `[line density, line detail]`.
    pub(crate) edges: [f32; 4],
    /// Inside factors: tri `[inside]`, quad `[u, v]`. Unused by isolines.
    pub(crate) inside: [f32; 2],
}

/// One patch's tessellation: domain locations and the index list that draws them.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Tessellation {
    /// Domain locations as `(u, v, w)`: `w` is the third barycentric coordinate
    /// of a triangle patch and zero for every other domain.
    pub(crate) points: Vec<[f32; 3]>,
    /// Indices into [`Self::points`], already in the draw's primitive shape.
    pub(crate) indices: Vec<u32>,
}

/// 16.16 fixed point: one.
const ONE: u32 = 0x1_0000;
/// 16.16 fixed point: one half.
const HALF: u32 = 0x8000;
/// The fixed-point fraction bits.
const FRACTION: u32 = 0xFFFF;

/// The largest factor any mode accepts.
const MAX_TESS_FACTOR: f32 = 64.0;

/// The odd-mode inside-factor epsilon of §11.7.11.3: `2^-16`, the smallest
/// fraction 16.16 fixed point carries.
const ODD_EPSILON: f32 = 1.0 / 65_536.0;

/// A 1D point placement along one edge or one inside axis.
///
/// The factor snaps to a whole number of half-edge points and the two uniform
/// layouts around it are lerped by the fractional part, which is what makes
/// points creep rather than pop as the factor grows (§11.7.3).
#[derive(Debug, Clone, Copy)]
struct Placement {
    /// Points along the whole edge, both ends included.
    points: u32,
    /// Points along one half of the edge, one end excluded.
    half_points: u32,
    /// The half-edge point index that moves first as the factor grows — the
    /// ruler function's split point (§11.7.5).
    split: u32,
    /// The fractional part of the half-edge point count, in fixed point.
    fraction: u32,
    /// `1 / segments` of the layout below the factor.
    inv_floor: u32,
    /// `1 / segments` of the layout above the factor.
    inv_ceil: u32,
    /// Whether the mode splits mirrored pairs, which only fractional odd does.
    odd: bool,
}

impl Placement {
    /// Snap a clamped, already-rounded `factor` to a placement.
    fn new(factor: u32, odd: bool) -> Self {
        // `(factor + 1) / 2`: the halving is rounded, which keeps the half-edge
        // arithmetic below exact.
        let mut half = factor.saturating_add(1) / 2;
        if odd || half == HALF {
            // An odd mode splits mirrored pairs, so its half count carries the
            // extra half point an even mode keeps fixed at the middle — and a
            // factor of exactly 1 is treated as even whatever the mode.
            half = half.saturating_add(HALF);
        }
        let floor_half = floor_fixed(half);
        let ceil_half = ceil_fixed(half);
        let half_points = ceil_half >> 16;
        let split = if ceil_half == floor_half {
            // The two layouts agree, so no point ever moves: a split point past
            // every reachable index keeps the floor layout the answer.
            half_points.saturating_add(1)
        } else if odd {
            if floor_half == ONE {
                0
            } else {
                (remove_msb((floor_half >> 16).saturating_sub(1)) << 1) + 1
            }
        } else {
            (remove_msb(floor_half >> 16) << 1) + 1
        };
        let mut floor_segments = (floor_half * 2) >> 16;
        let mut ceil_segments = (ceil_half * 2) >> 16;
        if odd {
            // Odd modes have no segment on the middle point.
            floor_segments = floor_segments.saturating_sub(1);
            ceil_segments = ceil_segments.saturating_sub(1);
        }
        Self {
            points: half_points * 2 + if odd { 0 } else { 1 },
            half_points,
            split,
            fraction: half.saturating_sub(floor_half),
            inv_floor: reciprocal(floor_segments),
            inv_ceil: reciprocal(ceil_segments),
            odd,
        }
    }

    /// The location of point `index` along the edge, in fixed point `[0, ONE]`.
    fn location(&self, index: u32) -> u32 {
        let (point, flipped) = if index >= self.half_points {
            // The second half mirrors the first, less one for an odd mode whose
            // halves meet without a shared middle point.
            let mirrored = self
                .half_points
                .saturating_mul(2)
                .saturating_sub(index)
                .saturating_sub(u32::from(self.odd));
            (mirrored, true)
        } else {
            (index, false)
        };
        if point == self.half_points {
            // The middle point is exact, which the lerp below cannot reproduce
            // in 16 bits of fraction.
            return HALF;
        }
        let ceil_index = point;
        let floor_index = if point > self.split {
            point.saturating_sub(1)
        } else {
            point
        };
        // Both locations are at most half an edge, so the lerp's terms are at
        // most `0x8000 * 0x1_0000` and their sum cannot overflow.
        let floor_location = floor_index.saturating_mul(self.inv_floor);
        let ceil_location = ceil_index.saturating_mul(self.inv_ceil);
        let lerped = floor_location.saturating_mul(ONE.saturating_sub(self.fraction))
            + ceil_location.saturating_mul(self.fraction);
        let location = (lerped.saturating_add(HALF)) >> 16;
        if flipped {
            ONE.saturating_sub(location)
        } else {
            location
        }
    }

    /// Point `index` as a `[0, 1]` coordinate.
    fn at(&self, index: u32) -> f32 {
        fixed_to_float(self.location(index.min(self.points.saturating_sub(1))))
    }
}

/// `ceil` in 16.16 fixed point.
fn ceil_fixed(value: u32) -> u32 {
    if value & FRACTION != 0 {
        (value & !FRACTION).saturating_add(ONE)
    } else {
        value
    }
}

/// `floor` in 16.16 fixed point.
fn floor_fixed(value: u32) -> u32 {
    value & !FRACTION
}

/// `1 / n` in 16.16 fixed point, rounded to nearest.
fn reciprocal(n: u32) -> u32 {
    if n == 0 {
        // Unreachable: a segment count is at least one. A saturated value turns
        // a bug into a misplaced point rather than a divide by zero.
        return u32::MAX;
    }
    ONE.saturating_add(n / 2) / n
}

/// `value` with its highest set bit cleared: one step of the ruler function
/// (§11.7.5).
fn remove_msb(value: u32) -> u32 {
    let Some(highest) = (0..32).rev().find(|bit| value & (1 << bit) != 0) else {
        return 0;
    };
    1_u32
        .checked_shl(highest)
        .map_or(value, |mask| value & !mask)
}

/// A float as 16.16 fixed point, rounding halves to even (§11.7.14).
fn float_to_fixed(value: f32) -> u32 {
    if !value.is_finite() {
        return 0;
    }
    let scaled = f64::from(value) * f64::from(ONE);
    let clamped = scaled.clamp(0.0, f64::from(u32::MAX));
    let floor = clamped.floor();
    let fraction = clamped - floor;
    let mut integer = floor as u64;
    if fraction > 0.5 || (fraction == 0.5 && integer % 2 == 1) {
        integer += 1;
    }
    u32::try_from(integer).unwrap_or(u32::MAX)
}

/// 16.16 fixed point back to a float. Both halves are exact in `f32`.
fn fixed_to_float(value: u32) -> f32 {
    let integer = f64::from(value >> 16);
    let fraction = f64::from(value & FRACTION) / 65_536.0;
    (integer + fraction) as f32
}

/// One processed factor: its placement and the point count that follows.
#[derive(Debug, Clone, Copy)]
struct Axis {
    placement: Placement,
    /// Points along the axis, both ends included.
    points: u32,
}

impl Axis {
    /// Segments along the axis, which is one less than its point count.
    fn segments(self) -> u32 {
        self.points.saturating_sub(1).max(1)
    }
}

/// Process `factors` into placements (§11.7.11).
///
/// `clamp` is the mode's range, `max_factor` the hull shader's own clamp, and
/// `inside` applies the odd-mode picture-frame rule that keeps an inside factor
/// above 1 whenever any factor will survive the fixed-point conversion.
fn process(
    factors: &[f32],
    partitioning: Partitioning,
    max_factor: f32,
    clamp: (f32, f32),
    inside: bool,
) -> Vec<Axis> {
    let (mut lower, upper) = clamp;
    lower = lower.max(1.0);
    let upper = upper.min(MAX_TESS_FACTOR);
    if inside && partitioning == Partitioning::FractionalOdd {
        let any_above_one = factors
            .iter()
            .any(|factor| *factor > 1.0 + ODD_EPSILON / 2.0);
        if any_above_one {
            lower = 1.0 + ODD_EPSILON;
        }
    }
    let highest = max_factor.clamp(1.0, MAX_TESS_FACTOR);
    factors
        .iter()
        .map(|factor| {
            // A NaN maps to the lower bound, as D3D's own min/max do.
            let mut value = if factor.is_nan() {
                lower
            } else {
                factor.clamp(lower, upper)
            };
            value = value.min(highest);
            if partitioning.is_integer() {
                value = value.ceil();
            }
            // An integer or pow2 factor takes its parity from its own value —
            // an odd factor splits mirrored pairs and an even one keeps a
            // midpoint — while the fractional modes fix one parity for every
            // factor (§11.7.7).
            let odd = if partitioning.is_integer() {
                (value as i64).rem_euclid(2) == 1
            } else {
                partitioning.is_odd()
            };
            let placement = Placement::new(float_to_fixed(value), odd);
            Axis {
                points: placement.points,
                placement,
            }
        })
        .collect()
}

/// Tessellate one patch.
///
/// `None` when the patch is culled: an edge factor of zero, a negative one, or a
/// NaN one (§11.7.12).
pub(crate) fn tessellate(request: &Request) -> Option<Tessellation> {
    let edge_count = request.domain.edges();
    let edges = request.edges.get(..edge_count)?;
    if edges.iter().any(|factor| *factor <= 0.0 || factor.is_nan()) {
        return None;
    }
    let (lower, upper) = request.partitioning.range();
    let edge_axes = process(
        edges,
        request.partitioning,
        request.max_factor,
        (lower, upper),
        false,
    );
    let inside_axes = process(
        request.inside.get(..request.domain.inside())?,
        request.partitioning,
        request.max_factor,
        (lower, upper),
        true,
    );

    let mut builder = Builder::new(request.output);
    match request.domain {
        Domain::Isoline => {
            let detail = edge_axes.get(1)?;
            let lines = edges
                .first()
                .map(|density| density.clamp(1.0, MAX_TESS_FACTOR).ceil())
                .unwrap_or(1.0);
            isoline(lines as u32, detail, &mut builder);
        }
        Domain::Tri => {
            let inside = inside_axes.first()?;
            tri(&edge_axes, inside, &mut builder);
        }
        Domain::Quad => {
            let (Some(inside_u), Some(inside_v)) = (inside_axes.first(), inside_axes.get(1)) else {
                return None;
            };
            quad(&edge_axes, inside_u, inside_v, &mut builder);
        }
    }
    Some(builder.finish())
}

/// A domain location, in the coordinates the domain shader receives.
fn location(domain: Domain, u: f32, v: f32) -> [f32; 3] {
    match domain {
        Domain::Tri => [u, v, 1.0 - u - v],
        Domain::Isoline | Domain::Quad => [u, v, 0.0],
    }
}

/// The points and indices one patch produces, in the output primitive's shape.
struct Builder {
    output: OutputPrimitive,
    points: Vec<[f32; 3]>,
    indices: Vec<u32>,
}

impl Builder {
    fn new(output: OutputPrimitive) -> Self {
        Self {
            output,
            points: Vec::new(),
            indices: Vec::new(),
        }
    }

    /// Add a point and hand back its index.
    fn push(&mut self, point: [f32; 3]) -> u32 {
        let index = u32::try_from(self.points.len()).unwrap_or(u32::MAX);
        self.points.push(point);
        index
    }

    /// Record a triangle, ordered so its signed area in the domain's `(u, v)`
    /// plane matches the output primitive.
    ///
    /// A degenerate triangle is dropped: fixed-point placement can produce one
    /// when a factor is fractional and two points coincide, which §11.7.14
    /// allows, and it would rasterize nothing anyway.
    fn triangle(&mut self, a: u32, b: u32, c: u32) {
        if matches!(self.output, OutputPrimitive::Point | OutputPrimitive::Line) {
            return;
        }
        let area = self.signed_area(a, b, c);
        if area == 0.0 {
            return;
        }
        // In D3D11 domain space (`+u` right, `+v` down for quads; corners
        // `(1,0,0) -> (0,1,0) -> (0,0,1)` for triangles), positive signed area
        // in `(u, v)` is clockwise.
        let is_clockwise = area > 0.0;
        let wants_clockwise = matches!(self.output, OutputPrimitive::TriangleCw);
        let mut order = [a, b, c];
        if is_clockwise != wants_clockwise {
            order.swap(1, 2);
        }
        self.indices.extend_from_slice(&order);
    }

    /// Record a line, for an isoline patch.
    fn line(&mut self, a: u32, b: u32) {
        if !matches!(self.output, OutputPrimitive::Line) {
            return;
        }
        self.indices.extend_from_slice(&[a, b]);
    }

    /// Twice the signed area of a triangle in the domain's `(u, v)` plane,
    /// positive for clockwise in D3D11 domain coordinates.
    fn signed_area(&self, a: u32, b: u32, c: u32) -> f32 {
        let point = |index: u32| -> [f32; 2] {
            self.points
                .get(usize::try_from(index).unwrap_or(usize::MAX))
                .map_or([0.0; 2], |point| [point[0], point[1]])
        };
        let ([ax, ay], [bx, by], [cx, cy]) = (point(a), point(b), point(c));
        (bx - ax) * (cy - ay) - (cx - ax) * (by - ay)
    }

    /// Turn what was recorded into the requested primitive.
    fn finish(mut self) -> Tessellation {
        if matches!(self.output, OutputPrimitive::Point) {
            // One index per point: the draw is a point list, and a point cannot
            // be made degenerate, so nothing is dropped.
            let count = u32::try_from(self.points.len()).unwrap_or(0);
            self.indices = (0..count).collect();
        }
        Tessellation {
            points: self.points,
            indices: self.indices,
        }
    }
}

/// Stitch two polylines that run the same way, one triangle per step of whichever
/// is behind in the shared parameter.
///
/// This is the transition strip: `outer` is a boundary side (or the ring outside)
/// and `inner` the lattice line behind it (or the ring inside). Both are ordered
/// from the same end, so a merge in parameter order cannot cross itself, and
/// every point of both is used — which is what keeps a patch watertight when the
/// two sides carry different factors.
fn stitch(builder: &mut Builder, outer: &[(u32, f32)], inner: &[(u32, f32)]) {
    let (mut o, mut i) = (0_usize, 0_usize);
    while o + 1 < outer.len() || i + 1 < inner.len() {
        let (Some(outer_point), Some(inner_point)) = (outer.get(o), inner.get(i)) else {
            return;
        };
        let advance_inner = if i + 1 >= inner.len() {
            false
        } else if o + 1 >= outer.len() {
            true
        } else {
            let outer_next = outer.get(o + 1).map_or(f32::MAX, |(_, t)| *t);
            let inner_next = inner.get(i + 1).map_or(f32::MAX, |(_, t)| *t);
            inner_next <= outer_next
        };
        if advance_inner {
            let Some(next) = inner.get(i + 1) else {
                return;
            };
            builder.triangle(outer_point.0, inner_point.0, next.0);
            i += 1;
        } else {
            let Some(next) = outer.get(o + 1) else {
                return;
            };
            builder.triangle(inner_point.0, outer_point.0, next.0);
            o += 1;
        }
    }
}

/// Close a closed polyline as a fan.
///
/// The innermost ring of a patch whose interior has collapsed *is* the boundary,
/// and a fan is the triangulation it needs. The fan starts at the loop's second
/// point rather than its first, because the first is a domain corner and a
/// corner is collinear with the two points beside it on its own edge: fanning
/// from a corner folds those cells into the neighbouring triangles instead of
/// emitting them.
fn close_loop(builder: &mut Builder, points: &[u32]) {
    let count = points.len();
    if count < 3 {
        return;
    }
    let start = 1;
    let at = |offset: usize| points.get((start + offset) % count).copied();
    let Some(first) = at(0) else {
        return;
    };
    for step in 0..count - 2 {
        let (Some(next), Some(after)) = (at(step + 1), at(step + 2)) else {
            return;
        };
        builder.triangle(first, next, after);
    }
}

/// Tessellate a triangle patch.
///
/// Edge order is `domain_tri`'s: edge 0 is `U == 0` (running from the `W == 0`
/// corner down to `V == 0`), edge 1 is `V == 0` (running towards `U == 1`), and
/// edge 2 is `W == 0`, the diagonal back to `V == 1`.
fn tri(edges: &[Axis], inside: &Axis, builder: &mut Builder) {
    let (Some(edge0), Some(edge1), Some(edge2)) = (edges.first(), edges.get(1), edges.get(2))
    else {
        return;
    };
    // The three corners, each shared by the two sides that meet there.
    let corner_w0 = builder.push(location(Domain::Tri, 0.0, 1.0));
    let corner_u0 = builder.push(location(Domain::Tri, 0.0, 0.0));
    let corner_v0 = builder.push(location(Domain::Tri, 1.0, 0.0));

    // Side 0: `U == 0`, from `V == 1` down to `V == 0`.
    let mut side0 = vec![(corner_w0, 0.0_f32)];
    for index in 1..edge0.segments() {
        let v = edge0.placement.at(index);
        side0.push((builder.push(location(Domain::Tri, 0.0, v)), 1.0 - v));
    }
    side0.push((corner_u0, 1.0));
    // Side 1: `V == 0`, from `U == 0` to `U == 1`.
    let mut side1 = vec![(corner_u0, 0.0_f32)];
    for index in 1..edge1.segments() {
        let u = edge1.placement.at(index);
        side1.push((builder.push(location(Domain::Tri, u, 0.0)), u));
    }
    side1.push((corner_v0, 1.0));
    // Side 2: the diagonal, from `U == 1` back to `V == 1`.
    let mut side2 = vec![(corner_v0, 0.0_f32)];
    for index in 1..edge2.segments() {
        let u = 1.0 - edge2.placement.at(index);
        side2.push((builder.push(location(Domain::Tri, u, 1.0 - u)), 1.0 - u));
    }
    side2.push((corner_w0, 1.0));

    // The interior lattice: the inside factor's segments, uniformly spaced in
    // barycentric coordinates. `grid[i][j]` lives at `(i, j, n - i - j) / n`, so
    // every entry has `i, j >= 1` and `i + j <= n - 1`.
    let n = inside.segments();
    let mut grid: Vec<Vec<Option<u32>>> =
        vec![vec![None; usize::try_from(n).unwrap_or(0) + 1]; usize::try_from(n).unwrap_or(0) + 1];
    for i in 1..n {
        for j in 1..n {
            if i + j > n.saturating_sub(1) {
                break;
            }
            let u = i as f64 / f64::from(n);
            let v = j as f64 / f64::from(n);
            let point = builder.push(location(Domain::Tri, u as f32, v as f32));
            if let Some(slot) = grid
                .get_mut(usize::try_from(i).unwrap_or(0))
                .and_then(|row| row.get_mut(usize::try_from(j).unwrap_or(0)))
            {
                *slot = Some(point);
            }
        }
    }
    let lattice = |i: u32, j: u32| -> Option<u32> {
        grid.get(usize::try_from(i).ok()?)?
            .get(usize::try_from(j).ok()?)
            .copied()
            .flatten()
    };

    if n < 3 {
        // No lattice line fits inside the patch: the boundary is the whole
        // tessellation, and a fan closes it (§11.7.7's degenerate frame).
        let mut ring: Vec<u32> = Vec::new();
        for side in [&side0, &side1, &side2] {
            for (point, _) in side.iter().take(side.len().saturating_sub(1)) {
                ring.push(*point);
            }
        }
        close_loop(builder, &ring);
        return;
    }

    // The lattice line behind each side, ordered the way that side runs.
    let mut inner0 = Vec::new();
    for j in (1..n.saturating_sub(1)).rev() {
        if let Some(point) = lattice(1, j) {
            inner0.push((point, 1.0 - j as f32 / n as f32));
        }
    }
    let mut inner1 = Vec::new();
    for i in 1..n.saturating_sub(1) {
        if let Some(point) = lattice(i, 1) {
            inner1.push((point, i as f32 / n as f32));
        }
    }
    let mut inner2 = Vec::new();
    for i in (1..n.saturating_sub(1)).rev() {
        let j = n.saturating_sub(1).saturating_sub(i);
        if let Some(point) = lattice(i, j) {
            inner2.push((point, 1.0 - i as f32 / n as f32));
        }
    }
    stitch(builder, &side0, &inner0);
    stitch(builder, &side1, &inner1);
    stitch(builder, &side2, &inner2);

    // The lattice's own cells. Cell `(i, j)` is the quad `(i,j)`, `(i+1,j)`,
    // `(i,j+1)`, `(i+1,j+1)`, which needs `i + j + 2 <= n - 1` for its far
    // corner to exist, so the "up" triangle stops one row earlier than the
    // "down" one.
    for i in 1..n {
        for j in 1..n {
            let sum = i.saturating_add(j);
            let (Some(a), Some(b), Some(c)) = (lattice(i, j), lattice(i + 1, j), lattice(i, j + 1))
            else {
                continue;
            };
            builder.triangle(a, b, c);
            if sum.saturating_add(2) <= n.saturating_sub(1)
                && let Some(d) = lattice(i + 1, j + 1)
            {
                builder.triangle(b, d, c);
            }
        }
    }
}

/// Tessellate a quad patch.
///
/// Edge order is `domain_quad`'s `[U == 0, V == 0, U == 1, V == 1]`, and the
/// inside factors are the `U` and `V` axes of the interior grid.
fn quad(edges: &[Axis], inside_u: &Axis, inside_v: &Axis, builder: &mut Builder) {
    let (Some(edge_u0), Some(edge_v0), Some(edge_u1), Some(edge_v1)) =
        (edges.first(), edges.get(1), edges.get(2), edges.get(3))
    else {
        return;
    };
    // The corners, clockwise from `(0, 0)`.
    let corner00 = builder.push(location(Domain::Quad, 0.0, 0.0));
    let corner10 = builder.push(location(Domain::Quad, 1.0, 0.0));
    let corner11 = builder.push(location(Domain::Quad, 1.0, 1.0));
    let corner01 = builder.push(location(Domain::Quad, 0.0, 1.0));

    // Four boundary sides, each from one corner to the next.
    let mut side_v0 = vec![(corner00, 0.0_f32)];
    for index in 1..edge_v0.segments() {
        let u = edge_v0.placement.at(index);
        side_v0.push((builder.push(location(Domain::Quad, u, 0.0)), u));
    }
    side_v0.push((corner10, 1.0));

    let mut side_u1 = vec![(corner10, 0.0_f32)];
    for index in 1..edge_u1.segments() {
        let v = edge_u1.placement.at(index);
        side_u1.push((builder.push(location(Domain::Quad, 1.0, v)), v));
    }
    side_u1.push((corner11, 1.0));

    let mut side_v1 = vec![(corner11, 0.0_f32)];
    for index in 1..edge_v1.segments() {
        let u = 1.0 - edge_v1.placement.at(index);
        side_v1.push((builder.push(location(Domain::Quad, u, 1.0)), 1.0 - u));
    }
    side_v1.push((corner01, 1.0));

    let mut side_u0 = vec![(corner01, 0.0_f32)];
    for index in 1..edge_u0.segments() {
        let v = 1.0 - edge_u0.placement.at(index);
        side_u0.push((builder.push(location(Domain::Quad, 0.0, v)), 1.0 - v));
    }
    side_u0.push((corner00, 1.0));

    // The interior grid: one inside cell in from every edge, so the frame is
    // exactly one cell wide. An inside factor of one segment leaves no room for
    // that cell, and the boundary is the whole patch.
    let nu = inside_u.segments();
    let nv = inside_v.segments();
    if nu < 2 || nv < 2 {
        let mut ring: Vec<u32> = Vec::new();
        for side in [&side_v0, &side_u1, &side_v1, &side_u0] {
            for (point, _) in side.iter().take(side.len().saturating_sub(1)) {
                ring.push(*point);
            }
        }
        close_loop(builder, &ring);
        return;
    }
    let u_at = |i: u32| inside_u.placement.at(i.min(nu));
    let v_at = |j: u32| inside_v.placement.at(j.min(nv));
    let mut grid: Vec<Vec<Option<u32>>> = vec![
        vec![None; usize::try_from(nv).unwrap_or(0) + 1];
        usize::try_from(nu).unwrap_or(0) + 1
    ];
    for i in 1..nu {
        for j in 1..nv {
            let point = builder.push(location(Domain::Quad, u_at(i), v_at(j)));
            if let Some(slot) = grid
                .get_mut(usize::try_from(i).unwrap_or(0))
                .and_then(|row| row.get_mut(usize::try_from(j).unwrap_or(0)))
            {
                *slot = Some(point);
            }
        }
    }
    let cell = |i: u32, j: u32| -> Option<u32> {
        grid.get(usize::try_from(i).ok()?)?
            .get(usize::try_from(j).ok()?)
            .copied()
            .flatten()
    };

    // The grid's cells, two triangles each.
    for i in 1..nu.saturating_sub(1) {
        for j in 1..nv.saturating_sub(1) {
            let (Some(a), Some(b), Some(c), Some(d)) = (
                cell(i, j),
                cell(i + 1, j),
                cell(i, j + 1),
                cell(i + 1, j + 1),
            ) else {
                continue;
            };
            builder.triangle(a, b, d);
            builder.triangle(a, d, c);
        }
    }

    // Each side's strip, to the grid line one cell in, ordered the way the side
    // runs.
    let mut inner_v0 = Vec::new();
    for i in 1..nu {
        if let Some(point) = cell(i, 1) {
            inner_v0.push((point, u_at(i)));
        }
    }
    let mut inner_u1 = Vec::new();
    for j in 1..nv {
        if let Some(point) = cell(nu.saturating_sub(1), j) {
            inner_u1.push((point, v_at(j)));
        }
    }
    let mut inner_v1 = Vec::new();
    for i in (1..nu).rev() {
        if let Some(point) = cell(i, nv.saturating_sub(1)) {
            inner_v1.push((point, 1.0 - u_at(i)));
        }
    }
    let mut inner_u0 = Vec::new();
    for j in (1..nv).rev() {
        if let Some(point) = cell(1, j) {
            inner_u0.push((point, 1.0 - v_at(j)));
        }
    }
    stitch(builder, &side_v0, &inner_v0);
    stitch(builder, &side_u1, &inner_u1);
    stitch(builder, &side_v1, &inner_v1);
    stitch(builder, &side_u0, &inner_u0);
}

/// Tessellate an isoline patch: `lines` lines of constant `V`, each split into
/// `detail` segments along `U` (§11.7.8).
///
/// The line density is not a placement: §11.7.10 makes it behave as an integer
/// in every mode — its fraction rounds up — while the line detail honours the
/// patch's partitioning.
fn isoline(lines: u32, detail: &Axis, builder: &mut Builder) {
    // A line is never placed at `V == 1`, so `k` lines sit at `V = k / lines`.
    let lines = lines.clamp(1, MAX_TESS_FACTOR as u32);
    let segments = detail.points.max(1);
    for line in 0..lines {
        let v = line as f32 / lines as f32;
        let mut row = Vec::with_capacity(usize::try_from(segments).unwrap_or(0));
        for index in 0..segments {
            row.push(builder.push(location(Domain::Isoline, detail.placement.at(index), v)));
        }
        for pair in row.windows(2) {
            if let [a, b] = pair {
                builder.line(*a, *b);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A request with the fields the tests vary spelled out.
    fn request(
        domain: Domain,
        partitioning: Partitioning,
        output: OutputPrimitive,
        edges: [f32; 4],
        inside: [f32; 2],
    ) -> Request {
        Request {
            domain,
            partitioning,
            output,
            max_factor: 64.0,
            edges,
            inside,
        }
    }

    /// Whether `tessellation` holds a point at `(u, v)`.
    fn has_point(tessellation: &Tessellation, u: f32, v: f32) -> bool {
        tessellation
            .points
            .iter()
            .any(|point| (point[0] - u).abs() < 1e-5 && (point[1] - v).abs() < 1e-5)
    }

    /// A uniform request for `factor` on every edge and inside factor.
    fn uniform(domain: Domain, factor: f32) -> Request {
        request(
            domain,
            Partitioning::Integer,
            OutputPrimitive::TriangleCcw,
            [factor; 4],
            [factor; 2],
        )
    }

    /// A triangle patch of factor 1 is one triangle: the three corners.
    #[test]
    fn a_tri_patch_of_factor_one_is_a_single_triangle() {
        let tessellation = tessellate(&uniform(Domain::Tri, 1.0)).expect("not culled");
        assert_eq!(tessellation.points.len(), 3);
        assert_eq!(tessellation.indices.len(), 3);
        assert!(has_point(&tessellation, 0.0, 0.0));
        assert!(has_point(&tessellation, 1.0, 0.0));
        assert!(has_point(&tessellation, 0.0, 1.0));
        // The barycentric `w` of a triangle patch fills in the third coordinate.
        assert!(
            tessellation
                .points
                .iter()
                .all(|point| { (point[0] + point[1] + point[2] - 1.0).abs() < 1e-6 })
        );
    }

    /// A triangle patch of factor 2 is the six-point lattice boundary: three
    /// corners and three edge midpoints, closing as four triangles.
    #[test]
    fn a_tri_patch_of_factor_two_is_six_points_and_four_triangles() {
        let tessellation = tessellate(&uniform(Domain::Tri, 2.0)).expect("not culled");
        assert_eq!(tessellation.points.len(), 6, "3 corners + 3 midpoints");
        assert_eq!(tessellation.indices.len() / 3, 4, "four small triangles");
        assert!(has_point(&tessellation, 0.5, 0.0), "edge 1's midpoint");
        assert!(has_point(&tessellation, 0.0, 0.5), "edge 0's midpoint");
        assert!(has_point(&tessellation, 0.5, 0.5), "edge 2's midpoint");
    }

    /// A triangle patch of integer factor `n` is the triangular lattice of order
    /// `n`: `(n+1)(n+2)/2` points and `n²` triangles, the counts hardware
    /// produces.
    #[test]
    fn a_tri_patch_is_the_triangular_lattice_of_its_factor() {
        for factor in [3.0_f32, 4.0, 5.0] {
            let n = factor as u32;
            let tessellation = tessellate(&uniform(Domain::Tri, factor)).expect("not culled");
            assert_eq!(
                tessellation.points.len(),
                usize::try_from((n + 1) * (n + 2) / 2).unwrap_or(0),
                "the lattice of order {n} has (n+1)(n+2)/2 points"
            );
            assert_eq!(
                tessellation.indices.len() / 3,
                usize::try_from(n * n).unwrap_or(0),
                "the lattice of order {n} has n² triangles"
            );
        }
        // Only the interior lattice places the centroid.
        let tessellation = tessellate(&uniform(Domain::Tri, 3.0)).expect("not culled");
        assert!(has_point(&tessellation, 1.0 / 3.0, 1.0 / 3.0));
        assert!(
            !has_point(&tessellation, 0.5, 0.5),
            "the hypotenuse midpoint of a factor-3 patch is not a lattice point"
        );
    }

    /// A quad patch of integer factor `n` is an `n × n` grid: `(n+1)²` points and
    /// `2n²` triangles.
    #[test]
    fn a_quad_patch_is_an_n_by_n_grid() {
        for factor in [1.0_f32, 2.0, 3.0, 4.0] {
            let n = factor as u32;
            let tessellation = tessellate(&uniform(Domain::Quad, factor)).expect("not culled");
            assert_eq!(
                tessellation.points.len(),
                usize::try_from((n + 1) * (n + 1)).unwrap_or(0),
                "(n+1)² points for n = {n}"
            );
            assert_eq!(
                tessellation.indices.len() / 3,
                usize::try_from(2 * n * n).unwrap_or(0),
                "2n² triangles for n = {n}"
            );
        }
        // The middle of a factor-2 quad is its single interior point.
        let tessellation = tessellate(&uniform(Domain::Quad, 2.0)).expect("not culled");
        assert!(has_point(&tessellation, 0.5, 0.5));
        // A factor-1 quad is one cell: the four corners, two triangles.
        let tessellation = tessellate(&uniform(Domain::Quad, 1.0)).expect("not culled");
        assert_eq!(tessellation.points.len(), 4);
        assert_eq!(tessellation.indices.len(), 6);
    }

    /// Fractional odd at 2.5 puts three segments' worth of points on every edge,
    /// with the interior points pulled a quarter of a segment off the uniform
    /// positions — the creep §11.7.3 describes, in the 16.16 arithmetic of
    /// §11.7.14.
    #[test]
    fn a_quad_patch_of_fractional_odd_2_5_creeps_off_the_uniform_grid() {
        let request = request(
            Domain::Quad,
            Partitioning::FractionalOdd,
            OutputPrimitive::TriangleCcw,
            [2.5; 4],
            [2.5; 2],
        );
        let tessellation = tessellate(&request).expect("not culled");
        // Three segments per edge, so four points each and a 4×4 grid.
        assert_eq!(tessellation.points.len(), 16, "a 4 × 4 grid");
        // An odd placement of 2.5 has its first interior point at 1/4 of the
        // edge and its mirror at 3/4: the corner cell stays a quarter wide, and
        // the point that would sit at 1/3 in a uniform three-segment split has
        // crept to a quarter.
        assert!(has_point(&tessellation, 0.25, 0.0));
        assert!(has_point(&tessellation, 0.75, 0.0));
        assert!(
            !has_point(&tessellation, 1.0 / 3.0, 0.0),
            "an odd split at 2.5 is uniform on its interior points only at 1 and 3"
        );
        // Every edge is symmetric about its middle, which is what makes
        // neighbouring patches watertight (§11.7.13).
        for index in 0..4 {
            let placement = Placement::new(float_to_fixed(2.5), true);
            let left = placement.location(index);
            let right = placement.location(3 - index);
            assert_eq!(left.saturating_add(right), ONE, "index {index} mirrors");
        }
    }

    /// An isoline patch is `density` lines of `detail` segments, and never puts a
    /// line at `V == 1`.
    #[test]
    fn an_isoline_patch_is_parallel_lines() {
        let request = request(
            Domain::Isoline,
            Partitioning::Integer,
            OutputPrimitive::Line,
            // Two lines, four detail segments.
            [2.0, 4.0, 0.0, 0.0],
            [0.0; 2],
        );
        let tessellation = tessellate(&request).expect("not culled");
        assert_eq!(tessellation.points.len(), 10, "2 lines × 5 points");
        assert_eq!(tessellation.indices.len() / 2, 8, "2 lines × 4 segments");
        assert!(has_point(&tessellation, 0.0, 0.0));
        assert!(has_point(&tessellation, 0.0, 0.5));
        assert!(
            !tessellation
                .points
                .iter()
                .any(|point| (point[1] - 1.0).abs() < 1e-6),
            "no line is drawn at V == 1"
        );
        // The detail factor splits each line into equal segments.
        assert!(has_point(&tessellation, 0.25, 0.0));
        assert!(has_point(&tessellation, 0.5, 0.5));
    }

    /// An edge factor of zero culls the patch; a NaN one does too.
    #[test]
    fn a_zero_or_nan_edge_factor_culls_the_patch() {
        let mut request = uniform(Domain::Quad, 2.0);
        request.edges[2] = 0.0;
        assert!(tessellate(&request).is_none(), "a zero edge factor culls");
        let mut request = uniform(Domain::Quad, 2.0);
        request.edges[0] = f32::NAN;
        assert!(tessellate(&request).is_none(), "a NaN edge factor culls");
        // An inside factor of zero does not: only edges cull.
        let mut request = uniform(Domain::Quad, 2.0);
        request.inside[0] = 0.0;
        assert!(tessellate(&request).is_some());
    }

    /// Integer and pow2 round up; fractional modes keep their fraction, and no
    /// factor escapes its mode's range.
    #[test]
    fn factors_round_up_and_clamp_per_mode() {
        let axis = |value: f32, partitioning: Partitioning| {
            let (lower, upper) = partitioning.range();
            process(&[value], partitioning, 64.0, (lower, upper), false)
        };
        assert_eq!(axis(2.5, Partitioning::Integer)[0].segments(), 3);
        assert_eq!(axis(2.5, Partitioning::Pow2)[0].segments(), 3);
        assert_eq!(axis(2.5, Partitioning::FractionalOdd)[0].segments(), 3);
        assert_eq!(axis(2.5, Partitioning::FractionalEven)[0].segments(), 4);
        // Out-of-range factors clamp instead of producing a huge patch.
        assert_eq!(axis(1000.0, Partitioning::Integer)[0].segments(), 64);
        assert_eq!(axis(0.0, Partitioning::Integer)[0].segments(), 1);
        assert_eq!(axis(0.0, Partitioning::FractionalEven)[0].segments(), 2);
        // `dcl_hs_max_tessfactor` clamps every factor too.
        let capped = process(&[8.0], Partitioning::Integer, 2.0, (1.0, 64.0), false);
        assert_eq!(capped[0].segments(), 2);
    }
}
