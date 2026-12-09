// ── Rasterizers (scanline fill, 1-px DDA lines, points) ─────────────────
//
// Each takes a [`GlScreenVertex`] (the post-viewport vertex carrying the
// interpolated color/uv/depth AND the shader varying slots) and drives the
// shared per-fragment stage in `fragment.rs` (depth test → shader or FFP
// color → blend → store). Varying interpolation is perspective-correct via
// the clip w, exactly like the color/uv path.
//
// The triangle fill walks the clamped bounding box either scalar or (on
// aarch64) in 4-pixel NEON chunks — [`spans_neon`] vs [`spans_scalar`] —
// which are bit-exact equivalents of each other: the NEON path computes the
// same per-lane operation sequence as the scalar loop (see the `neon`
// module's contract) and shares the fragment tail with `write_fragment`.

use super::*;
use crate::d3d9_render::{ScreenVertex, is_top_or_left_edge};
#[cfg(target_arch = "aarch64")]
use fragment::shade_and_store;
use fragment::{edge_inside, write_fragment};

/// Maximum floats per vertex carried for varying interpolation.
pub(crate) const MAX_VARYING_FLOATS: usize = super::glsl::MAX_VARYING_FLOATS;

/// A post-viewport vertex (screen position + depth + color/uv + varyings).
#[derive(Debug, Clone, Copy)]
pub(crate) struct GlScreenVertex {
    pub x: f32,
    pub y: f32,
    /// Post-viewport depth (0..1, near..far).
    pub z: f32,
    /// Clip-space w (perspective-correct attribute interpolation).
    pub w: f32,
    /// Interpolated color `0xAARRGGBB`.
    pub color: u32,
    /// Texture coordinate U.
    pub u: f32,
    /// Texture coordinate V.
    pub v: f32,
    /// Shader varying slots (all zeros when no shader is active).
    pub varyings: [f32; MAX_VARYING_FLOATS],
}

/// Per-triangle invariants for the span walkers: the normalized vertices,
/// the per-edge deltas and top-left bits, the unpacked colors, and the
/// perspective helpers — everything the per-pixel math reads that does not
/// change across the bounding box.
pub(super) struct SpanParams {
    pub a: GlScreenVertex,
    pub b: GlScreenVertex,
    pub c: GlScreenVertex,
    /// Edge deltas: `e_ab = dx_ab·(cy − a.y) − dy_ab·(cx − a.x)` etc.
    pub dx_ab: f32,
    pub dy_ab: f32,
    pub dx_bc: f32,
    pub dy_bc: f32,
    pub dx_ca: f32,
    pub dy_ca: f32,
    /// Top-left rule bits per edge (owned on `e == 0` boundaries).
    pub tl_ab: bool,
    pub tl_bc: bool,
    pub tl_ca: bool,
    /// Unpacked vertex colors `[r, g, b, a]` (0..1).
    pub col_a: [f32; 4],
    pub col_b: [f32; 4],
    pub col_c: [f32; 4],
    /// `1/w` per vertex (1.0 for non-positive w — the scalar rule).
    pub ia: f32,
    pub ib: f32,
    pub ic: f32,
    /// Mag-vs-min filter decision for the bound texture (per triangle).
    pub linear: bool,
    /// Whether the triangle's original winding was front-facing (the stencil
    /// state is per-face, so the facing has to survive the winding fix-up).
    pub front: bool,
}

pub(super) fn rasterize_point(ctx: &mut GlCtx, vertex: GlScreenVertex) {
    let [r, g, b, a] = unpack_color(vertex.color);
    let linear = ctx
        .textures
        .iter()
        .find(|t| t.id == ctx.bound_texture && !t.pixels.is_empty())
        .is_some_and(|t| t.mag_filter == GL_LINEAR);
    write_fragment(
        ctx,
        vertex.x.floor() as i32,
        vertex.y.floor() as i32,
        vertex.z,
        r,
        g,
        b,
        a,
        vertex.u,
        vertex.v,
        linear,
        &vertex.varyings,
        true,
    );
}

/// 1-pixel DDA line with per-pixel interpolated attributes.
pub(super) fn rasterize_line(ctx: &mut GlCtx, start: GlScreenVertex, end: GlScreenVertex) {
    let dx = end.x - start.x;
    let dy = end.y - start.y;
    let max_delta = dx.abs().max(dy.abs());
    if max_delta < 0.5 {
        rasterize_point(ctx, start);
        return;
    }
    let steps = max_delta.ceil() as i32;
    let [ar, ag, ab, aa] = unpack_color(start.color);
    let [br, bg, bb, ba] = unpack_color(end.color);
    let linear = ctx
        .textures
        .iter()
        .find(|t| t.id == ctx.bound_texture && !t.pixels.is_empty())
        .is_some_and(|t| t.mag_filter == GL_LINEAR);
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let mut varyings = [0.0_f32; MAX_VARYING_FLOATS];
        for (slot, dst) in varyings.iter_mut().enumerate() {
            let start_varying = start.varyings.get(slot).copied().unwrap_or(0.0);
            let end_varying = end.varyings.get(slot).copied().unwrap_or(0.0);
            *dst = start_varying + (end_varying - start_varying) * t;
        }
        write_fragment(
            ctx,
            (start.x + dx * t).floor() as i32,
            (start.y + dy * t).floor() as i32,
            start.z + (end.z - start.z) * t,
            ar + (br - ar) * t,
            ag + (bg - ag) * t,
            ab + (bb - ab) * t,
            aa + (ba - aa) * t,
            start.u + (end.u - start.u) * t,
            start.v + (end.v - start.v) * t,
            linear,
            &varyings,
            true,
        );
    }
}

/// Scanline triangle fill: edge functions with the top-left rule, barycentric
/// interpolation of color/uv/depth + varying slots (perspective-correct via
/// the clip w). The span walk runs 4-pixel NEON chunks on aarch64 and the
/// scalar walker everywhere else (bit-exact equivalents).
pub(super) fn rasterize_triangle(
    ctx: &mut GlCtx,
    a: GlScreenVertex,
    b: GlScreenVertex,
    c: GlScreenVertex,
) {
    let double_area = (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x);
    if double_area == 0.0 {
        return;
    }
    // GL's default front face is counter-clockwise in window coords, i.e. a
    // positive area here; record it before the winding fix-up below.
    let front = double_area > 0.0;
    // Normalize the winding so the interior lies on the left of every edge.
    let (a, b, c) = if double_area < 0.0 {
        (a, c, b)
    } else {
        (a, b, c)
    };
    let min_x = a.x.min(b.x).min(c.x).floor() as i32;
    let max_x = a.x.max(b.x).max(c.x).ceil() as i32;
    let min_y = a.y.min(b.y).min(c.y).floor() as i32;
    let max_y = a.y.max(b.y).max(c.y).ceil() as i32;
    let width_i32 = i32::try_from(ctx.width).unwrap_or(0);
    let height_i32 = i32::try_from(ctx.height).unwrap_or(0);
    let x0 = min_x.max(0);
    let y0 = min_y.max(0);
    let x1 = max_x.min(width_i32);
    let y1 = max_y.min(height_i32);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let params = span_params(ctx, a, b, c, front);
    #[cfg(target_arch = "aarch64")]
    {
        spans_neon(ctx, &params, x0, x1, y0, y1);
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        spans_scalar(ctx, &params, x0, x1, y0, y1);
    }
}

/// Freeze the per-triangle invariants the span walkers read. The linear
/// filter decision is the old per-triangle `texel_footprint` check.
#[must_use]
fn span_params(
    ctx: &GlCtx,
    a: GlScreenVertex,
    b: GlScreenVertex,
    c: GlScreenVertex,
    front: bool,
) -> SpanParams {
    let linear = if ctx.texture_2d {
        ctx.textures
            .iter()
            .find(|t| t.id == ctx.bound_texture && !t.pixels.is_empty())
            .is_some_and(|t| {
                let footprint = texel_footprint(t, to_d3d(a), to_d3d(b), to_d3d(c), {
                    (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)
                });
                if footprint > 1.0 {
                    t.min_filter == GL_LINEAR
                } else {
                    t.mag_filter == GL_LINEAR
                }
            })
    } else {
        false
    };
    SpanParams {
        dx_ab: b.x - a.x,
        dy_ab: b.y - a.y,
        dx_bc: c.x - b.x,
        dy_bc: c.y - b.y,
        dx_ca: a.x - c.x,
        dy_ca: a.y - c.y,
        tl_ab: is_top_or_left_edge(b.x - a.x, b.y - a.y),
        tl_bc: is_top_or_left_edge(c.x - b.x, c.y - b.y),
        tl_ca: is_top_or_left_edge(a.x - c.x, a.y - c.y),
        col_a: unpack_color(a.color),
        col_b: unpack_color(b.color),
        col_c: unpack_color(c.color),
        // Perspective-correct interpolation (affine when w is constant,
        // e.g. an orthographic projection).
        ia: if a.w > 0.0 { 1.0 / a.w } else { 1.0 },
        ib: if b.w > 0.0 { 1.0 / b.w } else { 1.0 },
        ic: if c.w > 0.0 { 1.0 / c.w } else { 1.0 },
        linear,
        front,
        a,
        b,
        c,
    }
}

/// The scalar span walk — the reference implementation of the triangle
/// fill, bit-exact with the NEON walk. Also compiled on aarch64 as the
/// pixel-equivalence oracle (`raster_neon_matches_scalar_*`).
#[cfg_attr(all(target_arch = "aarch64", not(test)), expect(dead_code))]
fn spans_scalar(ctx: &mut GlCtx, span: &SpanParams, x0: i32, x1: i32, y0: i32, y1: i32) {
    for py in y0..y1 {
        for px in x0..x1 {
            span_pixel_scalar(ctx, span, px, py);
        }
    }
}

/// One pixel of the scalar span walk: edge tests, barycentric interpolation,
/// and the full fragment stage via [`write_fragment`].
fn span_pixel_scalar(ctx: &mut GlCtx, span: &SpanParams, px: i32, py: i32) {
    let (a, b, c) = (&span.a, &span.b, &span.c);
    let cx = px as f32 + 0.5;
    let cy = py as f32 + 0.5;
    let e_ab = span.dx_ab * (cy - a.y) - span.dy_ab * (cx - a.x);
    let e_bc = span.dx_bc * (cy - b.y) - span.dy_bc * (cx - b.x);
    let e_ca = span.dx_ca * (cy - c.y) - span.dy_ca * (cx - c.x);
    let inside = edge_inside(e_ab, span.dx_ab, span.dy_ab)
        && edge_inside(e_bc, span.dx_bc, span.dy_bc)
        && edge_inside(e_ca, span.dx_ca, span.dy_ca);
    if !inside {
        return;
    }
    let sum = e_ab + e_bc + e_ca;
    if sum == 0.0 {
        return;
    }
    let wa = e_bc / sum;
    let wb = e_ca / sum;
    let wc = e_ab / sum;
    let (ia, ib, ic) = (span.ia, span.ib, span.ic);
    let iw = wa * ia + wb * ib + wc * ic;
    let interp = |attr_a: f32, attr_b: f32, attr_c: f32| {
        if iw != 0.0 {
            (wa * attr_a * ia + wb * attr_b * ib + wc * attr_c * ic) / iw
        } else {
            wa * attr_a + wb * attr_b + wc * attr_c
        }
    };
    let mut varyings = [0.0_f32; MAX_VARYING_FLOATS];
    for (slot, dst) in varyings.iter_mut().enumerate() {
        let a_varying = a.varyings.get(slot).copied().unwrap_or(0.0);
        let b_varying = b.varyings.get(slot).copied().unwrap_or(0.0);
        let c_varying = c.varyings.get(slot).copied().unwrap_or(0.0);
        *dst = interp(a_varying, b_varying, c_varying);
    }
    let [ar, ag, ab, aa] = span.col_a;
    let [br, bg, bb, ba] = span.col_b;
    let [cr, cg, cb, ca] = span.col_c;
    write_fragment(
        ctx,
        px,
        py,
        interp(a.z, b.z, c.z),
        interp(ar, br, cr),
        interp(ag, bg, cg),
        interp(ab, bb, cb),
        interp(aa, ba, ca),
        interp(a.u, b.u, c.u),
        interp(a.v, b.v, c.v),
        span.linear,
        &varyings,
        span.front,
    );
}

/// The NEON span walk: 4 pixels per chunk (edge tests, weights, z, and the
/// depth compare vectorized), then either a fully-vectorized fixed-function
/// store (no shader, no texture, no blend) or a per-lane scalar fragment
/// tail for the shader/texture/blend paths. Bit-exact with
/// [`spans_scalar`]: the same per-lane operation sequences (see the `neon`
/// module contract) and the same fragment tail — [`shade_and_store`] is
/// `write_fragment` minus the bounds/depth stages this walk runs itself.
#[cfg(target_arch = "aarch64")]
#[expect(unsafe_code)]
fn spans_neon(ctx: &mut GlCtx, span: &SpanParams, x0: i32, x1: i32, y0: i32, y1: i32) {
    use neon::{interp_attr4, pack_colors4, span_chunk};
    let width = ctx.width;
    let shader_active = ctx.program_active != 0;
    // The stencil test carries per-fragment state (the stencil buffer + the
    // applied op), so it takes the scalar fragment path with the rest of the
    // per-pixel state.
    let stencil_active = ctx.stencil_test;
    // The fully-vectorized tail needs no per-pixel fragment decisions.
    let ffp_fast_path =
        !shader_active && !ctx.texture_2d && !ctx.blend && !stencil_active && ctx.color_writes;
    for py in y0..y1 {
        let cy = py as f32 + 0.5;
        let row_start = usize::try_from(py)
            .unwrap_or(0)
            .saturating_mul(usize::try_from(width).unwrap_or(0));
        let mut px = x0;
        while px + 4 <= x1 {
            let pixel_base = row_start + usize::try_from(px).unwrap_or(0);
            // In-bounds by the span clamp: base+3 < width·height.
            let mut existing = [1.0_f32; 4];
            if ctx.depth_test {
                existing.copy_from_slice(&ctx.depth[pixel_base..pixel_base + 4]);
            }
            // SAFETY: NEON is baseline on aarch64; the depth slice read is
            // in-bounds by the span clamp.
            let chunk =
                unsafe { span_chunk(span, px, cy, &existing, ctx.depth_test, ctx.depth_func) };
            if chunk.inside == 0 {
                px += 4;
                continue;
            }
            // Interpolated fragment inputs, one pass per chunk: the varying
            // slots (only when a shader reads them) and the colour/uv the
            // texture and blend stages consume.
            let mut varyings = [[0.0_f32; MAX_VARYING_FLOATS]; 4];
            if shader_active {
                for (slot, varying_triple) in span
                    .a
                    .varyings
                    .iter()
                    .zip(span.b.varyings.iter())
                    .zip(span.c.varyings.iter())
                    .map(|((&va, &vb), &vc)| (va, vb, vc))
                    .enumerate()
                {
                    // SAFETY: pure-value NEON arithmetic.
                    let v4 = unsafe {
                        interp_attr4(
                            span,
                            &chunk,
                            varying_triple.0,
                            varying_triple.1,
                            varying_triple.2,
                        )
                    };
                    for (k, lane) in v4.iter().enumerate() {
                        varyings[k][slot] = *lane;
                    }
                }
            }
            // SAFETY: pure-value NEON arithmetic.
            let (r4, g4, b4, a4) = unsafe {
                (
                    interp_attr4(span, &chunk, span.col_a[0], span.col_b[0], span.col_c[0]),
                    interp_attr4(span, &chunk, span.col_a[1], span.col_b[1], span.col_c[1]),
                    interp_attr4(span, &chunk, span.col_a[2], span.col_b[2], span.col_c[2]),
                    interp_attr4(span, &chunk, span.col_a[3], span.col_b[3], span.col_c[3]),
                )
            };
            // The uv attributes only feed the texture sample and the blend
            // stage's fixed-function fallback; the pure-FFP store skips them.
            // SAFETY: pure-value NEON arithmetic.
            let (u4, v4) = if shader_active || ctx.texture_2d || ctx.blend {
                unsafe {
                    (
                        interp_attr4(span, &chunk, span.a.u, span.b.u, span.c.u),
                        interp_attr4(span, &chunk, span.a.v, span.b.v, span.c.v),
                    )
                }
            } else {
                ([0.0_f32; 4], [0.0_f32; 4])
            };
            if stencil_active {
                // The stencil buffer carries per-fragment state (the compare,
                // the op, the write mask), so these lanes run the full scalar
                // fragment path — it owns stencil, depth, and shading in GL
                // order, and the depth write cannot be vectorized past it.
                for k in 0..4 {
                    if chunk.inside & (1 << k) != 0 {
                        write_fragment(
                            ctx,
                            px + k as i32,
                            py,
                            chunk.z[k],
                            r4[k],
                            g4[k],
                            b4[k],
                            a4[k],
                            u4[k],
                            v4[k],
                            span.linear,
                            &varyings[k],
                            span.front,
                        );
                    }
                }
                px += 4;
                continue;
            }
            // A fragment reaches the depth write only when inside AND
            // passing (the scalar path returns before the write otherwise).
            let active_mask = chunk.inside & chunk.depth_pass;
            if ctx.depth_mask && active_mask != 0 {
                for (k, z) in chunk.z.iter().enumerate() {
                    if active_mask & (1 << k) != 0
                        && let Some(slot) = ctx.depth.get_mut(pixel_base + k)
                    {
                        *slot = *z;
                    }
                }
            }
            if active_mask == 0 {
                px += 4;
                continue;
            }
            if ffp_fast_path {
                // SAFETY: pure-value NEON arithmetic.
                let colors = unsafe { pack_colors4(&r4, &g4, &b4, &a4) };
                for (k, color) in colors.iter().enumerate() {
                    if active_mask & (1 << k) != 0
                        && let Some(pixel) = ctx.backbuffer.get_mut(pixel_base + k)
                    {
                        *pixel = *color;
                    }
                }
            } else {
                // Per-lane fragment tail: the fragment shader consumes the
                // varying slots, and the color/uv attributes feed the texture
                // and blend stages (or the FFP fallback when the linked
                // program has no fragment shader).
                for k in 0..4 {
                    if active_mask & (1 << k) != 0 {
                        shade_and_store(
                            ctx,
                            pixel_base + k,
                            px + k as i32,
                            py,
                            chunk.z[k],
                            r4[k],
                            g4[k],
                            b4[k],
                            a4[k],
                            u4[k],
                            v4[k],
                            span.linear,
                            &varyings[k],
                        );
                    }
                }
            }
            px += 4;
        }
        for px in px..x1 {
            span_pixel_scalar(ctx, span, px, py);
        }
    }
}

/// Convert to the d3d9 screen-vertex shape (the shared footprint helper).
#[must_use]
fn to_d3d(vertex: GlScreenVertex) -> ScreenVertex {
    ScreenVertex {
        x: vertex.x,
        y: vertex.y,
        z: vertex.z,
        w: vertex.w,
        color: vertex.color,
        u: vertex.u,
        v: vertex.v,
    }
}

#[cfg(target_arch = "aarch64")]
use super::neon;

#[cfg(test)]
mod span_tests {
    use super::*;

    /// Draw one triangle on two fresh contexts — the first through the
    /// production path (NEON on aarch64), the second through the scalar
    /// walker — and return both color buffers.
    fn render_both(
        a: GlScreenVertex,
        b: GlScreenVertex,
        c: GlScreenVertex,
    ) -> (Vec<u32>, Vec<u32>) {
        let mut neon_ctx = GlCtx::new();
        gl_ensure_framebuffer(&mut neon_ctx, 48, 40);
        rasterize_triangle(&mut neon_ctx, a, b, c);
        let mut scalar_ctx = GlCtx::new();
        gl_ensure_framebuffer(&mut scalar_ctx, 48, 40);
        let params = span_params(&scalar_ctx, a, b, c, true);
        spans_scalar(&mut scalar_ctx, &params, 0, 48, 0, 40);
        (neon_ctx.backbuffer.clone(), scalar_ctx.backbuffer.clone())
    }

    /// Fixed-function Gouraud triangle spanning most of the framebuffer.
    #[test]
    fn raster_neon_matches_scalar_gouraud() {
        let v = |x: f32, y: f32, z: f32, w: f32, color: u32, u: f32, vv: f32| GlScreenVertex {
            x,
            y,
            z,
            w,
            color,
            u,
            v: vv,
            varyings: [0.0; MAX_VARYING_FLOATS],
        };
        let (a, b, c) = (
            v(4.3, 3.7, 0.1, 1.0, 0xFF_FF_00_00, 0.0, 0.0),
            v(43.6, 7.2, 0.5, 1.0, 0xFF_00_FF_00, 1.0, 0.0),
            v(11.1, 36.9, 0.9, 1.0, 0xFF_00_00_FF, 0.5, 1.0),
        );
        let (neon_buf, scalar_buf) = render_both(a, b, c);
        assert_eq!(neon_buf, scalar_buf, "color buffers bit-identical");
    }

    /// Perspective (non-constant w) interpolation must match too.
    #[test]
    fn raster_neon_matches_scalar_perspective() {
        let v = |x: f32, y: f32, w: f32, color: u32| GlScreenVertex {
            x,
            y,
            z: 0.5,
            w,
            color,
            u: x / 48.0,
            v: y / 40.0,
            varyings: [0.0; MAX_VARYING_FLOATS],
        };
        let (a, b, c) = (
            v(2.0, 2.0, 0.7, 0xFF_FF_FF_00),
            v(45.0, 5.0, 1.3, 0xFF_80_40_20),
            v(20.0, 38.0, 0.9, 0xFF_10_20_30),
        );
        let (neon_buf, scalar_buf) = render_both(a, b, c);
        assert_eq!(neon_buf, scalar_buf, "color buffers bit-identical");
    }

    /// A sliver triangle whose bounding box is much larger than the covered
    /// area (mostly-masked chunks) and off-screen overhang (clamped spans).
    #[test]
    fn raster_neon_matches_scalar_sliver_and_clamp() {
        let v = |x: f32, y: f32, color: u32| GlScreenVertex {
            x,
            y,
            z: 0.3,
            w: 1.0,
            color,
            u: 0.0,
            v: 0.0,
            varyings: [0.0; MAX_VARYING_FLOATS],
        };
        let (a, b, c) = (
            v(-20.5, -3.25, 0xFF_12_34_56),
            v(70.75, 6.5, 0xFF_65_43_21),
            v(30.0, 39.9, 0xFF_AA_BB_CC),
        );
        let (neon_buf, scalar_buf) = render_both(a, b, c);
        assert_eq!(neon_buf, scalar_buf, "color buffers bit-identical");
    }

    /// The depth-test path: two overlapping z values plus the depth write,
    /// vectorized in the NEON walk, scalar in the oracle.
    #[test]
    fn raster_neon_matches_scalar_depth() {
        let v = |x: f32, y: f32, z: f32, color: u32| GlScreenVertex {
            x,
            y,
            z,
            w: 1.0,
            color,
            u: 0.0,
            v: 0.0,
            varyings: [0.0; MAX_VARYING_FLOATS],
        };
        let (a, b, c) = (
            v(2.0, 2.0, 0.25, 0xFF_FF_00_00),
            v(45.0, 4.0, 0.75, 0xFF_00_FF_00),
            v(4.0, 38.0, 0.5, 0xFF_00_00_FF),
        );
        let mut neon_ctx = GlCtx::new();
        gl_ensure_framebuffer(&mut neon_ctx, 48, 40);
        gl_enable(&mut neon_ctx, GL_DEPTH_TEST);
        rasterize_triangle(&mut neon_ctx, a, b, c);
        let mut scalar_ctx = GlCtx::new();
        gl_ensure_framebuffer(&mut scalar_ctx, 48, 40);
        gl_enable(&mut scalar_ctx, GL_DEPTH_TEST);
        let params = span_params(&scalar_ctx, a, b, c, true);
        spans_scalar(&mut scalar_ctx, &params, 0, 48, 0, 40);
        assert_eq!(neon_ctx.backbuffer, scalar_ctx.backbuffer);
        assert_eq!(neon_ctx.depth, scalar_ctx.depth, "depth buffers identical");
    }
}
